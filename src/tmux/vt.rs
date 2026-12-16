//! Shared in-process VT channel.
//!
//! A `tmux pipe-pane` stream feeds a pane's raw output into an in-process
//! [`vt100::Parser`] (a real grid: alt-screen buffer, cursor, mouse/DEC modes),
//! and, where tmux can take it safely (`tmux_supports_pipe_pane_input`), the
//! same full-duplex unix socket carries keystroke bytes back to the pane. tmux
//! still owns the pane (process, persistence, kill-tree); only the live
//! render/input transport lives here.
//!
//! One [`VtChannel`] per tmux session, shared and refcounted by native live
//! previews. The channel tears down (disables the pipe, stops the forwarder)
//! when the last `Arc` drops. Unix-only; the whole module is `#[cfg(unix)]`.

use std::collections::HashMap;
use std::io::Read;
use std::num::NonZeroU16;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::tmux::osc8::GridLinks;
use crate::tmux::session::OwnerClaim;
use crate::tmux::PaneCursor;

/// Largest base64 payload an OSC 52 sequence may carry before the scanner
/// abandons it (the TUI-side `copy_to_clipboard` truncates at 1 MiB of raw
/// bytes anyway, and an unbounded accumulator would let a malformed stream
/// grow it forever).
const OSC52_MAX_PAYLOAD: usize = 2 * 1024 * 1024;

/// A pane grid plus the OSC 8 targets its cells name (see [`GridLinks`]).
type Grid = vt100::Parser<GridLinks>;

fn new_parser(rows: u16, cols: u16, scrollback: usize) -> Grid {
    vt100::Parser::new_with_callbacks(
        NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
        scrollback,
        GridLinks::default(),
    )
}

/// Apply pane output to `grid`, keeping its hyperlinks on their cells.
fn feed(grid: &mut Grid, mut bytes: &[u8]) {
    loop {
        let (marked, used) = grid.callbacks_mut().mark(bytes);
        grid.process(&marked);
        bytes = &bytes[used..];
        if !grid.callbacks().starved() {
            break;
        }
        let live = linked_ids(grid);
        grid.callbacks_mut().reclaim(&live);
    }
}

/// Give `grid` the link mark it holds for output that has not come; true
/// when that changed the grid.
fn flush(grid: &mut Grid) -> bool {
    let held = grid.callbacks_mut().flush();
    grid.process(&held);
    !held.is_empty()
}

/// Apply a whole stream, with no read to follow it.
fn feed_whole(grid: &mut Grid, bytes: &[u8]) {
    feed(grid, bytes);
    flush(grid);
}

/// The link ids the drawn grid's cells name, scrollback included.
fn linked_ids(grid: &mut Grid) -> std::collections::HashSet<u16> {
    let (rows, cols) = grid.screen().size();
    let saved = grid.screen().scrollback();
    grid.screen_mut().set_scrollback(usize::MAX >> 4);
    let depth = grid.screen().scrollback();
    let mut ids = std::collections::HashSet::new();
    let mut offset = 0;
    loop {
        grid.screen_mut().set_scrollback(offset.min(depth));
        for row in 0..rows.get() {
            for col in 0..cols.get() {
                let id = grid
                    .screen()
                    .cell(row, col)
                    .and_then(|cell| crate::tmux::osc8::split_cell(cell.contents()).1);
                ids.extend(id);
            }
        }
        if offset >= depth {
            break;
        }
        offset += usize::from(rows.get());
    }
    grid.screen_mut().set_scrollback(saved);
    ids
}

#[derive(Clone, Copy, PartialEq)]
enum Osc52State {
    /// Searching for the next ESC.
    Idle,
    /// Seen `ESC`.
    Esc,
    /// Seen `ESC ]`.
    OscStart,
    /// Seen `ESC ] 5`.
    Five,
    /// Seen `ESC ] 5 2`.
    Two,
    /// Inside the selection-target params (`c`, `p`, ...), up to the `;`
    /// that opens the payload.
    Params,
    /// Accumulating the base64 payload.
    Payload,
    /// Seen `ESC` inside the payload: either the opening of an ST
    /// terminator (`ESC \`) or, in a tmux-passthrough-wrapped sequence,
    /// the first half of a doubled `ESC ESC \`.
    PayloadEsc,
}

/// Incremental OSC 52 clipboard-write extractor for the raw pane stream.
///
/// The wrapped agent's "copy" comes out of the pane as
/// `ESC ] 52 ; <targets> ; <base64> BEL|ST` (possibly tmux-passthrough
/// wrapped, which doubles the inner ESCs). The stream arrives in arbitrary
/// read-sized chunks, so the scanner is a per-byte state machine that
/// carries its state across `feed` calls; a sequence split at any byte
/// boundary still extracts.
///
/// Query (`?`) and empty payloads are skipped: a query is a read request,
/// and forwarding an empty write would *clear* the host clipboard, which is
/// never what a dropped or malformed copy should do.
struct Osc52Scanner {
    state: Osc52State,
    params_len: usize,
    payload: Vec<u8>,
}

impl Osc52Scanner {
    fn new() -> Self {
        Self {
            state: Osc52State::Idle,
            params_len: 0,
            payload: Vec::new(),
        }
    }

    /// Scan one chunk; returns the decoded text of the last complete
    /// non-empty clipboard write it contains, if any.
    fn feed(&mut self, chunk: &[u8]) -> Option<String> {
        use Osc52State::*;
        let mut found = None;
        for &b in chunk {
            self.state = match (self.state, b) {
                (Idle, 0x1b) => Esc,
                (Idle, _) => Idle,
                (Esc, b']') => OscStart,
                (OscStart, b'5') => Five,
                (Five, b'2') => Two,
                (Two, b';') => {
                    self.params_len = 0;
                    Params
                }
                (Params, b';') => {
                    self.payload.clear();
                    Payload
                }
                (Params, 0x07) => Idle,
                (Params, 0x1b) => Esc,
                (Params, _) => {
                    // The targets field is a handful of selection letters;
                    // anything longer is not an OSC 52 we understand.
                    self.params_len += 1;
                    if self.params_len > 16 {
                        Idle
                    } else {
                        Params
                    }
                }
                (Payload, 0x07) => {
                    if let Some(text) = self.complete() {
                        found = Some(text);
                    }
                    Idle
                }
                (Payload, 0x1b) => PayloadEsc,
                (Payload, c) if is_payload_byte(c) => {
                    if self.payload.len() >= OSC52_MAX_PAYLOAD {
                        Idle
                    } else {
                        self.payload.push(c);
                        Payload
                    }
                }
                (Payload, _) => Idle,
                (PayloadEsc, b'\\') => {
                    if let Some(text) = self.complete() {
                        found = Some(text);
                    }
                    Idle
                }
                // tmux passthrough doubles inner ESCs, so ST arrives as `ESC ESC \`.
                (PayloadEsc, 0x1b) => PayloadEsc,
                (PayloadEsc, _) => Idle,
                // Any non-matching byte after a bare ESC: restart if it is
                // itself an ESC (`ESC ESC ]` from tmux passthrough doubling),
                // else fall back to searching.
                (Esc | OscStart | Five | Two, 0x1b) => Esc,
                (Esc | OscStart | Five | Two, _) => Idle,
            };
        }
        found
    }

    /// Decode the accumulated payload; `None` for queries, empty writes,
    /// and undecodable base64.
    fn complete(&mut self) -> Option<String> {
        let payload = std::mem::take(&mut self.payload);
        if payload.is_empty() || payload.contains(&b'?') {
            return None;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&payload)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&payload))
            .ok()?;
        if decoded.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&decoded).into_owned())
    }
}

/// Bytes legal inside the OSC 52 payload: base64 plus `?` (a clipboard
/// query, recognised so the sequence parses to completion and is then
/// skipped rather than aborting mid-sequence).
fn is_payload_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'?')
}

/// Longest a DEC 2026 synchronized-output bracket suppresses viewer wakeups.
/// Past this the capture loop resumes its normal cadence so death detection
/// and the size-owner heartbeat keep running; the sampler still prefers the
/// last complete frame, so resuming costs no tearing.
const SYNC_HOLD_MAX_MS: u64 = 200;
/// Longest the sampler keeps preferring the last complete frame over a grid
/// that is still mid-bracket. A repaint slower than [`SYNC_HOLD_MAX_MS`] is
/// ordinary on a loaded machine and must not tear; an app that opens a bracket
/// and never closes it is stuck, and past this its partial screen is the only
/// truth left to show.
const SYNC_BRACKET_ABANDON_MS: u64 = 2_000;

#[derive(Clone, Copy, PartialEq)]
enum SyncState {
    Idle,
    Esc,
    Csi,
    Params,
}

/// Incremental detector for `CSI ? <params> h|l` carrying mode 2026 (DEC
/// synchronized output). Full-screen agents wrap each repaint in that bracket
/// so terminals paint it atomically; the reader uses it to hold viewer wakeups
/// until the frame is complete. Per-byte state survives chunk boundaries, and
/// 2026 is matched anywhere in a `;`-separated parameter list.
///
/// A parameter list longer than 32 bytes abandons the sequence rather than
/// growing the buffer, so a pane cannot make this allocate. Missing a bracket
/// costs only the hold for that repaint (the frame publishes as it does on the
/// capture path), and no real 2026 bracket is anywhere near that long: apps
/// emit it bare, and the whole point is that it is cheap to write per frame.
struct SyncOutputScanner {
    state: SyncState,
    params: Vec<u8>,
}

impl SyncOutputScanner {
    fn new() -> Self {
        Self {
            state: SyncState::Idle,
            params: Vec::new(),
        }
    }

    /// Scan one chunk, appending its 2026 transitions to `out` in order
    /// (`true` = bracket opened, `false` = closed). Order matters: one socket
    /// read can carry the close of one repaint and the open of the next, and
    /// each bracket needs its own hold lifetime.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<bool>) {
        use SyncState::*;
        for &b in chunk {
            self.state = match (self.state, b) {
                (Idle, 0x1b) => Esc,
                (Idle, _) => Idle,
                (Esc, b'[') => Csi,
                (Csi, b'?') => {
                    self.params.clear();
                    Params
                }
                (Params, b'0'..=b'9' | b';') if self.params.len() < 32 => {
                    self.params.push(b);
                    Params
                }
                (Params, b'h' | b'l') => {
                    if self.params.split(|&c| c == b';').any(|p| p == b"2026") {
                        out.push(b == b'h');
                    }
                    Idle
                }
                (Esc | Csi | Params, 0x1b) => Esc,
                (Esc | Csi | Params, _) => Idle,
            };
        }
    }
}

/// How one chunk's synchronized-output transitions move the hold around
/// applying its bytes to the parser.
///
/// Opening is raised before the bytes land, so a sampler racing them serves
/// the last complete frame; closing waits until they have landed, because the
/// grid does not hold the finished frame before that. A chunk that closes one
/// bracket and opens the next restarts the hold rather than letting the new
/// bracket inherit the old one's age, which would let its first half-drawn
/// grid outlive the abandon window immediately. That restart moves the bracket
/// only: see [`ViewerSignals::restart_hold`] for why the incomplete run has to
/// keep running across it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SyncHoldPlan {
    /// The chunk opens a bracket.
    open: bool,
    /// A close precedes that opener: the new bracket needs a fresh timestamp.
    restart: bool,
    /// The chunk ends outside any bracket.
    close: bool,
}

impl SyncHoldPlan {
    fn from_events(events: &[bool]) -> Self {
        let last_open = events.iter().rposition(|&open| open);
        Self {
            open: last_open.is_some(),
            restart: last_open.is_some_and(|i| events[..i].contains(&false)),
            close: events.last() == Some(&false),
        }
    }

    /// Applied before the chunk reaches the parser.
    fn begin(&self, signals: &ViewerSignals, now: impl FnOnce() -> u64) {
        if self.restart {
            signals.restart_hold(now());
        } else if self.open {
            signals.begin_hold(now());
        }
    }

    /// Applied once the chunk has been applied to the parser, under the same
    /// lock, so a sampler cannot see the release before the finished frame.
    fn end(&self, signals: &ViewerSignals) {
        if self.close {
            signals.end_hold();
        }
    }
}

/// Signals the reader thread raises for out-of-process-loop viewers (the web
/// live view): a watch that bumps on every publishable grid change, a
/// non-consuming clipboard slot with a sequence so several viewers can each
/// see one OSC 52 write, and the synchronized-output hold that keeps a
/// half-drawn frame from being sampled.
pub(crate) struct ViewerSignals {
    changed_tx: tokio::sync::watch::Sender<()>,
    clipboard_latest: Mutex<Option<String>>,
    clipboard_seq: AtomicU64,
    /// Millis since `CHUNK_CLOCK` when the current 2026 bracket opened; 0 when
    /// no bracket is open. Restarted per bracket, so each repaint gets its own
    /// wakeup hold.
    sync_hold_since_ms: AtomicU64,
    /// Millis since `CHUNK_CLOCK` when the grid last stopped holding a frame
    /// the viewers could see whole; 0 while it holds one. Unlike the bracket
    /// above this is NOT restarted by the next bracket, because a close the
    /// same socket read reopens over is a frame no viewer ever got to sample:
    /// refreshing here would let an app whose repaints straddle every read
    /// extend the abandon window forever and freeze the view.
    incomplete_since_ms: AtomicU64,
}

impl ViewerSignals {
    fn new() -> Self {
        Self {
            changed_tx: tokio::sync::watch::channel(()).0,
            clipboard_latest: Mutex::new(None),
            clipboard_seq: AtomicU64::new(0),
            sync_hold_since_ms: AtomicU64::new(0),
            incomplete_since_ms: AtomicU64::new(0),
        }
    }

    fn bump_changed(&self) {
        self.changed_tx.send_modify(|_| {});
    }

    fn publish_clipboard(&self, text: &str) {
        if let Ok(mut slot) = self.clipboard_latest.lock() {
            *slot = Some(text.to_string());
        }
        self.clipboard_seq.fetch_add(1, Ordering::Release);
    }

    fn begin_hold(&self, now: u64) {
        let now = now.max(1);
        if self.sync_hold_since_ms.load(Ordering::Relaxed) == 0 {
            self.sync_hold_since_ms.store(now, Ordering::Relaxed);
        }
        if self.incomplete_since_ms.load(Ordering::Relaxed) == 0 {
            self.incomplete_since_ms.store(now, Ordering::Relaxed);
        }
    }

    /// A bracket closed with its bytes applied: the grid holds a whole frame
    /// again, which ends both the wakeup hold and the incomplete run.
    fn end_hold(&self) {
        self.sync_hold_since_ms.store(0, Ordering::Relaxed);
        self.incomplete_since_ms.store(0, Ordering::Relaxed);
    }

    /// Start the next bracket's hold when its opener shares a socket read with
    /// the previous bracket's close. One store, so no sampler observes a gap
    /// where the previous repaint's still half-drawn grid reads as whole.
    ///
    /// A run already under way deliberately keeps running: the frame that
    /// closed mid-read was never in the grid on its own (this same read already
    /// applied the next repaint's opening bytes over it), so counting it as
    /// shown would let a continuously repainting app hold the view forever. A
    /// read that opens, closes and reopens over a settled grid starts one,
    /// because it too leaves a repaint half applied.
    fn restart_hold(&self, now: u64) {
        let now = now.max(1);
        self.sync_hold_since_ms.store(now, Ordering::Relaxed);
        if self.incomplete_since_ms.load(Ordering::Relaxed) == 0 {
            self.incomplete_since_ms.store(now, Ordering::Relaxed);
        }
    }

    /// True while a synchronized-output bracket is open and has not outlived
    /// [`SYNC_HOLD_MAX_MS`]. Gates wakeups and publication. Never outlives
    /// [`Self::incomplete_within`]: once the grid is publishable there is
    /// nothing left to suppress wakeups for.
    pub(crate) fn hold_active(&self) -> bool {
        self.hold_active_at(chunk_now_ms())
    }

    fn hold_active_at(&self, now: u64) -> bool {
        open_within(
            self.sync_hold_since_ms.load(Ordering::Relaxed),
            now,
            SYNC_HOLD_MAX_MS,
        ) && self.incomplete_within(now)
    }

    /// True while the grid holds a frame the app has not finished drawing, up
    /// to [`SYNC_BRACKET_ABANDON_MS`]. Outlives [`Self::hold_active`] so a slow
    /// repaint is served from the last complete frame instead of torn, and is
    /// bounded from the START of the run of brackets none of which produced a
    /// frame a viewer could sample, so tearing is the worst case and a frozen
    /// view is never one.
    fn incomplete_within(&self, now_ms: u64) -> bool {
        open_within(
            self.incomplete_since_ms.load(Ordering::Relaxed),
            now_ms,
            SYNC_BRACKET_ABANDON_MS,
        )
    }
}

/// Whether a hold stamped at `since` (0 = none) is still inside `window_ms`.
fn open_within(since: u64, now_ms: u64, window_ms: u64) -> bool {
    since != 0 && now_ms.saturating_sub(since) < window_ms
}

/// `aoe __vt-pipe <socket>`: the `pipe-pane` forwarder. tmux connects the
/// pane's OUTPUT to this process's stdin and, when armed `-IO`, the pane's
/// INPUT to its stdout (`-O` only leaves stdout on /dev/null), so:
///   - stdin (pane output) -> socket  (a viewer reads it into a vt100 grid)
///   - socket -> stdout (pane input)  (a viewer writes keystrokes, no fork)
///
/// One full-duplex unix socket carries both directions. Unbuffered: direct
/// `write(2)` per chunk so a keystroke is not stalled behind a stdio buffer.
/// Drain-barrier probe and acknowledgement exchanged on the forwarder's
/// control socket. The channel sends [`DRAIN_PROBE`] before installing a
/// snapshot; the forwarder answers [`DRAIN_ACK`] only between forwarding
/// iterations, holding nothing, with its stdin queue empty (#3737).
const DRAIN_PROBE: u8 = b'Q';
const DRAIN_ACK: u8 = b'D';
const DRAIN_GENERATION_BYTES: usize = std::mem::size_of::<u64>();
const DRAIN_FRAME_BYTES: usize = 1 + DRAIN_GENERATION_BYTES;

fn drain_frame(kind: u8, generation: u64) -> [u8; DRAIN_FRAME_BYTES] {
    let mut frame = [0; DRAIN_FRAME_BYTES];
    frame[0] = kind;
    frame[1..].copy_from_slice(&generation.to_le_bytes());
    frame
}

fn read_drain_frame(mut stream: impl std::io::Read) -> std::io::Result<(u8, u64)> {
    let mut frame = [0; DRAIN_FRAME_BYTES];
    stream.read_exact(&mut frame)?;
    Ok((
        frame[0],
        u64::from_le_bytes(frame[1..].try_into().expect("drain frame generation")),
    ))
}

/// One unbuffered `read(2)`, retried on `EINTR`, so pane bytes are either
/// still in the stdin queue (visible to `FIONREAD`) or in the caller's
/// buffer, never hidden inside a std buffer the snapshot fence cannot
/// observe.
fn read_raw(fd: std::os::fd::RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub(crate) fn run_pipe(socket: &str) -> std::io::Result<()> {
    run_pipe_from(libc::STDIN_FILENO, socket)
}

/// Returns as soon as the reader closes the socket, even with the pane idle;
/// tmux then clears the pipe because this process exits.
fn run_pipe_from(stdin_fd: std::os::fd::RawFd, socket: &str) -> std::io::Result<()> {
    use std::io::Write;
    let sock_r = UnixStream::connect(socket)?;
    let sock_w = sock_r.try_clone()?;
    // Drain-barrier control socket next to the data socket. Read-only OSC 52
    // observers bind none; forwarding proceeds regardless.
    let ctl = socket
        .rsplit_once('/')
        .map(|(dir, _)| format!("{dir}/c.sock"))
        .and_then(|p| UnixStream::connect(p).ok());

    // stdin (pane output) -> socket
    std::thread::spawn(move || {
        pump_pane_output(stdin_fd, &sock_w, ctl.as_ref());
        let _ = sock_w.shutdown(std::net::Shutdown::Write);
    });

    // socket -> stdout (pane input)
    let mut sock_r = sock_r;
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 4096];
    loop {
        match sock_r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stdout.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = stdout.flush();
            }
            Err(_) => break,
        }
    }
    Ok(())
}

/// The forwarding half of [`run_pipe`]: pump pane output from `stdin_fd`
/// into `sock_w`, servicing drain-barrier requests on `ctl` between
/// forwarding iterations.
///
/// The barrier is the forwarder's leg of the snapshot ordering boundary
/// (#3737): tmux queues pane output to `pipe-pane` before parsing it into
/// the pane screen, so a capture can already contain bytes that are still
/// inside this process (unread on stdin, or read into the buffer but not
/// yet written to the socket) where no parent-side counter or `FIONREAD`
/// can see them. A probe is therefore acknowledged only at the top of the
/// loop, where this thread holds nothing, and only after forwarding the
/// whole stdin backlog; a probe arriving mid-forward waits out the
/// iteration, which the channel reads as a timeout and answers with Busy.
fn pump_pane_output(stdin_fd: std::os::fd::RawFd, sock_w: &UnixStream, ctl: Option<&UnixStream>) {
    pump_pane_output_with_hook(stdin_fd, sock_w, ctl, &mut || {});
}

fn pump_pane_output_with_hook<F: FnMut()>(
    stdin_fd: std::os::fd::RawFd,
    mut sock_w: &UnixStream,
    ctl: Option<&UnixStream>,
    after_read: &mut F,
) {
    use std::io::Write;
    let mut buf = [0u8; 8192];
    let mut ctl_open = ctl.is_some();
    loop {
        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: match (ctl, ctl_open) {
                    (Some(c), true) => c.as_raw_fd(),
                    _ => -1,
                },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready == -1 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match read_raw(stdin_fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    after_read();
                    if sock_w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if ctl_open && fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let Some(mut ctl) = ctl else {
                unreachable!("ctl_open implies ctl")
            };
            match read_drain_frame(ctl) {
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => ctl_open = false,
                Ok((DRAIN_PROBE, generation)) => {
                    // Forward the backlog first so the ACK covers it; if it cannot be proven
                    // empty, stay silent and let the channel time out into Busy.
                    let mut ack = true;
                    loop {
                        let mut pending: libc::c_int = 0;
                        if unsafe { libc::ioctl(stdin_fd, libc::FIONREAD, &mut pending) } != 0 {
                            ack = false;
                            break;
                        }
                        if pending <= 0 {
                            break;
                        }
                        match read_raw(stdin_fd, &mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if sock_w.write_all(&buf[..n]).is_err() {
                                    return;
                                }
                            }
                            Err(_) => {
                                ack = false;
                                break;
                            }
                        }
                    }
                    if ack {
                        let _ = ctl.write_all(&drain_frame(DRAIN_ACK, generation));
                    }
                }
                Ok(_) | Err(_) => ctl_open = false,
            }
        }
    }
}

#[cfg(test)]
struct TestRendezvous {
    entered: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl TestRendezvous {
    fn new() -> (
        Self,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, observed) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        (Self { entered, resume }, observed, release)
    }

    // Dropping either test endpoint cancels the held operation on unwind.
    fn hold(self) -> bool {
        self.entered.send(()).is_ok() && self.resume.recv().is_ok()
    }
}

#[derive(Default)]
struct DrainControl {
    stream: Option<UnixStream>,
    next_generation: u64,
    #[cfg(test)]
    before_deadline: Option<TestRendezvous>,
    #[cfg(test)]
    next_now: Option<Instant>,
}

/// Ask the forwarder to put every byte it already read from `pipe-pane` onto
/// the data socket. A matching generation acknowledgement and an empty
/// `FIONREAD` queue form one snapshot boundary without reusing an old ACK.
fn drain_forwarder(control: &Mutex<DrainControl>) -> bool {
    drain_forwarder_with_io(control, Instant::now, |stream| read_drain_frame(stream))
}

fn drain_forwarder_with_io(
    control: &Mutex<DrainControl>,
    now: impl Fn() -> Instant,
    mut read_frame: impl FnMut(&mut UnixStream) -> std::io::Result<(u8, u64)>,
) -> bool {
    use std::io::Write;

    let Ok(mut control) = control.lock() else {
        return false;
    };
    #[cfg(test)]
    let before_deadline = control.before_deadline.take();
    #[cfg(test)]
    let fixed_now = control.next_now.take();
    #[cfg(test)]
    let now = || fixed_now.unwrap_or_else(&now);
    let generation = control.next_generation;
    control.next_generation = control.next_generation.wrapping_add(1);
    let Some(stream) = control.stream.as_mut() else {
        return false;
    };
    #[cfg(test)]
    if before_deadline.is_some_and(|boundary| !boundary.hold()) {
        return false;
    }
    let deadline = now() + Duration::from_millis(100);
    if stream
        .write_all(&drain_frame(DRAIN_PROBE, generation))
        .is_err()
    {
        return false;
    }
    loop {
        let Some(remaining) = deadline.checked_duration_since(now()) else {
            return false;
        };
        if stream.set_read_timeout(Some(remaining)).is_err() {
            return false;
        }
        match read_frame(&mut *stream) {
            Ok((DRAIN_ACK, ack_generation)) if ack_generation == generation => return true,
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
}

/// Live channels keyed by tmux session name, held weakly so the entry vanishes
/// once the last viewer drops its `Arc`. `acquire` upgrades or re-arms.
static REGISTRY: LazyLock<Mutex<HashMap<String, Weak<VtChannel>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Per-session arm locks: concurrent `acquire`s for one session must not both
/// run `arm`, because the second `tmux pipe-pane` replaces the first's pipe,
/// and whichever channel then loses the registry race `Drop`s, disabling the
/// SURVIVOR's pipe and leaving the pane with no pipe at all. Serializing the
/// arm makes the loser wait and adopt the winner's live channel instead. Kept
/// separate from `REGISTRY`'s lock, which is taken on every keystroke and
/// must never wait out an arm (~500ms). Entries are pruned once no acquire
/// holds them, so the map tracks in-flight arms, not session history.
static ARM_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Read-only OSC 52 observers need the same in-process sharing as VT grids:
/// `pipe-pane` permits one command per pane, so two browser connections must
/// hold one observer rather than replacing each other's forwarder.
static OSC52_REGISTRY: LazyLock<Mutex<HashMap<String, Weak<Osc52Channel>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static OSC52_ARM_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static SOCK_COUNTER: AtomicU64 = AtomicU64::new(0);
static PIPE_OWNER_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Monotonic base for chunk-arrival timestamps. The reader stamps each chunk's
/// arrival against this (millis), and the TUI capture worker reads the deltas
/// via VtChannel::chunk_timing to drive its repaint-quiescence debounce.
static CHUNK_CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

fn chunk_now_ms() -> u64 {
    CHUNK_CLOCK.elapsed().as_millis() as u64
}

/// Unique lease identity for one armed pipe generation. A process can retain
/// a dead channel while its replacement arms under the same session name, so
/// process identity alone cannot fence stale shutdown and heartbeat calls.
fn new_pipe_owner_id() -> String {
    format!(
        "pipe-{}-{}",
        std::process::id(),
        PIPE_OWNER_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A `(Mutex, Condvar)` pair an in-process poller parks on. Registered via
/// [`VtChannel::set_change_wakeup`]; the reader thread pokes it after every
/// grid change (and on death) so the poller samples the moment output lands
/// instead of after the remainder of a fixed poll interval.
pub(crate) type ChangeWakeup = Arc<(Mutex<u64>, Condvar)>;

/// Poke a registered change wakeup, if any. The slot lock is held only to
/// clone the pair; the pair's own mutex is then taken so the notify
/// serializes with a parker between its `lock` and `wait` (otherwise the
/// wake could fire into the gap and be lost).
fn notify_change_wakeup(slot: &Mutex<Option<ChangeWakeup>>) {
    let pair = match slot.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => None,
    };
    if let Some(pair) = pair {
        if let Ok(mut generation) = pair.0.lock() {
            *generation = generation.wrapping_add(1);
            pair.1.notify_one();
        }
    }
}

/// Lines of scrollback the grid keeps, and how much history the seed pulls from
/// the pane. Matches tmux's default `history-limit` so a freshly armed channel
/// (e.g. after switching away from a session and back) has the pane's history
/// immediately, not just the visible screen.
pub(crate) const SCROLLBACK_LINES: usize = 2000;

fn lookup(session: &str) -> Option<Arc<VtChannel>> {
    REGISTRY
        .lock()
        .unwrap()
        .get(session)
        .and_then(Weak::upgrade)
}

/// The tmux server's pid, which tells a restarted server apart: it renumbers
/// panes from `%0`, so an id alone can name an unrelated pane.
#[cfg(test)]
pub(super) fn server_pid(
    target: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<String> {
    let mut command = crate::tmux::tmux_query_command();
    command.args(["display-message", "-p", "-t", target, "-F", "#{pid}"]);
    let out = deadline.run(&mut command).ok()?;
    if !out.status.success() {
        return None;
    }
    let pid = String::from_utf8(out.stdout).ok()?;
    Some(pid.trim_end_matches('\n').to_string())
}

/// The held channel's pane, kept after its socket fails while the pane is
/// still in `session` on the server it was armed on.
pub(crate) fn channel_pane_id(
    session: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<String> {
    let channel = lookup(session)?;
    (channel.is_alive()
        || crate::tmux::utils::session_holds_pane(
            session,
            Some(&channel.server_pid),
            &channel.target,
            deadline,
        ))
    .then(|| channel.target.clone())
}

fn lookup_osc52(session: &str) -> Option<Arc<Osc52Channel>> {
    OSC52_REGISTRY
        .lock()
        .unwrap()
        .get(session)
        .and_then(Weak::upgrade)
}

/// DECCKM state of `session`'s pane as its *live* grid last saw it, readable
/// whether or not the channel accepts socket input: `send-keys -H` is as
/// literal as the socket, so the web terminal re-encodes cursor keys either
/// way. `None` when no live channel exists.
pub(crate) fn cursor_mode(session: &str) -> Option<bool> {
    lookup(session)
        .filter(|c| c.is_alive())
        .map(|c| c.app_cursor.load(Ordering::Relaxed))
}

/// Select the live input writer before attempting delivery. A failed write must
/// not fall back to another writer because it may already have delivered bytes.
pub(crate) fn live_input_writer(session: &str) -> Option<Arc<VtChannel>> {
    lookup(session).filter(|channel| channel.input && channel.is_alive())
}

pub(crate) fn cursor_mode_for_pane(
    session: &str,
    pane: &crate::session::LegacyToolObservation,
) -> Option<bool> {
    lookup(session)
        .filter(|channel| channel.is_alive() && channel.matches_input_pane(pane))
        .map(|channel| channel.input_cursor_mode())
}

/// tmux's paste: LF becomes CR, wrapped in bracketed-paste markers only when the pane
/// enabled DECSET 2004.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let body = text.replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{body}\x1b[201~").into_bytes()
    } else {
        body.into_bytes()
    }
}

/// Single-quote a path for the `/bin/sh -c` line `tmux pipe-pane` runs.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The pane's geometry AND cursor in one `display-message` fork:
/// `(pane_width, pane_height, cursor_x, cursor_y)`, the cursor 0-based in
/// visible-screen coordinates, the space [`reconcile_step`] compares the grid's
/// cursor in once the two agree on geometry. [`seeded_cursor_row`] is what maps
/// it onto a grid whose height differs.
///
/// Folded into the geometry probe rather than run as a second fork because
/// [`VtChannel::reconcile_grid`] needs both on the same once-a-second budget:
/// the cursor is its drift detector and the geometry is its resize trigger.
fn pane_size_cursor(
    target: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<(u16, u16, u16, u16)> {
    let mut command = crate::tmux::tmux_command();
    command.args([
        "display-message",
        "-p",
        "-t",
        target,
        "-F",
        "#{pane_width} #{pane_height} #{cursor_x} #{cursor_y}",
    ]);
    let out = deadline.run(&mut command).ok()?;
    if !out.status.success() {
        return None;
    }
    parse_size_cursor(&String::from_utf8_lossy(&out.stdout))
}

/// Parse the four whitespace-separated fields `pane_size_cursor` asks tmux for.
/// Split out of the fork so the failure modes are testable: a pane that vanished
/// mid-probe, or a tmux that could not resolve a format, yields a short or
/// non-numeric line, and this must report `None` rather than a partial tuple.
/// A half-read cursor would look like drift to `reconcile_step` and reseed the
/// grid once a second, which is the flicker the drift detector exists to avoid.
fn parse_size_cursor(raw: &str) -> Option<(u16, u16, u16, u16)> {
    let mut it = raw.split_whitespace();
    let w = it.next()?.parse().ok()?;
    let h = it.next()?.parse().ok()?;
    let cx = it.next()?.parse().ok()?;
    let cy = it.next()?.parse().ok()?;
    Some((w, h, cx, cy))
}

/// What one [`VtChannel::reconcile_grid`] pass should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GridReconcile {
    /// Grid agrees with the pane; clear any armed drift.
    InSync,
    /// Geometry changed: adopt the new size and reseed.
    Resize,
    /// Cursor disagrees for the first time. Remember the generation it was seen
    /// at; a racing probe resolves itself by the next pass.
    ArmDrift,
    /// Cursor still disagrees a full pass later with no output in between, so
    /// the grid is genuinely diverged from tmux. Reseed.
    Reseed,
}

/// Decide what a reconcile pass does, given the pane as tmux reports it, the
/// grid's own geometry and cursor, the grid generation a drift was first armed
/// at (`pending`), and the current generation.
///
/// Geometry wins: a resize reseeds anyway, so there is no point ruling on a
/// cursor that the reflow is about to move.
///
/// The cursor check is the grid's resync for a pane that is being watched but
/// never resizes. `pipe-pane` is a one-way byte stream with no
/// acknowledgement, so any byte the grid misses (or applies twice) is a
/// permanent divergence, and before this the only reseed was on a size change:
/// a pane that never resized stayed wrong indefinitely.
///
/// Confirming across two passes is what keeps it from firing on a race. The
/// probe is a fork, so a pane that emits output between the grid's last applied
/// chunk and the probe legitimately reports a cursor the grid has not reached
/// yet. `grid_gen` is the discriminator: it is bumped by every parsed chunk, so
/// an unchanged generation across two passes a second apart means the grid took
/// no output, and pipe-pane delivers every byte tmux wrote, so the pane emitted
/// none either. A cursor that still disagrees under those conditions cannot be
/// explained by a race. Streaming output keeps bumping the generation and so
/// never reaches `Reseed`, which is what stops a busy full-screen agent from
/// reseeding (and flickering) once a second.
fn reconcile_step(
    tmux: (u16, u16, u16, u16),
    grid: (u16, u16, u16, u16),
    pending: Option<u64>,
    grid_gen: u64,
) -> GridReconcile {
    let (tw, th, tcx, tcy) = tmux;
    let (gw, gh, gcx, gcy) = grid;
    if (tw, th) != (gw, gh) {
        return GridReconcile::Resize;
    }
    // Compare the last column as one bucket: a pending wrap reports
    // `cursor_x == pane_width`, but a seeded CUP clamps to `cols - 1`.
    let last_col = tw.saturating_sub(1);
    if (tcx.min(last_col), tcy) == (gcx.min(last_col), gcy) {
        return GridReconcile::InSync;
    }
    match pending {
        Some(gen) if gen == grid_gen => GridReconcile::Reseed,
        _ => GridReconcile::ArmDrift,
    }
}

/// The pane state a seed needs that `capture-pane -e` can't carry: the terminal
/// modes the wheel-forward / scroll logic keys off, plus the real cursor
/// position and DECTCEM (show/hide) flag. `capture-pane` returns cell text and
/// SGR only, so without these the seeded parser has default modes and its cursor
/// stranded wherever the last replayed glyph ended (issue #2902).
///
/// `PartialEq` is the seed's race guard: `capture_seed_snapshot` probes this
/// state before and after the `capture-pane` fork and retries while the two
/// disagree, so a pane that scrolled, moved its cursor, or flipped screens
/// mid-seed can't stamp a stale position into the fresh grid. `history_size`
/// exists for that comparison alone, mirroring the drift fields
/// `merge_cursor_probes` trusts on the legacy capture path; `pane_height` also
/// anchors [`seeded_cursor_row`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PaneSeedState {
    alt: bool,
    mouse: bool,
    mouse_sgr: bool,
    /// `#{mouse_all_flag}`: any-event tracking (DEC 1003), which the hover
    /// forwarding keys off (#2904).
    mouse_all: bool,
    /// Cursor column / row in the pane's *visible-screen* coordinates (0-based),
    /// straight from tmux `#{cursor_x}` / `#{cursor_y}`.
    cursor_x: u16,
    cursor_y: u16,
    /// `#{cursor_flag}`: whether the app is showing the hardware cursor.
    cursor_visible: bool,
    /// `#{keypad_cursor_flag}`: DECCKM (application cursor keys). Without
    /// this seed, a channel armed while an app is already in
    /// application-cursor mode (vim, a full-screen agent) encodes arrows as
    /// `ESC [ A` instead of `ESC O A` until the app happens to re-emit the
    /// mode, and arrow keys misbehave in the meantime.
    app_cursor: bool,
    /// `#{history_size}`: scroll detector for the pre/post agreement check. A
    /// pane that scrolled between the probes grew its history, even when the
    /// cursor stayed pinned to the same bottom row.
    history_size: u32,
    /// `#{pane_height}`: resize detector for the same check, and the height
    /// [`seeded_cursor_row`] counts `cursor_y` back from; a resize mid-seed
    /// invalidates the coordinate space `cursor_y` was reported in.
    pane_height: u16,
    /// `#{pane_width}`: the other resize axis. A width-only resize rewraps the
    /// pane content, so a body captured before it pairs with stale geometry
    /// even when height, history, and cursor all happen to compare equal.
    pane_width: u16,
    /// `#{bracket_paste_flag}`: DECSET 2004. A paste through the channel is
    /// wrapped in bracketed-paste markers only when the parser has this mode,
    /// so a channel armed after the app enabled it (agents set it once at
    /// startup) would otherwise send each pasted line break as Enter.
    bracketed_paste: bool,
}

/// The `display-message` format both seed probes share. Field order matches
/// [`parse_seed_state`].
const SEED_STATE_FMT: &str = "#{alternate_on} #{mouse_any_flag} #{mouse_sgr_flag} #{mouse_all_flag} #{cursor_x} #{cursor_y} #{cursor_flag} #{keypad_cursor_flag} #{history_size} #{pane_height} #{pane_width} #{bracket_paste_flag}";

/// Parse one [`SEED_STATE_FMT`] line. Missing or malformed fields fall back to
/// the same defaults the old single-probe parser used, so a truncated line
/// still yields a usable (if conservative) state.
fn parse_seed_state(line: &str) -> PaneSeedState {
    let mut it = line.split_whitespace();
    let alt = it.next().map(|f| f != "0").unwrap_or(false);
    let mouse = it.next().map(|f| f != "0").unwrap_or(false);
    let mouse_sgr = it.next().map(|f| f != "0").unwrap_or(false);
    let mouse_all = it.next().map(|f| f != "0").unwrap_or(false);
    let cursor_x = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let cursor_y = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let cursor_visible = it.next().map(|f| f != "0").unwrap_or(true);
    let app_cursor = it.next().map(|f| f != "0").unwrap_or(false);
    let history_size = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let pane_height = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let pane_width = it.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let bracketed_paste = it.next().map(|f| f == "1").unwrap_or(false);
    PaneSeedState {
        alt,
        mouse,
        mouse_sgr,
        mouse_all,
        cursor_x,
        cursor_y,
        cursor_visible,
        app_cursor,
        history_size,
        pane_height,
        pane_width,
        bracketed_paste,
    }
}

/// Query the pane's seed state in one `display-message` round-trip (the live
/// path is fork-sensitive, #2822, so modes and cursor share a single call).
fn pane_seed_state(
    target: &str,
    deadline: &crate::tmux::TmuxCommandDeadline,
) -> Option<PaneSeedState> {
    let mut command = crate::tmux::tmux_command();
    command.args(["display-message", "-p", "-t", target, "-F", SEED_STATE_FMT]);
    let out = deadline.run(&mut command).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_seed_state(&String::from_utf8_lossy(&out.stdout)))
}

/// Translate bare LF to CRLF so `capture-pane` seed rows (LF-separated) each
/// start at column 0 in the parser instead of staircasing off the previous
/// row's end column. An existing CR is left alone, so a stream that already
/// uses CRLF is unchanged. `capture-pane` never emits CR, so in practice this
/// just inserts one before each LF.
fn lf_to_crlf(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 40 + 8);
    let mut prev = 0u8;
    for &b in raw {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
}

/// Why no VT channel is available. `PipeOwned` is a confirmed live competing owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VtUnavailable {
    PipeOwned,
    Other,
}

/// (Re)build `parser` from tmux's authoritative `capture-pane` at `cols`x`rows`,
/// resetting any prior content. `pipe-pane` carries only the app's incremental
/// output, never tmux's reflow, so on a resize a grid that merely `set_size`d
/// itself would keep its pre-resize layout while the app reprints onto it,
/// duplicating the prompt and stranding the cursor on the wrong row (the app
/// may never emit anything else, so the divergence is permanent). Rebuilding
/// from `capture-pane` re-syncs the grid to tmux exactly.
///
/// The seed is rendered content (`capture-pane -e`), so it carries no DEC
/// private-mode SETs, no cursor position, and no DECTCEM state. The pane's
/// modes, cursor, and hide flag come from [`capture_seed_snapshot`] and are
/// woven into the byte stream by [`assemble_seed_stream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VtRefreshResult {
    Refreshed,
    Busy,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum VtLifecycle {
    /// The pipe was armed but its reader has not connected yet.
    Starting,
    /// The reader is connected and the grid may be sampled.
    Live,
    /// The forwarder disconnected and callers may try to recover.
    Failed,
}

impl VtLifecycle {
    fn load(state: &AtomicU8) -> Self {
        match state.load(Ordering::Acquire) {
            x if x == Self::Live as u8 => Self::Live,
            x if x == Self::Failed as u8 => Self::Failed,
            _ => Self::Starting,
        }
    }

    fn store(self, state: &AtomicU8) {
        state.store(self as u8, Ordering::Release);
    }

    fn fail(state: &AtomicU8) {
        let mut current = state.load(Ordering::Acquire);
        loop {
            if current == Self::Failed as u8 {
                return;
            }
            match state.compare_exchange_weak(
                current,
                Self::Failed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(next) => current = next,
            }
        }
    }
}
#[derive(Clone, Copy)]
struct SeedGuard<'a> {
    chunk: Option<(&'a AtomicU64, &'a AtomicU64, u64)>,
    pipe: Option<&'a UnixStream>,
}

/// Grid generation and received chunk sequence, sampled for one capture.
type SeedFenceSample = (Option<u64>, Option<u64>);

struct SeedInstallFence<'a> {
    snapshot: Option<&'a Mutex<()>>,
    socket: Option<&'a Mutex<Option<UnixStream>>>,
    control: Option<&'a Mutex<DrainControl>>,
}

struct DrainedSeedGuard<'a> {
    guard: SeedGuard<'a>,
    control: &'a Mutex<DrainControl>,
}

/// The channel state one seed writes into. Bundled because they always travel
/// together and are the same four handles the reader thread holds.
struct SeedSink<'a> {
    parser: &'a Mutex<Grid>,
    app_cursor: &'a AtomicBool,
    grid_gen: &'a AtomicU64,
}

/// Only a landed swap may move the channel's recorded geometry: a Busy or
/// Failed refresh left the previous grid in service.
fn refresh_commits_geometry(result: VtRefreshResult) -> bool {
    result == VtRefreshResult::Refreshed
}

fn seed_parser(
    target: &str,
    sink: SeedSink<'_>,
    guarded: bool,
    size: (u16, u16),
    deadline: &crate::tmux::TmuxCommandDeadline,
    chunk: Option<(&AtomicU64, &AtomicU64)>,
    fence: SeedInstallFence<'_>,
) -> VtRefreshResult {
    seed_parser_with(sink, guarded, size, chunk, fence, |sample| {
        capture_seed_stream(target, size, deadline, sample)
    })
}

/// Capture through `capture` and install behind the fence. `guarded` enables
/// the generation guard; `chunk` is the reader's received/settled pair.
fn seed_parser_with(
    sink: SeedSink<'_>,
    guarded: bool,
    size: (u16, u16),
    chunk: Option<(&AtomicU64, &AtomicU64)>,
    fence: SeedInstallFence<'_>,
    capture: impl FnOnce(&mut dyn FnMut() -> SeedFenceSample) -> Option<(Vec<u8>, SeedFenceSample)>,
) -> VtRefreshResult {
    let grid_gen = sink.grid_gen;
    let mut sample = || -> SeedFenceSample {
        (
            guarded.then(|| grid_gen.load(Ordering::Relaxed)),
            chunk.map(|(received, _)| received.load(Ordering::Acquire)),
        )
    };
    let Some((stream, (since, expected))) = capture(&mut sample) else {
        return VtRefreshResult::Failed;
    };
    let guard = SeedGuard {
        chunk: chunk
            .zip(expected)
            .map(|((received, settled), expected)| (received, settled, expected)),
        pipe: None,
    };
    install_seeded_parser(sink, since, &stream, size, guard, fence)
}

/// Install a captured snapshot behind the fence. Split from the capture above
/// so the ordering boundary can be driven without forking tmux for a pane.
fn install_seeded_parser(
    sink: SeedSink<'_>,
    since: Option<u64>,
    stream: &[u8],
    size: (u16, u16),
    guard: SeedGuard<'_>,
    fence: SeedInstallFence<'_>,
) -> VtRefreshResult {
    let (Some(snapshot), Some(socket), Some(control)) =
        (fence.snapshot, fence.socket, fence.control)
    else {
        return swap_seeded_parser(sink, since, stream, size, guard);
    };
    let Ok(_snapshot) = snapshot.lock() else {
        return VtRefreshResult::Failed;
    };
    // Clone the socket and release the mutex before draining: the drain waits up
    // to 100 ms and `write_input` needs the same mutex.
    let pipe = match socket.lock() {
        Ok(guard) => match guard.as_ref() {
            Some(stream) => match stream.try_clone() {
                Ok(clone) => Some(clone),
                Err(_) => return VtRefreshResult::Failed,
            },
            None => None,
        },
        Err(_) => return VtRefreshResult::Failed,
    };
    let guard = SeedGuard {
        pipe: pipe.as_ref(),
        ..guard
    };
    swap_drained_seeded_parser(
        sink,
        since,
        stream,
        size,
        DrainedSeedGuard { guard, control },
    )
}
/// Capture the pane and weave its modes and cursor into one replayable byte
/// stream, or `None` when the pane could not be captured. `sample` runs
/// immediately before the capture fork, and its value is returned with the
/// snapshot it fences.
fn capture_seed_stream<S>(
    target: &str,
    size: (u16, u16),
    deadline: &crate::tmux::TmuxCommandDeadline,
    sample: impl FnMut() -> S,
) -> Option<(Vec<u8>, S)> {
    let (cols, rows) = size;
    let (mut body, state, sampled) = capture_seed_snapshot(target, (cols, rows), deadline, sample)?;
    crate::tmux::wraps::relink_continuations(
        target,
        &mut body.rows,
        &body.wraps,
        state.pane_height,
        deadline,
    );
    let stream = assemble_seed_stream(&body.rows, &body.wraps, &state, (cols, rows));
    Some((stream, sampled))
}

fn pipe_has_unread_bytes(pipe: &UnixStream) -> bool {
    let mut unread: libc::c_int = 0;
    // FIONREAD writes one c_int through this valid pointer without consuming
    // the socket's receive queue.
    unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut unread) != 0 || unread > 0 }
}

/// Replace `parser` with a fresh grid built from `stream`, unless the reader
/// applied a chunk since generation `since` or has not settled the expected
/// chunk sequence.
///
/// The guards are the ordering boundary between the snapshot and `pipe-pane`
/// consumption (#3617). `capture_seed_stream` forks tmux, so `run_reader` can
/// take the parser lock first and apply a chunk that the snapshot does not
/// contain; replacing the parser would then drop that chunk from both grids.
/// Generation changes fence applied chunks, the received/settled pair fences a
/// chunk queued on this parser lock, and `FIONREAD` fences bytes the reader has
/// not claimed yet.
///
/// A raced swap is abandoned rather than retried inline: the old parser holds
/// the newer output, so leaving it alone is the safe side, and initial arming
/// retries on its own cadence. `since` of `None` disables only the
/// generation guard for callers whose current grid is stale by definition.
fn swap_seeded_parser(
    sink: SeedSink<'_>,
    since: Option<u64>,
    stream: &[u8],
    size: (u16, u16),
    guard: SeedGuard<'_>,
) -> VtRefreshResult {
    let SeedSink {
        parser,
        app_cursor,
        grid_gen,
    } = sink;
    let Ok(mut p) = parser.lock() else {
        return VtRefreshResult::Failed;
    };
    if since.is_some_and(|generation| generation != grid_gen.load(Ordering::Relaxed))
        || guard.chunk.is_some_and(|(received, settled, expected)| {
            received.load(Ordering::Acquire) != expected
                || settled.load(Ordering::Acquire) != expected
        })
        || guard.pipe.is_some_and(pipe_has_unread_bytes)
    {
        return VtRefreshResult::Busy;
    }
    let (cols, rows) = size;
    *p = new_parser(rows, cols, SCROLLBACK_LINES);
    feed_whole(&mut p, stream);
    app_cursor.store(p.screen().application_cursor(), Ordering::Relaxed);
    grid_gen.fetch_add(1, Ordering::Relaxed);
    VtRefreshResult::Refreshed
}

/// Install a snapshot only after the pipe-pane forwarder has acknowledged that
/// its pre-capture input is visible on the reader socket.
fn swap_drained_seeded_parser(
    sink: SeedSink<'_>,
    since: Option<u64>,
    stream: &[u8],
    size: (u16, u16),
    drained_guard: DrainedSeedGuard<'_>,
) -> VtRefreshResult {
    if !drain_forwarder(drained_guard.control) {
        return VtRefreshResult::Busy;
    }
    swap_seeded_parser(sink, since, stream, size, drained_guard.guard)
}
/// How many times [`capture_seed_snapshot`] re-runs the probe/capture/probe
/// round before settling for its last (possibly raced or off-geometry)
/// snapshot. Each retry costs two forks plus a short settle sleep, and only
/// fires while the pane is changing or is not yet at the size being seeded, so
/// the bound is about capping seed latency on a pane that streams continuously
/// or is mid-resize, not about a steady state.
const SEED_PROBE_ATTEMPTS: usize = 3;

/// Pause between disagreeing seed attempts, letting a mid-flight burst (a
/// clear-then-reprint, an alt-screen flip) finish before the re-probe.
const SEED_RETRY_SETTLE: Duration = Duration::from_millis(5);

/// How many times arming re-runs the whole snapshot-and-install cycle when the
/// install fences against a chunk that landed during the capture. A busy pane
/// loses that race often; a handful of attempts finds a gap between repaints.
const SEED_INSTALL_ATTEMPTS: usize = 8;
/// Pause between those attempts. Long enough to clear a repaint burst, short
/// enough that eight of them stay well inside the tmux command deadline.
const SEED_INSTALL_RETRY: Duration = Duration::from_millis(20);

/// One `capture-pane -e` body plus a [`PaneSeedState`] that is KNOWN to
/// describe the same instant, or `None` when the pane is gone.
///
/// The state probe and the capture are separate tmux commands, and tmux
/// processes pane output between them: a seed taken while the pane streams,
/// clears, or flips the alternate screen would otherwise pair a stale cursor
/// (or screen-mode prefix) with newer cells, and `cursor_from_screen` stamps
/// the seeded position `position_reliable`, so the misplaced caret sticks
/// until the next output chunk moves it (the legacy capture path documents
/// this same race at ~100% of frames against a fast-scrolling pane, which is
/// why `capture_pane_with_cursor` double-probes). Guard the seed the same way:
/// probe, then run the capture and a second probe in ONE tmux invocation, and
/// accept the snapshot only when the two probes agree. On disagreement retry
/// after a short settle; a pane still changing after the last attempt seeds
/// from the final snapshot (its post-probe rode the same fork as the capture,
/// so it is the tightest pairing available, and the next live chunk heals any
/// residue).
fn capture_seed_snapshot<S>(
    target: &str,
    want: (u16, u16),
    deadline: &crate::tmux::TmuxCommandDeadline,
    mut sample: impl FnMut() -> S,
) -> Option<(SeedBody, PaneSeedState, S)> {
    let seed_start = format!("-{SCROLLBACK_LINES}");
    let joined_mark = crate::tmux::wraps::sentinel();
    let mut last: Option<(SeedBody, PaneSeedState, S)> = None;
    for attempt in 0..SEED_PROBE_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(SEED_RETRY_SETTLE);
        }
        // A failure mid-retry falls back to the last self-consistent snapshot.
        let Some(pre) = pane_seed_state(target, deadline) else {
            break;
        };
        // The alternate screen has no scrollback; `-N` keeps styled trailing fills.
        let mut capture = vec!["capture-pane", "-t", target, "-p", "-e", "-N"];
        if !pre.alt {
            capture.extend_from_slice(&["-S", &seed_start]);
        }
        // The same window again with wrapped rows joined, for the wrap flags.
        let mut args = capture.clone();
        args.extend_from_slice(&[
            ";",
            "display-message",
            "-p",
            "-t",
            target,
            &joined_mark,
            ";",
        ]);
        capture[4] = "-J";
        args.extend_from_slice(&capture);
        args.extend_from_slice(&[
            ";",
            "display-message",
            "-p",
            "-t",
            target,
            "-F",
            SEED_STATE_FMT,
        ]);
        let mut command = crate::tmux::tmux_command();
        command.args(&args);
        // tmux parses pane output before running a later command, so every chunk the
        // reader already holds is in this capture.
        let sampled = sample();
        let Ok(out) = deadline.run(&mut command) else {
            break;
        };
        if !out.status.success() {
            break;
        }
        let (captured, probe_line) = split_seed_capture(&out.stdout);
        // A chained invocation can exit 0 with the probe dropped.
        if !is_probe_line(probe_line) {
            break;
        }
        let Some((body, joined)) = crate::tmux::wraps::split_at_sentinel(captured, &joined_mark)
        else {
            break;
        };
        let wraps = crate::tmux::wraps::soft_wraps(
            &String::from_utf8_lossy(body),
            &String::from_utf8_lossy(joined),
        );
        let post = parse_seed_state(probe_line);
        let agreed = pre == post;
        // A capture at the wanted geometry is worth one more probe.
        let at_want = (post.pane_width, post.pane_height) == want;
        last = Some((
            SeedBody {
                rows: body.to_vec(),
                wraps,
            },
            post,
            sampled,
        ));
        if agreed && at_want {
            return last;
        }
    }
    if let Some((_, state, _)) = last.as_ref() {
        tracing::debug!(
            %target,
            attempts = SEED_PROBE_ATTEMPTS,
            probe = ?(state.pane_width, state.pane_height),
            want = ?want,
            "vt seed: no settled snapshot at the target geometry; seeding from last"
        );
    }
    last
}

/// A seed's `capture-pane -e` rows and which of them soft-wrap.
struct SeedBody {
    rows: Vec<u8>,
    wraps: Vec<u32>,
}

/// Whether a chained-output line is plausibly the [`SEED_STATE_FMT`] probe
/// rather than a swallowed capture row: the probe's exact field count, every
/// token numeric. Guards the one hole in the chained transport, verified
/// against tmux 3.6: the invocation exits 0 even when its `display-message`
/// half silently fails (the pane died between the sub-commands), so status
/// alone cannot prove the probe line is present. The last field,
/// `#{bracket_paste_flag}`, expands to nothing on a tmux that predates it, so a
/// line one token short is still the probe (2004 then seeds off, as before).
fn is_probe_line(line: &str) -> bool {
    let full = SEED_STATE_FMT.split_whitespace().count();
    let mut tokens = 0usize;
    for tok in line.split_whitespace() {
        if tok.bytes().any(|b| !b.is_ascii_digit()) {
            return false;
        }
        tokens += 1;
    }
    tokens == full || tokens == full - 1
}

/// Split a chained `capture-pane ; display-message` output into the capture
/// body and the trailing probe line. The probe is the LAST line; everything
/// before it (including its own trailing newline, which
/// [`strip_trailing_row_terminator`] later drops) is the verbatim capture
/// body, so blank padded rows survive the split byte-for-byte.
fn split_seed_capture(raw: &[u8]) -> (&[u8], &str) {
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    match trimmed.iter().rposition(|&b| b == b'\n') {
        Some(idx) => (
            &trimmed[..=idx],
            std::str::from_utf8(&trimmed[idx + 1..]).unwrap_or(""),
        ),
        // Single line: no body, just the probe.
        None => (b"", std::str::from_utf8(trimmed).unwrap_or("")),
    }
}

/// Assemble the byte stream that seeds a fresh parser from a `capture-pane -e`
/// body plus the pane's queried [`PaneSeedState`]. Pure (no tmux), so the
/// coordinate mapping is unit-testable.
///
/// Order matters: the DEC private-mode SETs come first (the body carries none),
/// then the CRLF-normalised body (capture-pane joins rows with bare LF; the
/// parser needs CR to reset the column or each row staircases), then an SGR
/// reset, an absolute CUP and the DECTCEM show/hide.
///
/// The body is fed faithfully, including the blank rows capture-pane pads out to
/// the full pane height, so the parser's visible screen replicates the pane
/// whenever the two are the same height. When they are not, the surplus rows
/// scroll into the grid's history and [`seeded_cursor_row`] carries the cursor
/// with them; the cells stay offset until a reseed at matching geometry. Only the single trailing line terminator is dropped:
/// with it, the final `\n` would push the whole screen up one row (the top row
/// scrolls into history) and misplace every cell. The CUP that follows carries
/// `#{cursor_x}` and the row [`seeded_cursor_row`] maps `#{cursor_y}` onto.
/// Without it the parser's cursor lands after the last replayed glyph,
/// bottom-right for a full-screen app, until the first live chunk carries the
/// app's own escapes (issue #2902).
fn assemble_seed_stream(
    body: &[u8],
    wraps: &[u32],
    state: &PaneSeedState,
    (cols, rows): (u16, u16),
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(body.len() + 32);
    if state.alt {
        out.extend_from_slice(b"\x1b[?1049h");
    }
    // 1003 subsumes 1000; replay whichever the app asked for.
    if state.mouse_all {
        out.extend_from_slice(b"\x1b[?1003h");
    } else if state.mouse {
        out.extend_from_slice(b"\x1b[?1000h");
    }
    if state.mouse_sgr {
        out.extend_from_slice(b"\x1b[?1006h");
    }
    // DECCKM: seed application-cursor mode so arrow keys encode correctly
    // (`ESC O A`) from the first keystroke after arming, instead of waiting
    // for the app to re-emit the mode. `seed_parser` reads the resulting
    // `application_cursor()` off the parser into the channel's `app_cursor`,
    // which is what the input path keys off.
    if state.app_cursor {
        out.extend_from_slice(b"\x1b[?1h");
    }
    // DECSET 2004: seed bracketed paste so the input writer wraps a paste in
    // markers from the first paste after arming, instead of sending each line
    // break as Enter until the app happens to re-emit the mode.
    if state.bracketed_paste {
        out.extend_from_slice(b"\x1b[?2004h");
    }
    out.extend_from_slice(&seed_rows(body, wraps, cols));
    // capture-pane's trailing SGR is the last captured cell's style, not the
    // pane's pen, which tmux does not report. Apps send no SGR for plain text
    // after their own reset, so continuing that style would paint it on.
    out.extend_from_slice(b"\x1b[0m");
    // 1-based CUP, clamped to the grid.
    let cy = seeded_cursor_row(body, state, rows).min(rows.saturating_sub(1)) + 1;
    let cx = state.cursor_x + 1;
    out.extend_from_slice(format!("\x1b[{cy};{cx}H").as_bytes());
    out.extend_from_slice(if state.cursor_visible {
        b"\x1b[?25h"
    } else {
        b"\x1b[?25l"
    });
    out
}

/// `body`'s rows as CRLF lines, except that a soft-wrapped row filling the grid
/// runs straight into the next one: the parser then wraps it itself and flags
/// the row as tmux had. A wrapped row that does not fill `cols` (a capture at
/// another width) keeps its line break, so the layout never shifts.
fn seed_rows(body: &[u8], wraps: &[u32], cols: u16) -> Vec<u8> {
    let body = strip_trailing_row_terminator(body);
    if wraps.is_empty() {
        return lf_to_crlf(body);
    }
    let rows: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    // Measured on a grid of its own, so a glyph a selector widens counts as
    // the seeded grid will draw it.
    let mut probe = vt100::Parser::new(
        NonZeroU16::new(2).expect("nonzero"),
        NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
        0,
    );
    let mut fills = |row: &[u8]| {
        probe.process(b"\x1bc");
        probe.process(row);
        let screen = probe.screen();
        let last = screen.cell(0, cols.saturating_sub(1));
        !screen.row_wrapped(0) && last.is_some_and(|c| c.has_contents() || c.is_wide_continuation())
    };
    let mut out = Vec::with_capacity(body.len() + rows.len());
    for (i, row) in rows.iter().enumerate() {
        out.extend_from_slice(row);
        if i + 1 == rows.len() {
            break;
        }
        // tmux, like vt100, does not flag a row a wide glyph left a column
        // short, so a flagged row fills the pane it was captured from.
        if !(wraps.binary_search(&(i as u32)).is_ok() && fills(row)) {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

/// The seeded grid's own row for the pane cursor tmux reported at
/// `state.cursor_y`.
///
/// tmux counts `cursor_y` from the top of the pane's visible screen, so that is
/// the grid's row only while the grid is exactly as tall as the pane the body
/// came from. A reseed racing a `resize-window` breaks that: the capture reads
/// the pane at its old, taller height, the surplus rows scroll off the top of
/// the shorter grid and carry the pane's content up with them, and a bare
/// `cursor_y` leaves the cursor parked that many rows BELOW the content. The
/// app's next redraw prints its prompt there, so the grid ends up holding two
/// prompt rows where the pane has one, and no reconcile can see it: grid and
/// pane still agree on geometry and on the cursor, only the cells differ.
///
/// Bottom-anchoring the row survives a mismatch either way, and reduces to
/// `cursor_y` whenever the two heights agree. A `pane_height` of 0 means the
/// probe carried no geometry, so keep the plain mapping there.
///
/// `tui::home::render::map_live_preview_cursor` bottom-anchors the same pane
/// cursor onto the TUI preview rect (#2742, #3515); keep the two in step.
fn seeded_cursor_row(body: &[u8], state: &PaneSeedState, rows: u16) -> u16 {
    if state.pane_height == 0 {
        return state.cursor_y;
    }
    let fed = strip_trailing_row_terminator(body);
    let body_rows = if fed.is_empty() {
        0
    } else {
        u16::try_from(fed.iter().filter(|&&b| b == b'\n').count() + 1).unwrap_or(u16::MAX)
    };
    // Rows of the body the grid still shows; the rest scrolled into history.
    let visible = body_rows.min(rows);
    visible.saturating_sub(state.pane_height.saturating_sub(state.cursor_y))
}

/// Drop the single trailing line terminator (`\n` or `\r\n`) from a
/// `capture-pane` body. capture-pane terminates every row it emits, so the last
/// row carries a trailing newline that, if fed, scrolls the whole screen up one
/// row. The blank rows capture-pane pads the body with are kept: they hold the
/// visible screen at its true position so the seeded cursor's absolute row lands
/// on the right cell.
fn strip_trailing_row_terminator(raw: &[u8]) -> &[u8] {
    match raw.split_last() {
        Some((b'\n', rest)) => match rest.split_last() {
            Some((b'\r', rest2)) => rest2,
            _ => rest,
        },
        _ => raw,
    }
}

/// `pipe-pane -O` landed in tmux 2.8; 3.4 is the floor for arming a channel at
/// all. Older tmux (or a `tmux -V` we can't parse) falls back to the capture
/// path. Cached: the server version doesn't change under a running aoe.
fn tmux_supports_pipe_pane_io(deadline: &crate::tmux::TmuxCommandDeadline) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cached_tmux_support(&SUPPORTED, || {
        parse_tmux_pipe_support(&tmux_version(deadline)?)
    })
}

/// Whether keystrokes may ride the pipe's `-I` side. Through 3.7a, a pane that
/// exits under `remain-on-exit` frees its pty event but keeps its pipe, so the
/// next byte the pipe process writes is a NULL `bufferevent_write` that kills
/// the whole tmux server and every session on it (upstream fix f751d3f, after
/// 3.7a). Below that, channels arm `-O` only and input stays on `send-keys`.
fn tmux_supports_pipe_pane_input(deadline: &crate::tmux::TmuxCommandDeadline) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cached_tmux_support(&SUPPORTED, || {
        parse_tmux_pipe_input_support(&tmux_version(deadline)?)
    })
}

fn tmux_version(deadline: &crate::tmux::TmuxCommandDeadline) -> Option<String> {
    let mut command = crate::tmux::tmux_command();
    command.arg("-V");
    let out = deadline.run(&mut command).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn cached_tmux_support(
    cache: &std::sync::OnceLock<bool>,
    probe: impl FnOnce() -> Option<bool>,
) -> bool {
    if let Some(supported) = cache.get() {
        return *supported;
    }
    let Some(supported) = probe() else {
        return false;
    };
    let _ = cache.set(supported);
    supported
}

pub(super) fn parse_tmux_pipe_support(version: &str) -> Option<bool> {
    parse_tmux_version(version).map(|v| v >= (3, 4))
}

pub(super) fn parse_tmux_pipe_input_support(version: &str) -> Option<bool> {
    parse_tmux_version(version).map(|v| v >= (3, 8))
}

fn parse_tmux_version(version: &str) -> Option<(u32, u32)> {
    let digits: String = version
        .trim()
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut parts = digits.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}
fn cursor_from_screen(screen: &vt100::Screen, rows: u16, cols: u16) -> PaneCursor {
    let (y, x) = screen.cursor_position();
    PaneCursor {
        x,
        y,
        visible: !screen.hide_cursor(),
        pane_height: rows,
        // Default; `sample` overrides this with the real scrollback depth.
        history_size: 0,
        pane_width: cols,
        alternate_on: screen.alternate_screen(),
        mouse_tracking: screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None,
        mouse_sgr: screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr,
        mouse_all: screen.mouse_protocol_mode() == vt100::MouseProtocolMode::AnyMotion,
        // Authoritative: the cursor is read straight from the owned grid, not
        // probed against a racing capture, so it is always trustworthy.
        position_reliable: true,
        // The grid is pane 0's alone. `capture_composited_over_grid` sets this
        // when it splices that grid into a composited window.
        composite_pane0: None,
    }
}

/// Append the SGR parameters for one `vt100::Color` (foreground when `bg` is
/// false, background when true) to `params`.
fn push_color_params(params: &mut Vec<String>, color: vt100::Color, bg: bool) {
    match color {
        vt100::Color::Default => {}
        vt100::Color::Idx(n) if n < 8 => {
            params.push((u16::from(n) + if bg { 40 } else { 30 }).to_string());
        }
        vt100::Color::Idx(n) if n < 16 => {
            params.push((u16::from(n - 8) + if bg { 100 } else { 90 }).to_string());
        }
        vt100::Color::Idx(n) => {
            params.push(if bg { "48".into() } else { "38".into() });
            params.push("5".into());
            params.push(n.to_string());
        }
        vt100::Color::Rgb(r, g, b) => {
            params.push(if bg { "48".into() } else { "38".into() });
            params.push("2".into());
            params.push(r.to_string());
            params.push(g.to_string());
            params.push(b.to_string());
        }
    }
}

/// Whether a cell carries any non-default styling (intensity, italic,
/// underline, inverse, or a non-default fg/bg color). A blank-but-styled cell
/// is still visible: a background fill that runs to the edge of a row (a status
/// bar, a selection) has no glyph yet must be drawn.
fn cell_has_style(cell: &vt100::Cell) -> bool {
    cell.bold()
        || cell.dim()
        || cell.italic()
        || cell.underline()
        || cell.inverse()
        || !matches!(cell.fgcolor(), vt100::Color::Default)
        || !matches!(cell.bgcolor(), vt100::Color::Default)
}

/// The SGR escape that reproduces a cell's attributes, or an empty string for a
/// default (unstyled) cell.
fn cell_sgr(cell: &vt100::Cell) -> String {
    if !cell_has_style(cell) {
        return String::new();
    }
    let mut params: Vec<String> = Vec::new();
    if cell.bold() {
        params.push("1".into());
    }
    if cell.dim() {
        params.push("2".into());
    }
    if cell.italic() {
        params.push("3".into());
    }
    if cell.underline() {
        params.push("4".into());
    }
    if cell.inverse() {
        params.push("7".into());
    }
    push_color_params(&mut params, cell.fgcolor(), false);
    push_color_params(&mut params, cell.bgcolor(), true);
    if params.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", params.join(";"))
    }
}

/// Serialize one visible grid row to ANSI by walking its cells directly:
/// explicit SGR plus a literal character (or a space for a blank cell). vt100's
/// own `rows_formatted` encodes runs of blank cells as cursor-movement
/// (`ESC [ n C`) and erase-char (`ESC [ n X`) sequences. `ansi_to_tui`, the
/// downstream consumer that turns this string into a ratatui `Text`, ignores
/// cursor movement, so every gap of padding collapsed and aligned TUIs rendered
/// with their spaces stripped (#2433 regression). Emitting literal spaces keeps
/// the column layout intact while preserving color and intensity.
fn row_to_ansi(grid: &Grid, row: u16, cols: u16) -> String {
    let last = row_last_col(grid.screen(), row, cols);
    row_to_ansi_upto(grid, row, last)
}

/// Columns of `row` that carry content, i.e. the trim point past which only
/// *unstyled* blank cells remain. Mirrors `capture-pane`'s trailing-space trim
/// so a row never carries a full width of padding into ratatui's wrapper. A
/// trailing blank that carries styling (a background fill running to the edge)
/// counts as content: it is drawn as a colored space, exactly as a mid-row
/// styled blank already is.
///
/// The count is in display COLUMNS, not cells, so a trailing wide glyph
/// contributes both of the columns it occupies. Its continuation cell carries no
/// contents and, unstyled, no style either, so advancing by one per occupied
/// cell would under-count by one and leave
/// [`capture_rows_padded`] appending a space to a row that already fills its
/// pane, shifting every pane to its right by a column.
fn row_last_col(screen: &vt100::Screen, row: u16, cols: u16) -> u16 {
    let mut last = 0u16;
    for col in 0..cols {
        if let Some(cell) = screen.cell(row, col) {
            if cell.has_contents() || cell_has_style(cell) {
                let width = if cell.is_wide() { 2 } else { 1 };
                last = col.saturating_add(width).min(cols);
            }
        }
    }
    last
}

/// Serialize columns `0..last` of `row`. Split out of [`row_to_ansi`] so the
/// pane compositor can ask for a row rendered to its pane's full width rather
/// than to the trim point.
fn row_to_ansi_upto(grid: &Grid, row: u16, last: u16) -> String {
    let screen = grid.screen();
    let links = grid.callbacks();
    let mut out = String::new();
    let mut cur_sgr: Option<String> = None;
    let mut cur_link: Option<&str> = None;
    let mut col = 0u16;
    while col < last {
        let Some(cell) = screen.cell(row, col) else {
            set_link(&mut out, &mut cur_link, None);
            out.push(' ');
            col += 1;
            continue;
        };
        // The trailing half of a wide character carries no contents of its own;
        // the lead cell already emitted the glyph that spans both columns.
        if cell.is_wide_continuation() {
            col += 1;
            continue;
        }
        let sgr = cell_sgr(cell);
        if cur_sgr.as_deref() != Some(sgr.as_str()) {
            // Reset first so the previous cell's attributes never bleed.
            out.push_str("\x1b[0m");
            out.push_str(&sgr);
            cur_sgr = Some(sgr);
        }
        let (text, link) = crate::tmux::osc8::split_cell(cell.contents());
        set_link(&mut out, &mut cur_link, link.and_then(|id| links.uri(id)));
        if cell.has_contents() {
            out.push_str(&text);
        } else {
            out.push(' ');
        }
        col += if cell.is_wide() { 2 } else { 1 };
    }
    // Every row closes its own link, so a row stands alone in a patch.
    set_link(&mut out, &mut cur_link, None);
    out
}

/// Emit the OSC 8 transition from `cur` to `next`.
fn set_link<'a>(out: &mut String, cur: &mut Option<&'a str>, next: Option<&'a str>) {
    if *cur == next {
        return;
    }
    out.push_str("\x1b]8;;");
    out.push_str(next.unwrap_or(""));
    out.push_str("\x1b\\");
    *cur = next;
}

/// Render `raw` (one pane's `capture-pane -e -p` output) as exactly `rows`
/// ANSI rows, each padded with spaces to `cols` display columns.
///
/// The compositor splices panes side by side by *concatenating* their rows, so
/// unlike the single-pane preview path every row must occupy its pane's full
/// width: a trimmed row would let the next pane's first column slide left into
/// the gap. Going through a `vt100::Parser` rather than splitting the bytes on
/// newlines is what makes that safe, because a row's escape sequences are
/// resolved into cells before they are re-serialized, so no SGR state can leak
/// across a pane boundary into its neighbour.
pub(crate) fn capture_rows_padded(raw: &[u8], cols: u16, rows: u16) -> Vec<String> {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let mut parser = new_parser(rows.max(2), cols, 0);
    // `capture-pane` joins rows with a bare LF, which staircases each row off
    // the previous one's end column unless it is promoted to CRLF first (the
    // same seeding fix the live channel applies).
    feed_whole(&mut parser, &lf_to_crlf(strip_trailing_row_terminator(raw)));

    (0..rows)
        .map(|row| {
            let last = row_last_col(parser.screen(), row, cols);
            let mut out = row_to_ansi_upto(&parser, row, last);
            if last < cols {
                // Reset before padding so a styled final cell (a background
                // fill) does not bleed its color across the gap.
                out.push_str("\x1b[0m");
                out.extend(std::iter::repeat_n(' ', (cols - last) as usize));
            }
            out
        })
        .collect()
}

/// One serialized window of the grid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GridWindow {
    content: String,
    /// Full scrollback depth.
    history: usize,
    /// Window rows whose line continues on the next row (vt100's
    /// `row_wrapped`), ascending.
    wrapped: Vec<u32>,
}

/// Assemble the last `max_lines` rows of (scrollback + visible screen) as
/// per-row ANSI. vt100 only formats the *visible* window, so we read it at
/// successive scrollback offsets (steps of one screen height) and stitch by
/// absolute row index, then restore the live-edge offset. Mirrors
/// `capture-pane -S -<lines>`: history lines first, the live screen as the
/// last `rows` lines.
fn grid_content(parser: &mut Grid, max_lines: usize, cols: u16, rows: u16) -> GridWindow {
    let h = (rows as usize).max(1);
    let saved = parser.screen().scrollback();
    // Clamp to the maximum to discover how much scrollback actually exists.
    parser.screen_mut().set_scrollback(usize::MAX >> 4);
    let total_sb = parser.screen().scrollback();
    let total = total_sb + h;
    let want = max_lines.clamp(h.min(total), total);
    let target_low = total - want;

    // Absolute row index (0 = oldest scrollback, total-1 = bottom of screen).
    let mut buf: Vec<Option<(String, bool)>> = vec![None; total];
    let mut offset = 0usize;
    loop {
        let real = offset.min(total_sb);
        parser.screen_mut().set_scrollback(real);
        let base = total_sb - real; // absolute index of this window's top row
        for r in 0..h {
            let g = base + r;
            if g < total {
                let row = r as u16;
                let wrapped = parser.screen().row_wrapped(row);
                buf[g] = Some((row_to_ansi(parser, row, cols), wrapped));
            }
        }
        if real >= total_sb || base <= target_low {
            break;
        }
        offset += h;
    }
    parser.screen_mut().set_scrollback(saved);

    let mut out = GridWindow {
        history: total_sb,
        ..GridWindow::default()
    };
    for (i, line) in buf[target_low..total].iter().enumerate() {
        if let Some((line, wrapped)) = line {
            out.content.push_str(line);
            // The window's last row has no next row to continue on.
            if *wrapped && i + 1 < want {
                out.wrapped.push(i as u32);
            }
        }
        // Reset between rows so no SGR state bleeds across the newline.
        out.content.push_str("\x1b[0m\n");
    }
    out
}

/// Shared state the reader thread owns for a channel's lifetime. A named
/// struct (rather than closure captures) so the reader loop is a plain
/// function tests can drive against a raw socket without arming a real
/// `pipe-pane`.
struct ReaderCtx {
    #[cfg(test)]
    snapshot_contended: Option<std::sync::mpsc::Sender<()>>,
    parser: Arc<Mutex<Grid>>,
    stop: Arc<AtomicBool>,
    seeded: Arc<AtomicBool>,
    snapshot: Arc<Mutex<()>>,
    stream: Arc<Mutex<Option<UnixStream>>>,
    app_cursor: Arc<AtomicBool>,
    lifecycle: Arc<AtomicU8>,
    wakeup: Arc<Mutex<Option<ChangeWakeup>>>,
    /// Latest decoded OSC 52 clipboard write from the pane, awaiting a
    /// consumer (see [`VtChannel::take_clipboard`]). Single-slot: a newer
    /// copy overwrites an unconsumed older one, matching clipboard
    /// semantics (only the last copy matters).
    clipboard: Arc<Mutex<Option<String>>>,
    /// Chunk-arrival bookkeeping for the sample debounce (see the fields of the
    /// same name on `VtChannel`): a chunk counter, the last chunk's arrival
    /// (millis since `CHUNK_CLOCK`), and the gap between the two most recent
    /// chunks.
    chunk_seq: Arc<AtomicU64>,
    /// Read sequences no longer waiting to mutate the parser. A seed may
    /// commit only when this equals its arrival baseline.
    settled_chunk_seq: Arc<AtomicU64>,
    last_chunk_ms: Arc<AtomicU64>,
    prev_gap_ms: Arc<AtomicU64>,
    /// Grid generation, bumped after every parsed chunk so `sample`'s
    /// assembly cache invalidates the moment the grid could differ. Distinct
    /// from `chunk_seq`: initial seeds bump this too, and the debounce's
    /// first-chunk special case must not see seed bumps.
    grid_gen: Arc<AtomicU64>,
    signals: Arc<ViewerSignals>,
}

fn run_drain_listener(
    listener: UnixListener,
    stop: Arc<AtomicBool>,
    control: Arc<Mutex<DrainControl>>,
) {
    let Ok((conn, _)) = listener.accept() else {
        return;
    };
    if !stop.load(Ordering::Relaxed) {
        control.lock().unwrap().stream = Some(conn);
    }
}

impl ReaderCtx {
    fn lock_snapshot(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, ()>> {
        #[cfg(test)]
        if let Some(contended) = &self.snapshot_contended {
            return crate::session::test_support::lock_reporting_contention(&self.snapshot, || {
                let _ = contended.send(());
            });
        }
        self.snapshot.lock()
    }

    /// Give the grid a link mark held for a read that has not come.
    fn flush_idle(&self) {
        let Ok(_snapshot) = self.lock_snapshot() else {
            return;
        };
        let Ok(mut p) = self.parser.lock() else {
            return;
        };
        if flush(&mut p) {
            self.grid_gen.fetch_add(1, Ordering::Relaxed);
            drop(p);
            self.notify_viewers();
        }
    }

    /// Wake the in-process poller and every watch subscriber.
    fn notify_viewers(&self) {
        notify_change_wakeup(&self.wakeup);
        self.signals.bump_changed();
    }
}

fn stop_and_wake_reader(stop: &AtomicBool, sock_path: &std::path::Path) {
    stop.store(true, Ordering::Relaxed);
    let _ = UnixStream::connect(sock_path);
}

/// The channel's reader loop: accept the forwarder's connection, publish the
/// writable half for input dispatch, then pump pane output into the vt100
/// grid, waking viewers on every change. Runs on its own thread; exits on
/// pipe EOF, socket error, or `stop`.
fn run_reader(listener: UnixListener, ctx: ReaderCtx, clock: impl Fn() -> u64) {
    run_reader_with_wait(listener, ctx, clock, |fd| unsafe { libc::poll(fd, 1, 200) });
}

fn run_reader_with_wait(
    listener: UnixListener,
    ctx: ReaderCtx,
    clock: impl Fn() -> u64,
    mut wait: impl FnMut(&mut libc::pollfd) -> i32,
) {
    let Ok((conn, _)) = listener.accept() else {
        VtLifecycle::fail(&ctx.lifecycle);
        return;
    };
    // Publish the writable half so input dispatch can reach the pane.
    if let Ok(w) = conn.try_clone() {
        *ctx.stream.lock().unwrap() = Some(w);
    }
    // Now the live single-writer; `acquire` waits for this.
    VtLifecycle::Live.store(&ctx.lifecycle);
    let mut buf = [0u8; 8192];
    let mut osc52 = Osc52Scanner::new();
    let mut sync = SyncOutputScanner::new();
    let mut sync_events: Vec<bool> = Vec::new();
    while !ctx.stop.load(Ordering::Relaxed) {
        let mut fd = libc::pollfd {
            fd: conn.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = wait(&mut fd);
        if ready == -1 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            ctx.flush_idle();
            continue;
        }
        if fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        // The snapshot fence: seeds hold it from drain through parser replacement.
        let Ok(_snapshot) = ctx.lock_snapshot() else {
            break;
        };
        let received = unsafe {
            libc::recv(
                conn.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        match received {
            0 => break,
            n if n > 0 => {
                let n = n as usize;
                // Track 2026 brackets before anything can publish this chunk.
                sync_events.clear();
                sync.feed(&buf[..n], &mut sync_events);
                let sync_plan = SyncHoldPlan::from_events(&sync_events);
                sync_plan.begin(&ctx.signals, &clock);
                // vt100 drops OSC 52 and live-send has no attached client, so this tap is the
                // only route to the host clipboard; it runs even on pre-seed chunks.
                let copied = osc52.feed(&buf[..n]);
                if let Some(text) = copied.as_ref() {
                    if let Ok(mut guard) = ctx.clipboard.lock() {
                        *guard = Some(text.clone());
                    }
                    ctx.signals.publish_clipboard(text);
                }
                // Claim the read before waiting on the parser so a seed that captured it
                // returns Busy instead of applying it twice.
                let seq = ctx.chunk_seq.fetch_add(1, Ordering::AcqRel);
                // Pre-seed chunks are already in the later snapshot.
                if !ctx.seeded.load(Ordering::Acquire) {
                    // Release a closing bracket here, or the discarded repaint's timestamp leaks.
                    sync_plan.end(&ctx.signals);
                    ctx.settled_chunk_seq.store(seq + 1, Ordering::Release);
                    // OSC 52 remains independent of grid publication.
                    if copied.is_some() {
                        ctx.notify_viewers();
                    }
                    continue;
                }
                if let Ok(mut p) = ctx.parser.lock() {
                    feed(&mut p, &buf[..n]);
                    ctx.app_cursor
                        .store(p.screen().application_cursor(), Ordering::Relaxed);
                    // Bump under the parser lock so guarded swaps see it.
                    ctx.grid_gen.fetch_add(1, Ordering::Relaxed);
                    // Stamp this chunk's arrival so the capture worker can tell a
                    // lone chunk from a back-to-back stream and wait for settling.
                    let now = clock();
                    let prev = ctx.last_chunk_ms.swap(now, Ordering::Relaxed);
                    ctx.prev_gap_ms.store(
                        if seq == 0 {
                            u64::MAX
                        } else {
                            now.saturating_sub(prev)
                        },
                        Ordering::Relaxed,
                    );
                    // The finished frame is in the grid now, so the bracket can
                    // release; a sampler waiting on this lock sees a whole frame.
                    sync_plan.end(&ctx.signals);
                    // Publish settlement after parser, cursor, generation, and
                    // timing updates. Acquire readers use this completion fence.
                    ctx.settled_chunk_seq.store(seq + 1, Ordering::Release);
                    // Mid-bracket frames are half drawn; viewers wake on close.
                    if sync_plan.close || !ctx.signals.hold_active_at(clock()) {
                        ctx.notify_viewers();
                    }
                }
            }
            _ => match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {}
                _ => break,
            },
        }
    }
    // No longer the live single-writer: input and capture fall back.
    VtLifecycle::fail(&ctx.lifecycle);
    // Wake parked viewers so they observe the death promptly
    // instead of waiting out their heartbeat sleep.
    ctx.signals.end_hold();
    ctx.notify_viewers();
}

/// One shared pane channel: a vt100 grid fed by a `pipe-pane` byte stream,
/// plus the writable half of the same socket for keystroke injection. Methods
/// take `&self` (interior mutability) so many viewers share one `Arc`.
pub(crate) struct VtChannel {
    /// tmux session name; the registry key.
    name: String,
    /// Armed `-IO` (keystrokes ride the socket) rather than `-O` only (input
    /// stays on `send-keys`); see `tmux_supports_pipe_pane_input`.
    input: bool,
    /// Fencing token for this exact pipe generation.
    owner_id: String,
    /// Server-unique pane ID, fixed for this channel generation.
    target: String,
    server_pid: String,
    physical: Option<crate::session::LegacyToolObservation>,
    parser: Arc<Mutex<Grid>>,
    /// Writable half of the socket, `Some` once the forwarder connects. Shared
    /// with the reader thread, which fills it after `accept`.
    stream: Arc<Mutex<Option<UnixStream>>>,
    /// DECCKM snapshot, refreshed by the reader thread on each grid change.
    app_cursor: Arc<AtomicBool>,
    /// Shared reader lifecycle: `Live` once `accept` publishes the writable
    /// half, `Failed` when the reader exits (pipe EOF / socket error).
    /// `acquire` only hands out a `Live` channel, so once it clears, input and
    /// capture both fall back to the legacy tmux path instead of black-holing.
    lifecycle: Arc<AtomicU8>,
    /// Slot for one in-process poller's wakeup (the TUI capture worker).
    /// The reader thread pokes it on each grid change and on death; last
    /// registration wins (one capture worker per process, so a slot rather
    /// than a list).
    wakeup: Arc<Mutex<Option<ChangeWakeup>>>,
    /// Latest decoded OSC 52 clipboard write from the pane, filled by the
    /// reader thread, drained by [`Self::take_clipboard`].
    clipboard: Arc<Mutex<Option<String>>>,
    /// Number of chunks the reader has parsed. `0` means none yet, so
    /// `chunk_timing` reports `None` and the caller leaves pacing untouched.
    chunk_seq: Arc<AtomicU64>,
    /// Read sequences the reader has finished applying, plus the mutex and
    /// forwarder control channel that fence a snapshot against them. Held for
    /// the channel's life, not just across arming, because a reseed installs
    /// through the same fence the arm-time seed uses.
    settled_chunk_seq: Arc<AtomicU64>,
    snapshot: Arc<Mutex<()>>,
    drain: Arc<Mutex<DrainControl>>,
    /// Arrival of the most recent chunk (millis since `CHUNK_CLOCK`), stamped
    /// by the reader thread on every chunk.
    last_chunk_ms: Arc<AtomicU64>,
    /// Interval between the two most recent chunks (millis). Large when the
    /// latest chunk followed a quiet gap (a lone keystroke echo); small during
    /// a back-to-back stream (a multi-chunk repaint). The sample debounce keys
    /// off this to tell the two apart.
    prev_gap_ms: Arc<AtomicU64>,
    /// Grid generation (see the `ReaderCtx` field of the same name): the
    /// cache key half of `sample_cache`.
    grid_gen: Arc<AtomicU64>,
    /// The last assembled sample, keyed by (generation, window, size). Every
    /// viewer samples on a cadence, but an idle pane's grid doesn't change
    /// between chunks, so re-walking (scrollback + screen) into ANSI each
    /// cycle is pure waste; the deeper the user has scrolled, the bigger the
    /// waste. A hit clones the cached string instead.
    ///
    /// One entry, so viewers watching this pane at different window sizes (a
    /// TUI preview beside a web viewer, or one client reading scrollback)
    /// evict each other and each miss. That costs an assembly, and it also
    /// means the mid-bracket path below cannot always answer from a complete
    /// frame; the web loop's own pre-publish check is what guarantees a torn
    /// frame is never sent. Keyed per window rather than per viewer because
    /// the common case is one viewer, and a map would outlive the connections
    /// that populated it.
    sample_cache: Mutex<Option<SampleCache>>,
    /// Shared with the reader thread; see [`ViewerSignals`].
    signals: Arc<ViewerSignals>,
    /// When this channel armed; a fresh seed may have caught a repaint
    /// mid-flight, which viewers use to hold their opening frame briefly.
    armed_at: Instant,
    /// Owner-only (0700) directory holding `sock_path`; removed on drop.
    sock_dir: PathBuf,
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
    cols: AtomicU16,
    rows: AtomicU16,
    last_size_check: Mutex<Instant>,
    /// Grid generation a cursor drift was first seen at, or `None` when the
    /// grid last agreed with the pane. `reconcile_grid` only reseeds when the
    /// same drift survives a pass with this generation unchanged, so a probe
    /// that merely raced the byte stream costs nothing (see `reconcile_step`).
    pending_drift: Mutex<Option<u64>>,
    /// When this process last refreshed the cross-process VT-owner heartbeat,
    /// so `sample` refreshes at a fraction of `VT_OWNER_TTL` instead of
    /// forking `set-option` every call.
    last_owner_hb: Mutex<Instant>,
    /// The pane's resize bookkeeping; see [`ResizeState`].
    resize: Mutex<ResizeState>,
}

/// What the parser still owes the pane after a resize, plus enough about the
/// resizes themselves to say who owes it and whether anyone is still working.
///
/// One lock over the three concerns #3817 named, because every viewer of the
/// channel shares this gate and any of them may declare a resize: split across
/// atomics, a declaration's identity, the resizes still running, and the
/// retirement of an expectation can be read apart, and one viewer then retires
/// another's outstanding work.
#[derive(Default)]
struct ResizeState {
    /// Geometry the parser has to be rebuilt at, packed by [`pack_size`]; 0
    /// when its grid describes the pane. tmux reflows on resize while
    /// `pipe-pane` carries no reflow redraw, so between the pane changing size
    /// and the reseed landing the grid renders a layout the pane no longer
    /// has. A reseed that comes back `Busy` or `Failed` leaves it that way.
    /// Not `target`, which on [`VtChannel`] is the tmux pane this all describes.
    owed: u64,
    /// Which declaration installed `owed`. Monotonic and never reused, so a
    /// withdrawal names its own declaration: two viewers resizing to the same
    /// geometry are two declarations, and the geometry cannot tell them apart.
    token: u64,
    /// Resizes still running. A count, not a parity: two overlapping
    /// declarations must not read as none in flight.
    in_flight: usize,
    /// Bumped by every declaration and every resize that finishes, so a probe
    /// can tell whether any of it moved while the probe was in flight.
    epoch: u64,
}

impl ResizeState {
    /// Owe `geometry` under a fresh identity, and return that identity.
    fn declare(&mut self, geometry: u64) -> u64 {
        self.epoch += 1;
        self.token += 1;
        self.owed = geometry;
        self.token
    }

    /// Declare `geometry` and open a resize window over it, which stays open
    /// until the matching [`Self::finish`].
    fn begin(&mut self, geometry: u64) -> u64 {
        self.in_flight += 1;
        self.declare(geometry)
    }

    /// Close a resize's window, and withdraw the declaration it opened when
    /// `withdrawn` names it: one caller's resize never ran, so its expectation
    /// goes with it.
    ///
    /// Only the last resize standing may withdraw. Naming the declaration is
    /// enough to protect a NEWER one, which has replaced this token, but not an
    /// older one still running behind it: two viewers declare before either
    /// learns who owns the pane size, so the one that declared second can be
    /// the one that turns out not to own it. Leaving the expectation up is the
    /// safe direction either way, and a probe retires it a pass later if
    /// nothing owed it after all.
    fn finish(&mut self, withdrawn: Option<u64>) {
        if withdrawn == Some(self.token) && self.in_flight == 1 {
            self.owed = 0;
        }
        self.epoch += 1;
        self.in_flight -= 1;
    }

    /// Whether nothing about the resize state moved since `probe` and nothing
    /// is moving now, i.e. whatever that probe read still describes the pane.
    fn settled_since(&self, probe: ResizeObservation) -> bool {
        self.in_flight == 0 && self.epoch == probe.epoch
    }
}

/// The resize state as it stood before a geometry probe, handed back to
/// [`VtChannel::observe_pane_geometry`] with what the probe read.
#[derive(Clone, Copy)]
struct ResizeObservation {
    epoch: u64,
}

fn pack_size(cols: u16, rows: u16) -> u64 {
    ((cols as u64) << 16) | rows as u64
}

/// Cached [`VtChannel::sample_with_deadline`] output, keyed by grid generation,
/// requested window, and grid size.
struct SampleCache {
    grid_gen: u64,
    max_lines: usize,
    cols: u16,
    rows: u16,
    window: GridWindow,
    cursor: PaneCursor,
}

/// [`VtChannel::sample_with_deadline`] output and its publishability.
pub(crate) struct VtSample {
    pub(crate) content: String,
    pub(crate) cursor: Option<PaneCursor>,
    /// Rows of `content` that soft-wrap onto the next row, ascending.
    pub(crate) wrapped: Vec<u32>,
    /// True when `content` was serialized from a grid inside an unclosed
    /// synchronized-output bracket, i.e. a half-drawn frame. Decided under the
    /// same parser lock that assembled `content`, so a caller's publish
    /// decision describes the state the payload came from; a later
    /// [`VtChannel::sync_hold_active`] call can see an expired hold or an
    /// entirely different bracket.
    pub(crate) incomplete: bool,
}

impl VtSample {
    fn whole(window: GridWindow, cursor: Option<PaneCursor>) -> Self {
        Self {
            content: window.content,
            cursor,
            wrapped: window.wrapped,
            incomplete: false,
        }
    }
}

/// A pane resize in progress. Holding one keeps the channel counting a resize
/// in flight, so a geometry probe overlapping it knows not to retire the
/// expectation the resize declared; dropping it closes the window.
pub(crate) struct ResizeInFlight<'a> {
    channel: &'a VtChannel,
    /// The declaration this resize opened, so a withdrawal names that one and
    /// not whatever has since replaced it.
    token: u64,
    withdrawn: bool,
}

impl ResizeInFlight<'_> {
    /// The resize never ran (this caller turned out not to own the pane size):
    /// withdraw its expectation, unless a newer declaration has replaced it or
    /// another resize is still in flight behind it (see [`ResizeState::finish`]
    /// for why both). Marks rather than acts, so closing the window and
    /// withdrawing the declaration are the one locked step below.
    pub(crate) fn abandon(mut self) {
        self.withdrawn = true;
    }
}

impl Drop for ResizeInFlight<'_> {
    fn drop(&mut self) {
        self.channel
            .resize_state()
            .finish(self.withdrawn.then_some(self.token));
    }
}

/// One [`VtChannel::sample_rows_padded_with_deadline`] result: the visible grid
/// as display rows, plus the same publishability [`VtSample`] carries.
pub(crate) struct VtRowsSample {
    pub(crate) rows: Vec<String>,
    pub(crate) cursor: PaneCursor,
    pub(crate) incomplete: bool,
}

impl VtChannel {
    pub(crate) fn pane_id(&self) -> &str {
        &self.target
    }

    /// The shared channel for `session`, arming one if none is live. `Err` when
    /// tmux is too old, another process owns the pipe, or any step fails; callers
    /// then use capture/send-keys.
    #[cfg(test)]
    pub(crate) fn acquire(session: &str) -> Option<Arc<VtChannel>> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        Self::acquire_with_deadline(session, &deadline).ok()
    }

    pub(crate) fn acquire_with_deadline(
        session: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Arc<VtChannel>, VtUnavailable> {
        // A dead entry (the session was recreated) must not be reused.
        if let Some(ch) = lookup(session) {
            if ch.matches_live_pane(deadline) {
                return Ok(ch);
            }
        }
        // Serialize arming per session so the loser adopts the winner's channel.
        let arm_lock = ARM_LOCKS
            .lock()
            .unwrap()
            .entry(session.to_string())
            .or_default()
            .clone();
        let result = {
            let _armed = arm_lock.lock().unwrap();
            if let Some(ch) = lookup(session) {
                if ch.matches_live_pane(deadline) {
                    Ok(ch)
                } else {
                    ch.shutdown_with_deadline(deadline);
                    Self::arm_and_register(session, deadline)
                }
            } else {
                // No `?`: a failure must still prune ARM_LOCKS below.
                Self::arm_and_register(session, deadline)
            }
        };
        // Drop finished arm locks so the map tracks in-flight arms only. Our
        // own entry survives while another acquire holds a clone (count > 1
        // besides the map's).
        drop(arm_lock);
        ARM_LOCKS
            .lock()
            .unwrap()
            .retain(|_, l| Arc::strong_count(l) > 1);
        result
    }

    fn matches_live_pane(&self, deadline: &crate::tmux::TmuxCommandDeadline) -> bool {
        self.lifecycle() == VtLifecycle::Live
            && self.physical.as_ref().is_none_or(|physical| {
                crate::tmux::utils::observe_input_pane(&self.name, &self.target, deadline)
                    .is_ok_and(|observed| &observed == physical)
            })
    }

    fn arm_and_register(
        session: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Arc<VtChannel>, VtUnavailable> {
        let channel = Arc::new(Self::arm(session, deadline)?);
        REGISTRY
            .lock()
            .unwrap()
            .insert(session.to_string(), Arc::downgrade(&channel));
        Ok(channel)
    }

    fn arm(name: &str, deadline: &crate::tmux::TmuxCommandDeadline) -> Result<Self, VtUnavailable> {
        if !tmux_supports_pipe_pane_io(deadline) {
            return Err(VtUnavailable::Other);
        }
        let (physical, _, _) = super::utils::observe_pane(name, deadline)
            .map_err(|_| VtUnavailable::Other)?
            .ok_or(VtUnavailable::Other)?;
        let target = physical.identity.pane_id.clone();
        // Arming only needs the geometry; the cursor rides along because the
        // probe is shared with `reconcile_grid` and costs one fork either way.
        let (cols, rows, _, _) = pane_size_cursor(&target, deadline).ok_or(VtUnavailable::Other)?;
        let server_pid = physical.server.pid.to_string();
        // `pipe-pane` is exclusive per pane, so defer to another live VT owner.
        let session = crate::tmux::Session::from_name(name);
        let owner = new_pipe_owner_id();
        match session.claim_vt_owner_with_deadline(
            &owner,
            crate::tmux::session::VT_OWNER_TTL,
            deadline,
        ) {
            OwnerClaim::Claimed => {}
            OwnerClaim::Held => {
                tracing::info!(
                    %target,
                    pid = std::process::id(),
                    "vt: pipe owned by another process; using capture fallback"
                );
                return Err(VtUnavailable::PipeOwned);
            }
            OwnerClaim::Error => return Err(VtUnavailable::Other),
        }
        let parser = Arc::new(Mutex::new(new_parser(rows, cols, SCROLLBACK_LINES)));
        let stop = Arc::new(AtomicBool::new(false));
        let seeded = Arc::new(AtomicBool::new(false));
        let snapshot = Arc::new(Mutex::new(()));
        let stream: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let drain: Arc<Mutex<DrainControl>> = Arc::new(Mutex::new(DrainControl::default()));
        let app_cursor = Arc::new(AtomicBool::new(false));
        let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
        let clipboard: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // Owner-only directory: other users must not reach the pane socket (on BSDs
        // the socket's own mode is ignored).
        let n = SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let sock_dir = std::env::temp_dir().join(format!("aoe-vt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sock_dir);
        let setup = || -> Option<(PathBuf, UnixListener, PathBuf, UnixListener)> {
            std::fs::create_dir_all(&sock_dir).ok()?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).ok()?;
            }
            let sock_path = sock_dir.join("s.sock");
            let control_path = sock_dir.join("c.sock");
            Some((
                sock_path.clone(),
                UnixListener::bind(sock_path).ok()?,
                control_path.clone(),
                UnixListener::bind(control_path).ok()?,
            ))
        };
        let Some((sock_path, listener, control_path, control_listener)) = setup() else {
            let _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return Err(VtUnavailable::Other);
        };
        let Some(exe) = std::env::current_exe().ok() else {
            let _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return Err(VtUnavailable::Other);
        };
        let wakeup: Arc<Mutex<Option<ChangeWakeup>>> = Arc::new(Mutex::new(None));
        let chunk_seq = Arc::new(AtomicU64::new(0));
        let settled_chunk_seq = Arc::new(AtomicU64::new(0));
        let last_chunk_ms = Arc::new(AtomicU64::new(0));
        let prev_gap_ms = Arc::new(AtomicU64::new(u64::MAX));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let signals = Arc::new(ViewerSignals::new());
        let reader = {
            let ctx = ReaderCtx {
                #[cfg(test)]
                snapshot_contended: None,
                parser: parser.clone(),
                stop: stop.clone(),
                seeded: seeded.clone(),
                snapshot: snapshot.clone(),
                stream: stream.clone(),
                app_cursor: app_cursor.clone(),
                lifecycle: lifecycle.clone(),
                wakeup: wakeup.clone(),
                clipboard: clipboard.clone(),
                chunk_seq: chunk_seq.clone(),
                settled_chunk_seq: settled_chunk_seq.clone(),
                last_chunk_ms: last_chunk_ms.clone(),
                prev_gap_ms: prev_gap_ms.clone(),
                grid_gen: grid_gen.clone(),
                signals: signals.clone(),
            };
            std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms))
        };

        let pipe_cmd = format!(
            "{} __vt-pipe {}",
            sh_quote(&exe.to_string_lossy()),
            sh_quote(&sock_path.to_string_lossy())
        );
        let input = tmux_supports_pipe_pane_input(deadline);
        let flags = if input { "-IO" } else { "-O" };
        // The grid needs the pipe, so it replaces any existing pipe-pane. Release closes
        // it only when the recorded pid matches, so the replaced pipe is not restored.
        // The observer can poll instead, so it refuses to arm over one.
        let armed = session
            .arm_vt_pipe_if_owner_with_deadline(&owner, &target, flags, &pipe_cmd, false, deadline);
        if !armed {
            tracing::warn!(%target, "vt: tmux pipe-pane failed; falling back to capture");
            stop_and_wake_reader(&stop, &sock_path);
            // Free the owner lock we claimed above so another process can arm
            // right away instead of waiting out the TTL on our failed attempt.
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            let _ = reader.join();
            let _ = std::fs::remove_dir_all(&sock_dir);
            return Err(VtUnavailable::Other);
        }
        let control_stop = stop.clone();
        let control_drain = drain.clone();
        std::thread::spawn(move || {
            run_drain_listener(control_listener, control_stop, control_drain)
        });

        // Wait for the forwarder to actually connect before publishing the
        // channel. `input_mode` treats a live channel as the single-writer and
        // sends ALL pane input through the socket; if we returned during this
        // startup gap, early keystrokes would hit a not-yet-connected socket
        // and be dropped instead of falling back to `send-keys`. If the
        // forwarder never connects, tear down and fall back to capture.
        let connect_deadline = (Instant::now() + Duration::from_millis(500)).min(deadline.deadline);
        while VtLifecycle::load(&lifecycle) != VtLifecycle::Live
            || drain.lock().unwrap().stream.is_none()
        {
            if Instant::now() >= connect_deadline {
                tracing::warn!(%target, "vt: forwarder did not connect; falling back to capture");
                stop_and_wake_reader(&stop, &sock_path);
                let _ = UnixStream::connect(&control_path);
                session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
                let _ = reader.join();
                let _ = std::fs::remove_dir_all(&sock_dir);
                return Err(VtUnavailable::Other);
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        // Mark the reader live before capture. Chunks observed before this point
        // are represented by the later snapshot; chunks observed after it are
        // applied to the parser and advance the guard before waiting on its lock.
        // The sequence and socket-queue guards therefore either cover each
        // chunk or return Busy, never dropping the capture-to-install window.
        seeded.store(true, Ordering::Release);
        // A busy pane often races the seed (Busy), so retry; Failed is terminal.
        let mut seed_result = VtRefreshResult::Failed;
        for attempt in 0..SEED_INSTALL_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(SEED_INSTALL_RETRY);
            }
            seed_result = seed_parser(
                &target,
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                false,
                (cols, rows),
                deadline,
                Some((&chunk_seq, &settled_chunk_seq)),
                SeedInstallFence {
                    snapshot: Some(&snapshot),
                    socket: Some(&stream),
                    control: Some(&drain),
                },
            );
            match seed_result {
                VtRefreshResult::Refreshed | VtRefreshResult::Failed => break,
                VtRefreshResult::Busy => {}
            }
        }
        let still_armed = || {
            super::utils::observe_pane(name, deadline).is_ok_and(|observed| {
                observed.is_some_and(|(current, state, _)| {
                    current == physical && state == super::utils::PaneProbe::Alive
                })
            })
        };
        if seed_result != VtRefreshResult::Refreshed || !still_armed() {
            tracing::warn!(
                %target,
                result = ?seed_result,
                "vt: initial seed failed; falling back to capture"
            );
            stop_and_wake_reader(&stop, &sock_path);
            let _ = UnixStream::connect(&control_path);
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            let _ = reader.join();
            let _ = std::fs::remove_dir_all(&sock_dir);
            return Err(VtUnavailable::Other);
        }
        tracing::info!(
            %target,
            cols,
            rows,
            flags,
            pid = std::process::id(),
            "vt channel armed (pipe-pane <-> vt100 grid)"
        );

        Ok(Self {
            name: name.to_string(),
            input,
            owner_id: owner,
            target,
            server_pid,
            physical: Some(physical),
            parser,
            stream,
            app_cursor,
            lifecycle,
            wakeup,
            clipboard,
            chunk_seq,
            last_chunk_ms,
            prev_gap_ms,
            grid_gen,
            sample_cache: Mutex::new(None),
            signals,
            armed_at: Instant::now(),
            sock_dir,
            sock_path,
            settled_chunk_seq: settled_chunk_seq.clone(),
            snapshot: snapshot.clone(),
            drain: drain.clone(),
            stop,
            reader: Mutex::new(Some(reader)),
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            last_size_check: Mutex::new(Instant::now()),
            pending_drift: Mutex::new(None),
            last_owner_hb: Mutex::new(Instant::now()),
            resize: Mutex::new(ResizeState::default()),
        })
    }

    /// Keep the cross-process VT-owner heartbeat fresh while this channel is
    /// held. Every viewer's capture loop samples at least at idle cadence, so
    /// routing the refresh through `sample` keeps the lock alive exactly as
    /// long as someone is actually viewing through the pipe; a crashed
    /// process stops refreshing and the lock goes stale within
    /// `VT_OWNER_TTL`. Rate-limited to a fraction of the TTL (one
    /// `set-option` fork); a lost lock needs no demote here, because the new
    /// owner's arm replaces our pipe and the reader's EOF death path already
    /// flips every consumer to the capture fallback.
    fn refresh_owner_heartbeat(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        let mut guard = self.last_owner_hb.lock().unwrap();
        if guard.elapsed() < Duration::from_millis(1500) {
            return;
        }
        *guard = Instant::now();
        drop(guard);
        let _ = crate::tmux::Session::from_name(&self.name)
            .refresh_vt_owner_with_deadline(&self.owner_id, deadline);
    }

    /// Reconcile the parser with the pane at most once a second (one
    /// `display-message` fork; rate-limited so it adds no periodic hitch).
    ///
    /// Two triggers, both ending in a reseed from `capture-pane` rather than a
    /// bare `set_size`, because tmux reflows on resize while pipe-pane carries
    /// no reflow redraw (see `seed_parser`):
    ///
    /// - **geometry changed**, the original trigger.
    /// - **the cursor drifted** and stayed drifted across a pass with no output
    ///   in between, which means the grid genuinely diverged from tmux:
    ///   `pipe-pane` is an unacknowledged one-way stream, so a missed or doubled
    ///   byte is permanent. `reconcile_step` owns the race-vs-drift call and
    ///   deliberately does not reseed while output is flowing.
    ///   Cursor-clean cell drift is handled by the capture worker's
    ///   authoritative fallback.
    fn reconcile_grid(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        let mut guard = self.last_size_check.lock().unwrap();
        if guard.elapsed() < Duration::from_secs(1) {
            return;
        }
        *guard = Instant::now();
        drop(guard);
        // Before the probe: a resize that starts or finishes while it is in
        // flight makes what it read obsolete.
        let probe = self.resize_observation();
        let Some((c, r, cx, cy)) = pane_size_cursor(&self.target, deadline) else {
            return;
        };
        let (gc, gr) = (
            self.cols.load(Ordering::Relaxed),
            self.rows.load(Ordering::Relaxed),
        );
        // Cursor and generation under one parser lock, so a processed chunk's cursor
        // never pairs with an older generation.
        let Ok(p) = self.parser.lock() else {
            return;
        };
        let (gcy, gcx) = p.screen().cursor_position();
        // Read generation after cursor while holding the same parser lock used
        // by the reader's generation bump. A processed cursor cannot pair with
        // a generation from before that chunk.
        let grid_gen = self.grid_gen.load(Ordering::Relaxed);
        drop(p);
        // tmux has just told us the pane's real size, which is what any
        // outstanding resize expectation was a guess at.
        self.observe_pane_geometry((c, r), probe);
        let pending = self.pending_drift.lock().ok().and_then(|guard| *guard);
        match reconcile_step((c, r, cx, cy), (gc, gr, gcx, gcy), pending, grid_gen) {
            GridReconcile::InSync => self.clear_drift(),
            GridReconcile::ArmDrift => {
                if let Ok(mut guard) = self.pending_drift.lock() {
                    *guard = Some(grid_gen);
                }
            }
            GridReconcile::Resize => {
                if refresh_commits_geometry(self.reseed(c, r, false, deadline)) {
                    self.cols.store(c, Ordering::Relaxed);
                    self.rows.store(r, Ordering::Relaxed);
                }
            }
            GridReconcile::Reseed => {
                tracing::debug!(
                    target: "tmux.vt",
                    pane = %self.target,
                    tmux_cursor = ?(cx, cy),
                    grid_cursor = ?(gcx, gcy),
                    "vt: grid diverged from pane; reseeding",
                );
                self.reseed(c, r, true, deadline);
            }
        }
    }

    /// Forget any armed cursor drift. A poisoned lock leaves the old value in
    /// place, which at worst costs one extra reconcile pass; the alternative is
    /// panicking the render thread over a display-only heuristic.
    fn clear_drift(&self) {
        if let Ok(mut guard) = self.pending_drift.lock() {
            *guard = None;
        }
    }

    /// Rebuild the grid from `capture-pane` and clear any armed drift after a
    /// successful swap.
    ///
    /// `guarded` makes the swap conditional on the generation sampled before
    /// the capture. Healing reseeds are guarded because the current grid owns
    /// any concurrent output; resize reseeds are not, because tmux has reflowed
    /// and made the pre-resize grid stale. Both install through the same fence
    /// as the arm-time seed, so the forwarder's backlog is on the socket and
    /// the reader's queue is drained before the parser is replaced.
    fn reseed(
        &self,
        cols: u16,
        rows: u16,
        guarded: bool,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> VtRefreshResult {
        // Resize reseeds retry Busy: tmux's full repaint is almost always in flight.
        let attempts = if guarded { 1 } else { SEED_INSTALL_ATTEMPTS };
        let mut result = VtRefreshResult::Failed;
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(SEED_INSTALL_RETRY);
            }
            result = seed_parser(
                &self.target,
                SeedSink {
                    parser: &self.parser,
                    app_cursor: &self.app_cursor,
                    grid_gen: &self.grid_gen,
                },
                guarded,
                (cols, rows),
                deadline,
                Some((&self.chunk_seq, &self.settled_chunk_seq)),
                SeedInstallFence {
                    snapshot: Some(&self.snapshot),
                    socket: Some(&self.stream),
                    control: Some(&self.drain),
                },
            );
            if result != VtRefreshResult::Busy {
                break;
            }
        }
        if result == VtRefreshResult::Refreshed {
            self.clear_drift();
        }
        result
    }

    /// Rebuild from an authoritative tmux snapshot even when cursor and
    /// geometry probes agree, healing cell drift those probes cannot see.
    pub(crate) fn refresh_authoritatively(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> VtRefreshResult {
        self.reseed(
            self.cols.load(Ordering::Relaxed),
            self.rows.load(Ordering::Relaxed),
            true,
            deadline,
        )
    }
    /// Serialize up to max_lines of (scrollback + screen) to per-row ANSI,
    /// plus the authoritative cursor (with history_size set to the full
    /// scrollback depth). `max_lines` mirrors the capture path's window: both
    /// the TUI scroll and the web's virtual scroll spacer need real history
    /// here, not just the visible screen.
    #[cfg(test)]
    pub(crate) fn sample(&self, max_lines: usize) -> VtSample {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.sample_with_deadline(max_lines, &deadline)
    }

    pub(crate) fn sample_with_deadline(
        &self,
        max_lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> VtSample {
        self.sample_with_clock(max_lines, deadline, chunk_now_ms)
    }

    fn sample_with_clock(
        &self,
        max_lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
        clock: impl Fn() -> u64,
    ) -> VtSample {
        // Both fork tmux and take the parser lock themselves, so they run
        // before this sampler takes it.
        self.reconcile_grid(deadline);
        self.refresh_owner_heartbeat(deadline);
        let cols = self.cols.load(Ordering::Relaxed);
        let rows = self.rows.load(Ordering::Relaxed);
        let mut p = match self.parser.lock() {
            Ok(p) => p,
            Err(_) => return VtSample::whole(GridWindow::default(), None),
        };
        // Under the parser lock, where the reader applies chunks and releases brackets.
        let grid_gen = self.grid_gen.load(Ordering::Relaxed);
        let incomplete = self.signals.incomplete_within(clock());
        if let Ok(guard) = self.sample_cache.lock() {
            if let Some(c) = guard.as_ref() {
                let same_window = (c.max_lines, c.cols, c.rows) == (max_lines, cols, rows);
                // Mid-bracket: serve the last complete frame.
                if same_window && (c.grid_gen == grid_gen || incomplete) {
                    return VtSample::whole(c.window.clone(), Some(c.cursor));
                }
            }
        }
        let window = grid_content(&mut p, max_lines, cols, rows);
        let mut cursor = cursor_from_screen(p.screen(), rows, cols);
        cursor.history_size = window.history as u32;
        drop(p);
        // Never cache a half-drawn frame.
        if !incomplete {
            if let Ok(mut guard) = self.sample_cache.lock() {
                *guard = Some(SampleCache {
                    grid_gen,
                    max_lines,
                    cols,
                    rows,
                    window: window.clone(),
                    cursor,
                });
            }
        }
        VtSample {
            content: window.content,
            cursor: Some(cursor),
            wrapped: window.wrapped,
            incomplete,
        }
    }

    /// Sample the VISIBLE grid as `want_rows` rows padded to `want_cols`
    /// display columns, for splicing this pane into a composited window.
    ///
    /// Unlike [`sample`](Self::sample) this never reaches into scrollback: a
    /// composite shows the live window only, since panes have independent
    /// histories with no coherent way to stack them.
    ///
    /// `want_cols` / `want_rows` come from tmux's view of the pane, which can
    /// briefly disagree with the grid mid-resize. Padding and truncating to the
    /// requested rectangle keeps that frame merely stale instead of shifting
    /// every pane to its right.
    pub(crate) fn sample_rows_padded_with_deadline(
        &self,
        want_cols: u16,
        want_rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<VtRowsSample> {
        self.sample_rows_padded_with_clock(want_cols, want_rows, deadline, chunk_now_ms)
    }

    fn sample_rows_padded_with_clock(
        &self,
        want_cols: u16,
        want_rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
        clock: impl Fn() -> u64,
    ) -> Option<VtRowsSample> {
        self.reconcile_grid(deadline);
        self.refresh_owner_heartbeat(deadline);
        let cols = self.cols.load(Ordering::Relaxed);
        let rows = self.rows.load(Ordering::Relaxed);
        let want_cols = want_cols.max(1);
        let want_rows = want_rows.max(1);

        let p = self.parser.lock().ok()?;
        // Read under the lock that renders these rows, like the scrollback
        // sampler: a composite spliced from a half-drawn pane 0 tears the same
        // way a whole-window frame does.
        let incomplete = self.signals.incomplete_within(clock());
        let screen = p.screen();
        let readable_cols = cols.min(want_cols);
        let out = (0..want_rows)
            .map(|row| {
                if row >= rows {
                    // Grid shorter than tmux says the pane is: blank filler
                    // rather than a row borrowed from somewhere else.
                    return " ".repeat(want_cols as usize);
                }
                let last = row_last_col(screen, row, readable_cols);
                let mut line = row_to_ansi_upto(&p, row, last);
                if last < want_cols {
                    line.push_str("\x1b[0m");
                    line.extend(std::iter::repeat_n(' ', (want_cols - last) as usize));
                }
                line
            })
            .collect();
        let cursor = cursor_from_screen(screen, rows, cols);
        drop(p);
        Some(VtRowsSample {
            rows: out,
            cursor,
            incomplete,
        })
    }

    /// A receiver that fires on every publishable grid change, OSC 52 write, and
    /// on channel death. Each viewer holds its own so all of them wake;
    /// `changed()` also resolves at once when a bump landed since the last wait.
    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.signals.changed_tx.subscribe()
    }

    /// Start a clipboard consumer at the current sequence, skipping writes
    /// that predate it (a newly opened viewer must not replay an old copy).
    pub(crate) fn clipboard_sequence(&self) -> u64 {
        self.signals.clipboard_seq.load(Ordering::Acquire)
    }

    /// The latest OSC 52 write after `seen`, advancing only this consumer's
    /// cursor. Non-consuming, unlike [`Self::take_clipboard`], so every viewer
    /// observes the event.
    pub(crate) fn clipboard_after(&self, seen: &mut u64) -> Option<String> {
        osc52_clipboard_after(
            &self.signals.clipboard_latest,
            &self.signals.clipboard_seq,
            seen,
        )
    }

    /// Re-sync the grid to a new pane size right after the size owner ran
    /// `resize-window`, instead of waiting for the periodic reconcile. Reseeds
    /// from `capture-pane` because tmux reflows on resize while `pipe-pane`
    /// carries no reflow redraw (see `seed_parser`).
    pub(crate) fn set_grid_size_with_deadline(
        &self,
        cols: u16,
        rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> VtRefreshResult {
        if cols == 0 || rows == 0 {
            return VtRefreshResult::Failed;
        }
        if (cols, rows)
            == (
                self.cols.load(Ordering::Relaxed),
                self.rows.load(Ordering::Relaxed),
            )
        {
            return VtRefreshResult::Refreshed;
        }
        self.expect_grid_size(cols, rows);
        let result = self.reseed(cols, rows, false, deadline);
        if refresh_commits_geometry(result) {
            self.cols.store(cols, Ordering::Relaxed);
            self.rows.store(rows, Ordering::Relaxed);
            self.signals.bump_changed();
        }
        result
    }

    /// The channel's resize bookkeeping. Recovers a poisoned lock rather than
    /// propagating the panic: every field is a counter this module maintains,
    /// and the gate it drives is display-only.
    fn resize_state(&self) -> std::sync::MutexGuard<'_, ResizeState> {
        self.resize.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Declare the geometry the pane is being resized to, before the resize
    /// runs. [`Self::grid_resync_pending`] holds every viewer off the grid from
    /// this moment until the parser is rebuilt at it, so no one can publish a
    /// frame laid out for the size the pane just left.
    fn expect_grid_size(&self, cols: u16, rows: u16) {
        self.resize_state().declare(pack_size(cols, rows));
    }

    /// Open the window in which the pane's size is changing: declare the
    /// geometry it is moving to and mark a resize in flight until the returned
    /// guard drops. Callers that resize the pane must go through this, so a
    /// concurrent geometry probe can tell that what it read may already be
    /// obsolete.
    pub(crate) fn begin_resize(&self, cols: u16, rows: u16) -> ResizeInFlight<'_> {
        let token = self.resize_state().begin(pack_size(cols, rows));
        ResizeInFlight {
            channel: self,
            token,
            withdrawn: false,
        }
    }

    /// The resize state, for a caller that is about to read the pane's geometry
    /// and will hand the value back to [`Self::observe_pane_geometry`].
    fn resize_observation(&self) -> ResizeObservation {
        ResizeObservation {
            epoch: self.resize_state().epoch,
        }
    }

    /// Resolve any outstanding expectation against the geometry tmux just
    /// reported for the pane, which is the only authority on whether the grid
    /// is actually behind.
    ///
    /// A pane that already matches the grid owes nothing: the resize the
    /// expectation described never took effect (tmux can refuse or clamp one),
    /// and holding viewers off a grid that does describe the pane would strand
    /// them on `capture-pane` over a request that is never coming. A real
    /// divergence re-aims the expectation at tmux's own geometry instead, so it
    /// stays gated for as long as it takes a reseed to land rather than for a
    /// fixed window that a slow one could outlive.
    ///
    /// This only ever resolves an expectation a resize declared; it never opens
    /// one. Ordinary geometry drift is what the reseed below this call is for,
    /// and gating the grid on it would put the channel into a retry loop over
    /// something the same reconcile pass is already fixing.
    ///
    /// `probe` is [`Self::resize_observation`] read BEFORE the probe. Matching
    /// dimensions only retire an expectation when nothing about the resize
    /// state moved across it: one viewer's probe can read the pane before
    /// another viewer's resize lands and come back to a grid that still agrees
    /// with it, which says nothing about the resize now in flight. Re-aiming is
    /// left unguarded because it keeps the gate up, which is the safe direction
    /// for a stale read.
    fn observe_pane_geometry(&self, pane: (u16, u16), probe: ResizeObservation) {
        let mut state = self.resize_state();
        if state.owed == 0 {
            return;
        }
        if pane
            != (
                self.cols.load(Ordering::Relaxed),
                self.rows.load(Ordering::Relaxed),
            )
        {
            state.declare(pack_size(pane.0, pane.1));
            return;
        }
        if state.settled_since(probe) {
            state.owed = 0;
        }
    }

    /// True while the parser has not been rebuilt at the geometry the pane was
    /// last resized to. Its grid still describes the old layout, so viewers
    /// render from `capture-pane` (which reads the resized pane) until a reseed
    /// lands, rather than publishing cells for a pane that is gone.
    pub(crate) fn grid_resync_pending(&self) -> bool {
        self.pending_resync_target().is_some()
    }

    /// The geometry still owed, for a caller that wants to drive the reseed
    /// rather than wait for the periodic reconcile.
    pub(crate) fn pending_resync_target(&self) -> Option<(u16, u16)> {
        let mut state = self.resize_state();
        if state.owed == 0 {
            return None;
        }
        if state.owed
            == pack_size(
                self.cols.load(Ordering::Relaxed),
                self.rows.load(Ordering::Relaxed),
            )
        {
            // Read and cleared under one lock so a newer declaration is not retired.
            state.owed = 0;
            return None;
        }
        Some(((state.owed >> 16) as u16, state.owed as u16))
    }

    /// Re-read the pane and reconcile the grid with it from a caller that is
    /// not sampling. The snapshot fallback a pending resize expectation forces
    /// bypasses [`Self::sample_with_deadline`], so without this nothing would
    /// re-read the pane while the grid is out of service and the expectation
    /// could never resolve. Rate-limited inside, like every other caller.
    pub(crate) fn reconcile_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        self.reconcile_grid(deadline);
    }

    /// Time since this channel armed (and seeded from `capture-pane`).
    pub(crate) fn seed_age(&self) -> Duration {
        self.armed_at.elapsed()
    }

    /// Whether the pane is inside a synchronized-output bracket, i.e. the grid
    /// currently holds a frame the app has not finished drawing.
    pub(crate) fn sync_hold_active(&self) -> bool {
        self.signals.hold_active()
    }

    /// Whether the forwarder is connected and the reader loop is running. A
    /// channel that never connected, or whose pipe has since closed, reports
    /// `false` so input and capture fall back to the legacy tmux path instead
    /// of writing into a dead socket or sampling a frozen grid.
    pub(crate) fn is_alive(&self) -> bool {
        self.lifecycle() == VtLifecycle::Live
    }

    pub(crate) fn lifecycle(&self) -> VtLifecycle {
        VtLifecycle::load(&self.lifecycle)
    }
    #[cfg(feature = "e2e-tests")]
    pub(crate) fn e2e_arm_result(&self) -> (bool, &str) {
        (self.input, &self.owner_id)
    }

    /// Take the newest OSC 52 clipboard write the pane has emitted since the
    /// last call, if any. Consuming and single-slot (a newer copy overwrites
    /// an unconsumed older one), so exactly one consumer should drain it: the
    /// TUI capture worker, which forwards it to the host clipboard. Queries
    /// and empty writes are filtered out at the scanner, so a taken value is
    /// always non-empty text.
    pub(crate) fn take_clipboard(&self) -> Option<String> {
        self.clipboard
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Register the in-process poller wakeup this channel pokes on each grid
    /// change (and on death). The TUI capture worker hands over the same
    /// condvar pair its retarget/cadence nudges use, so pane output wakes it
    /// into an immediate sample instead of letting the echo sit out the
    /// remainder of a poll interval.
    pub(crate) fn set_change_wakeup(&self, wakeup: ChangeWakeup) {
        if let Ok(mut guard) = self.wakeup.lock() {
            *guard = Some(wakeup);
        }
    }

    /// Chunk-arrival timing for the capture worker's repaint-quiescence
    /// debounce: `(since_last_chunk_ms, prev_gap_ms)`. The first is how long ago
    /// the most recent chunk landed; the second is the interval between the two
    /// most recent chunks, large when the latest chunk followed a quiet gap (a
    /// lone keystroke echo) and small during a back-to-back stream (a
    /// multi-chunk repaint). `None` until the first chunk arrives, so the caller
    /// leaves frame pacing untouched.
    pub(crate) fn chunk_timing(&self) -> Option<(u64, u64)> {
        if self.chunk_seq.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let since_last = chunk_now_ms().saturating_sub(self.last_chunk_ms.load(Ordering::Relaxed));
        Some((since_last, self.prev_gap_ms.load(Ordering::Relaxed)))
    }

    pub(crate) fn matches_input_pane(
        &self,
        physical: &crate::session::LegacyToolObservation,
    ) -> bool {
        self.physical.as_ref() == Some(physical)
    }

    pub(crate) fn input_cursor_mode(&self) -> bool {
        self.app_cursor.load(Ordering::Relaxed)
    }

    pub(crate) fn is_current_input_writer(self: &Arc<Self>) -> bool {
        live_input_writer(&self.name).is_some_and(|current| Arc::ptr_eq(&current, self))
    }

    pub(crate) fn paste_input(&self, text: &str) -> bool {
        let bracketed = self
            .parser
            .lock()
            .is_ok_and(|p| p.screen().bracketed_paste());
        self.write_input(&paste_bytes(text, bracketed))
    }

    pub(crate) fn write_input(&self, bytes: &[u8]) -> bool {
        use std::io::Write;
        if !self.input {
            return false;
        }
        let mut guard = self.stream.lock().unwrap();
        match guard.as_mut() {
            Some(stream) => stream.write_all(bytes).is_ok(),
            None => false,
        }
    }
    pub(crate) fn shutdown_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        crate::tmux::Session::from_name(&self.name).release_vt_pipe_owner_with_deadline(
            &self.owner_id,
            &self.target,
            deadline,
        );
        let _ = UnixStream::connect(&self.sock_path);
        let _ = UnixStream::connect(self.sock_dir.join("c.sock"));
        if let Some(reader) = self.reader.lock().unwrap().take() {
            let _ = reader.join();
        }
        // The reader's end is closed; drop ours so the forwarder sees EOF.
        *self.stream.lock().unwrap() = None;
        self.drain.lock().unwrap().stream = None;
        let _ = std::fs::remove_dir_all(&self.sock_dir);
    }
}
impl Drop for VtChannel {
    fn drop(&mut self) {
        {
            let mut registry = REGISTRY.lock().unwrap();
            if registry
                .get(&self.name)
                .is_some_and(|channel| channel.upgrade().is_none())
            {
                registry.remove(&self.name);
            }
        }
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.shutdown_with_deadline(&deadline);
    }
}

/// A raw `pipe-pane` reader used when a shell preview renders through
/// `capture-pane`. It observes OSC 52 writes without constructing a terminal
/// grid, so prompt redraws cannot affect the displayed frame. It is also the
/// output-wake source for snapshot surfaces: [`Self::subscribe_output`] fires
/// when the pane writes and once more when the observer dies.
pub(crate) struct Osc52Channel {
    name: String,
    /// Fencing token for this exact pipe generation.
    owner_id: String,
    target: String,
    clipboard: Arc<Mutex<Option<String>>>,
    /// Monotonically bumps after publishing a clipboard value. Consumers keep
    /// their own cursor so one dashboard viewer cannot consume an event for
    /// another, and a newly promoted size owner cannot replay an old copy.
    clipboard_seq: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    /// Generation bumped per pane write and when the reader exits.
    output: Arc<tokio::sync::watch::Sender<u64>>,
    stop: Arc<AtomicBool>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
    sock_dir: PathBuf,
    sock_path: PathBuf,
    last_owner_hb: Mutex<Instant>,
}

impl Osc52Channel {
    /// Arm a read-only observer. `pipe-pane` is exclusive, so this uses the
    /// same cross-process owner lease as a VT grid and only runs when the grid
    /// transport is disabled for the displayed terminal pane.
    pub(crate) fn acquire(name: &str) -> Option<Arc<Self>> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        Self::acquire_with_deadline(name, &deadline)
    }

    pub(crate) fn acquire_with_deadline(
        name: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<Arc<Self>> {
        if let Some(channel) = lookup_osc52(name).filter(|channel| channel.is_alive()) {
            return Some(channel);
        }
        let arm_lock = OSC52_ARM_LOCKS
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default()
            .clone();
        let result = {
            let _armed = arm_lock.lock().unwrap();
            if let Some(channel) = lookup_osc52(name).filter(|channel| channel.is_alive()) {
                Some(channel)
            } else {
                Self::arm(name, deadline).map(|channel| {
                    let channel = Arc::new(channel);
                    OSC52_REGISTRY
                        .lock()
                        .unwrap()
                        .insert(name.to_string(), Arc::downgrade(&channel));
                    channel
                })
            }
        };
        drop(arm_lock);
        OSC52_ARM_LOCKS
            .lock()
            .unwrap()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        result
    }

    fn arm(name: &str, deadline: &crate::tmux::TmuxCommandDeadline) -> Option<Self> {
        if !tmux_supports_pipe_pane_io(deadline) {
            return None;
        }
        let target = super::utils::first_pane_id_with_deadline(name, deadline)?;
        let session = crate::tmux::Session::from_name(name);
        let owner = new_pipe_owner_id();
        if session.claim_vt_owner_with_deadline(
            &owner,
            crate::tmux::session::VT_OWNER_TTL,
            deadline,
        ) != OwnerClaim::Claimed
        {
            return None;
        }

        let n = SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let sock_dir = std::env::temp_dir().join(format!("aoe-osc52-{}-{n}", std::process::id()));
        let setup = || -> Option<(PathBuf, UnixListener)> {
            std::fs::create_dir_all(&sock_dir).ok()?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).ok()?;
            }
            let sock_path = sock_dir.join("s.sock");
            Some((sock_path.clone(), UnixListener::bind(sock_path).ok()?))
        };
        let Some((sock_path, listener)) = setup() else {
            let _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return None;
        };
        let Some(exe) = std::env::current_exe().ok() else {
            let _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return None;
        };

        let alive = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let clipboard = Arc::new(Mutex::new(None));
        let clipboard_seq = Arc::new(AtomicU64::new(0));
        let output = Arc::new(tokio::sync::watch::channel(0u64).0);
        let reader = {
            let alive = alive.clone();
            let stop = stop.clone();
            let clipboard = clipboard.clone();
            let clipboard_seq = clipboard_seq.clone();
            let output = output.clone();
            std::thread::spawn(move || {
                run_osc52_reader(listener, stop, alive, clipboard, clipboard_seq, output)
            })
        };
        let pipe_cmd = format!(
            "{} __vt-pipe {}",
            sh_quote(&exe.to_string_lossy()),
            sh_quote(&sock_path.to_string_lossy())
        );
        let armed = session
            .arm_vt_pipe_if_owner_with_deadline(&owner, &target, "-O", &pipe_cmd, true, deadline);
        if !armed {
            stop.store(true, Ordering::Relaxed);
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            let _ = UnixStream::connect(&sock_path);
            let _ = reader.join();
            let _ = std::fs::remove_dir_all(&sock_dir);
            return None;
        }
        let connect_deadline = (Instant::now() + Duration::from_millis(500)).min(deadline.deadline);
        while !alive.load(Ordering::Relaxed) {
            if Instant::now() >= connect_deadline {
                stop.store(true, Ordering::Relaxed);
                session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
                let _ = UnixStream::connect(&sock_path);
                let _ = reader.join();
                let _ = std::fs::remove_dir_all(&sock_dir);
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Some(Self {
            name: name.to_string(),
            owner_id: owner,
            target,
            clipboard,
            clipboard_seq,
            alive,
            output,
            stop,
            reader: Mutex::new(Some(reader)),
            sock_dir,
            sock_path,
            last_owner_hb: Mutex::new(Instant::now()),
        })
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// The pane this observer's pipe is armed on.
    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    /// A per-viewer receiver that changes on every pane write and when the
    /// observer dies (then [`Self::is_alive`] is false).
    pub(crate) fn subscribe_output(&self) -> tokio::sync::watch::Receiver<u64> {
        self.output.subscribe()
    }

    /// Start a new consumer at the current event sequence. This intentionally
    /// skips a value emitted before the consumer began observing, mirroring the
    /// old per-WebSocket watch receiver's `borrow_and_update` baseline.
    pub(crate) fn clipboard_sequence(&self) -> u64 {
        self.clipboard_seq.load(Ordering::Acquire)
    }

    /// Return the latest clipboard write after `seen`, advancing only this
    /// consumer's cursor. Unlike a destructive slot read, every WebSocket can
    /// mark an event seen while only its size owner forwards it.
    pub(crate) fn clipboard_after(&self, seen: &mut u64) -> Option<String> {
        osc52_clipboard_after(&self.clipboard, &self.clipboard_seq, seen)
    }

    /// Keep the exclusive pipe owner lease alive while the terminal snapshot
    /// worker still observes this pane.
    pub(crate) fn refresh_owner_heartbeat(&self) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.refresh_owner_heartbeat_with_deadline(&deadline);
    }

    pub(crate) fn refresh_owner_heartbeat_with_deadline(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        let Ok(mut last) = self.last_owner_hb.lock() else {
            return;
        };
        if last.elapsed() < Duration::from_millis(1500) {
            return;
        }
        *last = Instant::now();
        drop(last);
        let _ = crate::tmux::Session::from_name(&self.name)
            .refresh_vt_owner_with_deadline(&self.owner_id, deadline);
    }
    pub(crate) fn shutdown_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        let session = crate::tmux::Session::from_name(&self.name);
        session.release_vt_pipe_owner_with_deadline(&self.owner_id, &self.target, deadline);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(reader) = self.reader.lock().unwrap().take() {
            let _ = reader.join();
        }
        let _ = std::fs::remove_dir_all(&self.sock_dir);
    }
}

fn osc52_clipboard_after(
    clipboard: &Mutex<Option<String>>,
    clipboard_seq: &AtomicU64,
    seen: &mut u64,
) -> Option<String> {
    let seq = clipboard_seq.load(Ordering::Acquire);
    if seq == *seen {
        return None;
    }
    let text = clipboard.lock().ok().and_then(|slot| slot.clone())?;
    *seen = seq;
    Some(text)
}

fn run_osc52_reader(
    listener: UnixListener,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    clipboard: Arc<Mutex<Option<String>>>,
    clipboard_seq: Arc<AtomicU64>,
    output: Arc<tokio::sync::watch::Sender<u64>>,
) {
    let Ok((mut conn, _)) = listener.accept() else {
        return;
    };
    alive.store(true, Ordering::Relaxed);
    let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
    let mut scanner = Osc52Scanner::new();
    let mut buf = [0u8; 8192];
    while !stop.load(Ordering::Relaxed) {
        match conn.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(text) = scanner.feed(&buf[..n]) {
                    if let Ok(mut slot) = clipboard.lock() {
                        *slot = Some(text);
                        clipboard_seq.fetch_add(1, Ordering::Release);
                    }
                }
                output.send_modify(|generation| *generation += 1);
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    alive.store(false, Ordering::Relaxed);
    output.send_modify(|generation| *generation += 1);
}

impl Drop for Osc52Channel {
    fn drop(&mut self) {
        {
            let mut registry = OSC52_REGISTRY.lock().unwrap();
            if registry
                .get(&self.name)
                .is_some_and(|channel| channel.upgrade().is_none())
            {
                registry.remove(&self.name);
            }
        }
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.shutdown_with_deadline(&deadline);
    }
}

/// Test double for a channel that never armed a pipe: no reader thread, no
/// socket, flags set by the caller. Shared with consumer tests in other modules.
#[cfg(test)]
pub(crate) fn dummy_channel_with_input(
    name: &str,
    dir: &std::path::Path,
    input: bool,
) -> (Arc<VtChannel>, Arc<AtomicU8>) {
    let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
    let ch = Arc::new(VtChannel {
        name: name.to_string(),
        input,
        owner_id: new_pipe_owner_id(),
        target: format!("={name}:^"),
        server_pid: String::new(),
        physical: None,
        parser: Arc::new(Mutex::new(new_parser(4, 20, SCROLLBACK_LINES))),
        stream: Arc::new(Mutex::new(None)),
        app_cursor: Arc::new(AtomicBool::new(false)),
        lifecycle: lifecycle.clone(),
        wakeup: Arc::new(Mutex::new(None)),
        clipboard: Arc::new(Mutex::new(None)),
        chunk_seq: Arc::new(AtomicU64::new(0)),
        settled_chunk_seq: Arc::new(AtomicU64::new(0)),
        snapshot: Arc::new(Mutex::new(())),
        drain: Arc::new(Mutex::new(DrainControl::default())),
        last_chunk_ms: Arc::new(AtomicU64::new(0)),
        prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
        grid_gen: Arc::new(AtomicU64::new(0)),
        signals: Arc::new(ViewerSignals::new()),
        armed_at: Instant::now(),
        sample_cache: Mutex::new(None),
        sock_dir: dir.to_path_buf(),
        sock_path: dir.join("s.sock"),
        stop: Arc::new(AtomicBool::new(false)),
        reader: Mutex::new(None),
        cols: AtomicU16::new(20),
        rows: AtomicU16::new(4),
        last_size_check: Mutex::new(Instant::now()),
        pending_drift: Mutex::new(None),
        last_owner_hb: Mutex::new(Instant::now()),
        resize: Mutex::new(ResizeState::default()),
    });
    (ch, lifecycle)
}

/// Publish a live test double for `name` with the given input capability and
/// DECCKM state, as `acquire` would. The returned `Arc` keeps it registered.
#[cfg(test)]
pub(crate) fn register_live_for_test(
    name: &str,
    dir: &std::path::Path,
    input: bool,
    app_cursor: bool,
) -> Arc<VtChannel> {
    let (channel, lifecycle) = dummy_channel_with_input(name, dir, input);
    channel.app_cursor.store(app_cursor, Ordering::Relaxed);
    VtLifecycle::Live.store(&lifecycle);
    REGISTRY
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::downgrade(&channel));
    channel
}

#[cfg(test)]
pub(crate) fn register_live_input_peer_for_test(
    name: &str,
    dir: &std::path::Path,
) -> (Arc<VtChannel>, UnixStream) {
    let channel = register_live_for_test(name, dir, true, false);
    let (writer, peer) = UnixStream::pair().expect("native input socket pair");
    *channel.stream.lock().unwrap() = Some(writer);
    (channel, peer)
}

/// [`register_live_for_test`] holding `target`, as a channel armed on that pane would.
#[cfg(test)]
pub(crate) fn register_live_target_for_test(
    name: &str,
    dir: &std::path::Path,
    target: &str,
) -> Arc<VtChannel> {
    let (mut channel, lifecycle) = dummy_channel_with_input(name, dir, false);
    Arc::get_mut(&mut channel).expect("fresh channel").target = target.to_string();
    VtLifecycle::Live.store(&lifecycle);
    REGISTRY
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::downgrade(&channel));
    channel
}

#[cfg(test)]
pub(crate) struct HeldVtDrain {
    drain: Arc<Mutex<DrainControl>>,
    original: Option<DrainControl>,
    peer: UnixStream,
    probes: std::sync::mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

#[cfg(test)]
impl HeldVtDrain {
    pub(crate) fn observed_probe(&mut self) -> bool {
        self.probes.recv_timeout(Duration::from_secs(5)).is_ok()
    }

    pub(crate) fn acknowledge_next(&mut self) {
        use std::io::Write;
        let mut control = self.drain.lock().unwrap();
        control.next_now = Some(Instant::now());
        let queued = self
            .peer
            .write_all(&drain_frame(DRAIN_ACK, control.next_generation));
        drop(control);
        queued.expect("queue next native drain ACK before its deadline");
    }
}

#[cfg(test)]
impl Drop for HeldVtDrain {
    fn drop(&mut self) {
        // Wake the native reader before joining, including on assertion unwind.
        let shutdown = self.peer.shutdown(std::net::Shutdown::Both);
        let joined = self.reader.take().unwrap().join();
        *self.drain.lock().unwrap() = self.original.take().unwrap();
        if !std::thread::panicking() {
            shutdown.expect("shut down held drain socket");
            joined
                .expect("held drain reader exits")
                .expect("read native drain probes");
        }
    }
}

#[cfg(test)]
impl VtChannel {
    pub(crate) fn hold_drain_for_test(&self) -> HeldVtDrain {
        let (stream, peer) = UnixStream::pair().expect("held native drain socket");
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .expect("held drain ACK timeout");
        let mut input = peer.try_clone().expect("held drain reader socket");
        let (observed, probes) = std::sync::mpsc::channel();
        // Withhold ACKs, not reads, so control-socket backpressure is not tested.
        let reader = std::thread::spawn(move || loop {
            match read_drain_frame(&mut input) {
                Ok((DRAIN_PROBE, _)) => {
                    if observed.send(()).is_err() {
                        return Ok(());
                    }
                }
                Ok(frame) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("unexpected held drain frame: {frame:?}"),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(err) => return Err(err),
            }
        });
        let original = std::mem::replace(
            &mut *self.drain.lock().unwrap(),
            DrainControl {
                stream: Some(stream),
                ..DrainControl::default()
            },
        );
        HeldVtDrain {
            drain: self.drain.clone(),
            original: Some(original),
            peer,
            probes,
            reader: Some(reader),
        }
    }
}

#[cfg(test)]
pub(crate) fn unregister_for_test(name: &str) {
    REGISTRY.lock().unwrap().remove(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_bytes_mirror_tmux_paste_buffer() {
        assert_eq!(paste_bytes("a\nb", false), b"a\rb");
        assert_eq!(paste_bytes("a\nb", true), b"\x1b[200~a\rb\x1b[201~");
        assert_eq!(paste_bytes("", true), b"\x1b[200~\x1b[201~");
    }

    #[test]
    fn pipe_owner_ids_are_unique_per_channel_generation() {
        assert_ne!(new_pipe_owner_id(), new_pipe_owner_id());
    }

    #[test]
    fn transient_version_failure_is_not_cached() {
        let cache = std::sync::OnceLock::new();
        assert!(!cached_tmux_support(&cache, || None));
        assert!(cache.get().is_none());
        assert!(cached_tmux_support(&cache, || parse_tmux_pipe_support(
            "tmux 3.4"
        )));
        assert_eq!(cache.get(), Some(&true));
        assert!(cached_tmux_support(&cache, || panic!(
            "cached result must win"
        )));

        let cases = [
            ("tmux 3.3a", Some(false)),
            ("tmux next-3.5", Some(true)),
            ("bad", None),
        ];
        for (version, expected) in cases {
            assert_eq!(parse_tmux_pipe_support(version), expected, "{version}");
        }
    }

    #[test]
    fn pipe_input_requires_a_tmux_that_survives_a_dead_pane_write() {
        // Through 3.7a, tmux keeps the pipe-pane bufferevent after a pane's
        // process exits under remain-on-exit, so the next byte written to the
        // dead pane's input is a NULL bufferevent_write that takes the whole
        // server (every session) down. Output streaming is unaffected.
        let cases = [
            ("tmux 3.4", Some(false)),
            ("tmux 3.5a", Some(false)),
            ("tmux 3.7a", Some(false)),
            ("tmux 3.8", Some(true)),
            ("tmux next-3.8", Some(true)),
            ("tmux 4.0", Some(true)),
            ("bad", None),
        ];
        for (version, expected) in cases {
            assert_eq!(
                parse_tmux_pipe_input_support(version),
                expected,
                "{version}"
            );
        }
    }

    fn osc8(uri: &str, text: &str) -> String {
        format!("\x1b]8;;{uri}\x1b\\{text}\x1b]8;;\x1b\\")
    }

    fn rows_of(grid: &mut Grid, cols: u16, rows: u16) -> (Vec<String>, Vec<u32>) {
        let window = grid_content(grid, usize::from(rows) + 100, cols, rows);
        let lines = window
            .content
            .lines()
            .map(|l| l.trim_end_matches("\x1b[0m").to_string())
            .collect();
        (lines, window.wrapped)
    }

    #[test]
    fn osc8_targets_ride_their_cells_through_the_grid() {
        let url = "https://example.com/a/very/long/path";
        let link = |text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        // (name, pane output, rows of a 20x3 grid, wrapped rows)
        let cases: Vec<(&str, String, Vec<String>, Vec<u32>)> = vec![
            (
                "a soft wrap keeps the target on both rows",
                format!("ab {}\r\n", osc8(url, url)),
                vec![
                    format!("\x1b[0mab {}", link("https://example.c")),
                    format!("\x1b[0m{}", link("om/a/very/long/path")),
                    String::new(),
                ],
                vec![0],
            ),
            (
                "an app's own hard wrap, re-opening the link per row",
                format!(
                    "{}\r\n  {}\r\n",
                    osc8(url, "https://example.com"),
                    osc8(url, "/a/very/long/path")
                ),
                vec![
                    format!("\x1b[0m{}", link("https://example.com")),
                    format!("\x1b[0m  {}", link("/a/very/long/path")),
                    String::new(),
                ],
                vec![],
            ),
            (
                "scrolling carries the target with the row",
                format!("{}\r\n1\r\n2\r\n3", osc8(url, "docs")),
                vec![
                    format!("\x1b[0m{}", link("docs")),
                    "\x1b[0m1".into(),
                    "\x1b[0m2".into(),
                    "\x1b[0m3".into(),
                ],
                vec![],
            ),
            (
                "erasing a linked cell drops its target",
                format!("{} tail\r\x1b[2C\x1b[K", osc8(url, "docs")),
                vec![
                    format!("\x1b[0m{}", link("do")),
                    String::new(),
                    String::new(),
                ],
                vec![],
            ),
            (
                "overprinting a linked cell drops its target",
                format!("{}\rX", osc8(url, "docs")),
                vec![
                    format!("\x1b[0mX{}", link("ocs")),
                    String::new(),
                    String::new(),
                ],
                vec![],
            ),
            (
                "a target no client may open stays plain text",
                osc8("javascript:alert(1)", "click"),
                vec!["\x1b[0mclick".into(), String::new(), String::new()],
                vec![],
            ),
            (
                "a pane's selector stays text and a second never names a link",
                "a\u{E0100}\u{E0101}b".into(),
                vec!["\x1b[0ma\u{E0100}b".into(), String::new(), String::new()],
                vec![],
            ),
        ];
        for (name, output, want_rows, want_wrapped) in cases {
            let mut grid = new_parser(3, 20, 100);
            feed(&mut grid, output.as_bytes());
            let (rows, wrapped) = rows_of(&mut grid, 20, 3);
            assert_eq!(rows, want_rows, "{name}");
            assert_eq!(wrapped, want_wrapped, "{name}");
        }
    }

    #[test]
    fn osc8_split_across_reads_still_marks_its_cells() {
        let url = "https://example.com/x";
        let raw = format!("{}\r\n", osc8(url, "link"));
        let raw = raw.as_bytes();
        for split in 1..raw.len() {
            let mut grid = new_parser(2, 20, 0);
            feed(&mut grid, &raw[..split]);
            feed(&mut grid, &raw[split..]);
            assert_eq!(
                row_to_ansi(&grid, 0, 20),
                format!("\x1b[0m{}", osc8(url, "link")),
                "split at {split}"
            );
        }
    }

    #[test]
    fn a_linked_emoji_presentation_keeps_its_width() {
        let url = "https://example.com/heart";
        for text in ["\u{2764}\u{FE0F}", "e\u{301}\u{2764}\u{FE0F}"] {
            let mut plain = new_parser(2, 20, 0);
            feed(&mut plain, format!("{text}x").as_bytes());
            let linked = format!("{}x", osc8(url, text));
            // Whole, and split at every byte, including before and within U+FE0F.
            for split in 0..linked.len() {
                let mut grid = new_parser(2, 20, 0);
                feed(&mut grid, &linked.as_bytes()[..split]);
                feed(&mut grid, &linked.as_bytes()[split..]);
                assert_eq!(
                    grid.screen().cursor_position(),
                    plain.screen().cursor_position(),
                    "{text:?} split at {split}"
                );
                assert_eq!(
                    row_to_ansi(&grid, 0, 20),
                    format!("\x1b[0m{}x", osc8(url, text)),
                    "{text:?} split at {split}"
                );
            }
        }
    }

    #[test]
    fn a_link_never_costs_its_cell_text() {
        let url = "https://example.com/cell";
        let six = "\u{301}".repeat(6);
        let ten = "\u{301}".repeat(10);
        // (linked input, the same text unlinked, whether its first cell still
        // has room for the link); each ends on a linked `x`.
        let cases = [
            (
                osc8(url, "\u{845b}\u{E0101}x"),
                "\u{845b}\u{E0101}x".to_string(),
                true,
            ),
            (osc8(url, "e\u{301}x"), "e\u{301}x".to_string(), true),
            (osc8(url, &format!("e{ten}x")), format!("e{ten}x"), false),
            // Escapes that leave the cursor put, so the marks wait for the accents.
            (
                osc8(url, &format!("e\x1b[31m{six}x")),
                format!("e\x1b[31m{six}x"),
                true,
            ),
            (
                format!("{}{six}{}", osc8(url, "e"), osc8(url, "x")),
                format!("e{six}x"),
                true,
            ),
        ];
        let shown = |grid: &Grid| crate::tmux::utils::strip_ansi(&row_to_ansi(grid, 0, 20));
        for (linked_input, plain_input, linked_cell) in cases {
            let mut plain = new_parser(2, 20, 0);
            feed(&mut plain, plain_input.as_bytes());
            let x = plain.screen().cursor_position().1 - 1;
            // Split at every byte, so a read can end between the glyph and its
            // accents; the last `x` is linked only once its mark is flushed.
            for split in 0..=linked_input.len() {
                let mut linked = new_parser(2, 20, 0);
                feed(&mut linked, &linked_input.as_bytes()[..split]);
                feed_whole(&mut linked, &linked_input.as_bytes()[split..]);
                let at = format!("{plain_input:?} split at {split}");
                assert_eq!(shown(&linked), shown(&plain), "{at}");
                let first =
                    crate::tmux::osc8::split_cell(linked.screen().cell(0, 0).unwrap().contents());
                assert_eq!(first.1.is_some(), linked_cell, "{at}");
                let last =
                    crate::tmux::osc8::split_cell(linked.screen().cell(0, x).unwrap().contents());
                assert!(last.1.is_some(), "{at}: the next cell keeps its link");
            }
        }
    }

    #[test]
    fn an_osc8_target_keeps_every_semicolon() {
        // vte keeps 16 parameters: `8`, the params field, then the target's
        // pieces, so a target with 14 or more semicolons passes its cap.
        for semicolons in [13, 14, 30] {
            let url = format!("https://example.com/a{}", ";x".repeat(semicolons));
            let want = format!("\x1b[0m{}", osc8(&url, "go"));
            // vt100 and the scan both skip U+FFFD, so it ends no event.
            for lead in ["", "\u{fffd}"] {
                let input = format!("{lead}{}", osc8(&url, "go"));
                for split in 0..input.len() {
                    let mut grid = new_parser(2, 20, 0);
                    feed(&mut grid, &input.as_bytes()[..split]);
                    feed_whole(&mut grid, &input.as_bytes()[split..]);
                    assert_eq!(
                        row_to_ansi(&grid, 0, 20),
                        want,
                        "{semicolons} semicolons, lead {lead:?}, split at {split}"
                    );
                }
            }
        }
    }

    #[test]
    fn osc8_ids_free_once_no_cell_names_them() {
        let uri = |n: usize| format!("https://example.com/{n}");
        let runs = 3 * 1024;
        let lines: Vec<String> = (0..runs)
            .map(|n| format!("{}\r\n", osc8(&uri(n), "x")))
            .collect();
        // Targets scrolled off a grid without scrollback free their ids, whether
        // each arrives in its own read or all in one.
        for chunked in [true, false] {
            let mut grid = new_parser(2, 30, 0);
            if chunked {
                for line in &lines {
                    feed(&mut grid, line.as_bytes());
                }
            } else {
                feed(&mut grid, lines.concat().as_bytes());
            }
            assert_eq!(
                row_to_ansi(&grid, 0, 30),
                format!("\x1b[0m{}", osc8(&uri(runs - 1), "x")),
                "chunked: {chunked}"
            );
        }

        // A freed id never renames a cell still on either grid, however the
        // private mode spells its intermediates.
        for (enter, leave) in [
            (&b"\x1b[?1049h"[..], &b"\x1b[?1049l"[..]),
            (b"\x1b[?1049$h", b"\x1b[?1049$l"),
        ] {
            let kept = "https://example.com/kept";
            let mut grid = new_parser(2, 30, 0);
            feed(
                &mut grid,
                format!("{}\r\n", osc8(kept, "primary")).as_bytes(),
            );
            feed(&mut grid, enter);
            let shown = "https://example.com/shown";
            feed(&mut grid, format!("{}\r\n", osc8(shown, "alt")).as_bytes());
            for n in 0..runs {
                feed(
                    &mut grid,
                    format!("\x1b[2;1H{}", osc8(&uri(n), "x")).as_bytes(),
                );
            }
            assert_eq!(
                row_to_ansi(&grid, 0, 30),
                format!("\x1b[0m{}", osc8(shown, "alt"))
            );
            feed(&mut grid, leave);
            assert_eq!(
                row_to_ansi(&grid, 0, 30),
                format!("\x1b[0m{}", osc8(kept, "primary")),
                "{enter:?}"
            );
        }

        // A reset clears both grids, so a full table that just failed to
        // reclaim links the next target at once.
        let mut grid = new_parser(2, 30, 2 * runs);
        for n in 0..=1024 {
            feed(&mut grid, format!("{}\r\n", osc8(&uri(n), "x")).as_bytes());
        }
        feed(&mut grid, b"\x1bc");
        feed_whole(&mut grid, osc8(&uri(runs), "fresh").as_bytes());
        assert_eq!(
            row_to_ansi(&grid, 0, 30),
            format!("\x1b[0m{}", osc8(&uri(runs), "fresh"))
        );
    }

    #[test]
    fn a_seed_restores_the_soft_wraps_tmux_reported() {
        // (name, body, wrapped rows from the joined capture, grid rows' wraps)
        let cases: &[(&str, &str, &[u32], &[u32])] = &[
            ("a full row continues", "abcdefghij\nkl\n$\n", &[0], &[0]),
            ("no wraps", "abc\ndef\n", &[], &[]),
            // A capture at another width: joining would shift the layout.
            (
                "a row short of the grid keeps its break",
                "abcdef\ngh\n",
                &[0],
                &[],
            ),
            (
                "a selector widening the last glyph fills the row",
                "abcdefgh\u{2764}\u{FE0F}\nkl\n",
                &[0],
                &[0],
            ),
            (
                "a row a wide glyph left short keeps its break",
                "abcdefghi\n\u{4e2d}x\n",
                &[0],
                &[],
            ),
        ];
        for (name, body, wraps, want) in cases {
            let mut grid = new_parser(4, 10, 100);
            feed(
                &mut grid,
                &assemble_seed_stream(body.as_bytes(), wraps, &PaneSeedState::default(), (10, 4)),
            );
            let window = grid_content(&mut grid, 4, 10, 4);
            assert_eq!(window.wrapped, *want, "{name}");
            let texts: Vec<String> = window
                .content
                .lines()
                .map(crate::tmux::utils::strip_ansi)
                .map(|l| l.trim_end().to_string())
                .collect();
            let expect: Vec<&str> = body.lines().collect();
            assert_eq!(&texts[..expect.len()], &expect[..], "{name}: rows stay put");
        }
    }

    #[test]
    fn grid_content_preserves_interior_padding() {
        // A TUI lays a row out by positioning the cursor, not by writing runs of
        // spaces: "A" at col 0, then jump the cursor to col 11 (`ESC[12G`) and
        // write "B". The 10 cells in between are *default* (never written), so
        // vt100's `rows_formatted` skips them with `ESC[10C` (cursor forward).
        // `ansi_to_tui` ignores cursor movement, so the gap collapsed to "AB"
        // and aligned UIs lost their spacing (#2433). The literal serializer
        // must emit those columns as real spaces.
        let mut p = new_parser(2, 20, 0);
        p.process(b"A\x1b[12GB");
        let content = grid_content(&mut p, 2, 20, 2).content;
        assert!(
            content.contains("A          B"),
            "interior padding collapsed:\n{content:?}"
        );
        // No cursor-forward escape may leak into preview content.
        assert!(
            !content.contains("\x1b[10C") && !content.contains("\x1b[C"),
            "cursor-forward escape leaked:\n{content:?}"
        );
    }

    /// Display columns a row occupies once its escape sequences are removed.
    /// Measured as width, not `chars().count()`, so a wide glyph is counted as
    /// the two columns it actually paints.
    fn visible_width(row: &str) -> usize {
        use unicode_width::UnicodeWidthStr;
        UnicodeWidthStr::width(crate::tmux::utils::strip_ansi(row).as_str())
    }

    #[test]
    fn capture_rows_padded_fills_every_row_to_the_pane_width() {
        // (capture, width, height, visible text per row when it is pinned)
        let cases: [(&str, u16, u16, Option<&[&str]>); 8] = [
            ("ab\nlonger\n", 8, 3, Some(&["ab", "longer", ""])),
            ("line-1\nline-2\n", 10, 2, Some(&["line-1", "line-2"])),
            ("\x1b[41mred", 8, 1, Some(&["red"])),
            ("ab漢", 4, 1, Some(&["ab漢"])),
            ("ab漢", 7, 1, Some(&["ab漢"])),
            ("abc漢", 4, 2, None),
            ("keep", 3, 1, None),
            ("abcdefgh", 4, 2, None),
        ];
        for (capture, width, height, text) in cases {
            let rows = capture_rows_padded(capture.as_bytes(), width, height);
            assert_eq!(rows.len(), usize::from(height), "{capture:?}");
            for row in &rows {
                assert_eq!(
                    visible_width(row),
                    usize::from(width),
                    "{capture:?}: {row:?}"
                );
            }
            if let Some(text) = text {
                let plain: Vec<String> = rows
                    .iter()
                    .map(|r| crate::tmux::utils::strip_ansi(r).trim_end().to_string())
                    .collect();
                assert_eq!(plain, text, "{capture:?}");
            }
        }
        let styled = &capture_rows_padded(b"\x1b[41mred", 8, 1)[0];
        assert!(
            styled.ends_with("\x1b[0m     "),
            "padding not reset: {styled:?}"
        );
        let full = &capture_rows_padded("ab漢".as_bytes(), 4, 1)[0];
        assert!(
            !full.ends_with(' '),
            "a full row takes no padding: {full:?}"
        );
    }

    #[test]
    fn seed_install_reports_failure_and_preserves_newer_chunks() {
        let parser = Mutex::new(new_parser(24, 80, SCROLLBACK_LINES));
        parser.lock().unwrap().process(b"LIVE-CHUNK");
        let app_cursor = AtomicBool::new(false);
        let grid_gen = AtomicU64::new(0);
        let chunk_seq = AtomicU64::new(1);
        let settled_chunk_seq = AtomicU64::new(0);

        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                b"STALE-SNAPSHOT",
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, 0)),
                    pipe: None,
                },
            ),
            VtRefreshResult::Busy,
        );
        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                b"STALE-SNAPSHOT",
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, 1)),
                    pipe: None,
                },
            ),
            VtRefreshResult::Busy,
            "a seed must not overtake a read waiting on the parser"
        );
        let contents = parser.lock().unwrap().screen().contents();
        assert!(contents.contains("LIVE-CHUNK"));
        assert!(!contents.contains("STALE-SNAPSHOT"));

        let deadline = crate::tmux::TmuxCommandDeadline::with_timeout(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            seed_parser(
                "aoe_test_missing_seed",
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                false,
                (80, 24),
                &deadline,
                None,
                SeedInstallFence {
                    snapshot: None,
                    socket: None,
                    control: None,
                },
            ),
            VtRefreshResult::Failed,
        );
    }
    #[test]
    fn lf_to_crlf_unstaircases_seed_rows() {
        // capture-pane joins rows with bare LF; fed raw, the vt100 parser
        // staircases each row off the previous one's end column. lf_to_crlf
        // must make every row start at column 0 (regression: an idle/parked
        // prompt whose seed never gets a live repaint rendered staircased,
        // putting the cursor on the wrong row).
        let raw = b"line-1\nline-2\nREADY> ";
        let mut staircased = new_parser(6, 40, 0);
        staircased.process(raw);
        assert_eq!(
            staircased.screen().cell(1, 0).map(|c| c.contents()),
            Some(""),
            "control: bare LF should staircase (row 1 col 0 empty)"
        );

        let mut fixed = new_parser(6, 40, 0);
        fixed.process(&lf_to_crlf(raw));
        assert_eq!(
            fixed.screen().cell(0, 0).map(|c| c.contents()),
            Some("l"),
            "row 0 starts at col 0"
        );
        assert_eq!(
            fixed.screen().cell(1, 0).map(|c| c.contents()),
            Some("l"),
            "row 1 must start at col 0, not staircase"
        );
        assert_eq!(
            fixed.screen().cell(2, 0).map(|c| c.contents()),
            Some("R"),
            "prompt row starts at col 0"
        );
    }

    #[test]
    fn lf_to_crlf_leaves_existing_crlf_alone() {
        assert_eq!(lf_to_crlf(b"a\r\nb"), b"a\r\nb");
        assert_eq!(lf_to_crlf(b"a\nb"), b"a\r\nb");
    }

    #[test]
    fn strip_trailing_row_terminator_drops_only_the_last_newline() {
        // Only the single terminating newline goes; the padded blank rows stay
        // so the visible screen keeps its true vertical position.
        assert_eq!(
            strip_trailing_row_terminator(b"line-1\nREADY> \n\n\n"),
            b"line-1\nREADY> \n\n"
        );
        // A CRLF terminator drops both bytes.
        assert_eq!(strip_trailing_row_terminator(b"a\r\nb\r\n"), b"a\r\nb");
        // No terminator: unchanged.
        assert_eq!(strip_trailing_row_terminator(b"READY>"), b"READY>");
        assert_eq!(strip_trailing_row_terminator(b""), b"");
    }

    /// The seed lands the cursor at the queried, visible-screen-relative
    /// position (bottom-anchored when the pane outgrew the grid), honours its
    /// visibility, and never over-scrolls the content it replays.
    #[test]
    fn seed_places_the_cursor_where_the_pane_reports_it() {
        let lines = |rows: std::ops::Range<usize>, label: &str| -> String {
            rows.map(|i| format!("{label}{i:02}\n")).collect()
        };
        let full = lines(0..6, "row-full-content-");
        let history = lines(0..10, "HL");
        let outgrown = format!("{}READY> \n{}", lines(0..3, "line-"), "\n".repeat(4));
        // (body, grid rows, pane height, cursor x/y/visible) -> (position, text kept on screen)
        type Case<'a> = (&'a str, u16, u16, (u16, u16, bool), (u16, u16), &'a str);
        let cases: [Case; 4] = [
            (&full, 6, 6, (3, 1, true), (1, 3), "row-full-content-00"),
            (&history, 4, 4, (2, 1, true), (1, 2), "HL09"),
            (&outgrown, 6, 8, (7, 3, true), (1, 7), "READY>"),
            ("hi\n", 4, 0, (0, 0, false), (0, 0), "hi"),
        ];
        for (body, rows, pane_height, (cursor_x, cursor_y, cursor_visible), position, kept) in cases
        {
            let state = PaneSeedState {
                cursor_x,
                cursor_y,
                cursor_visible,
                pane_height,
                ..Default::default()
            };
            let mut p = new_parser(rows, 20, SCROLLBACK_LINES);
            p.process(&assemble_seed_stream(
                body.as_bytes(),
                &[],
                &state,
                (20, rows),
            ));
            let screen = p.screen();
            assert_eq!(screen.cursor_position(), position, "{}", screen.contents());
            assert_eq!(screen.hide_cursor(), !cursor_visible, "{body:?}");
            assert!(screen.contents().contains(kept), "{}", screen.contents());
        }
    }

    #[test]
    fn seed_leaves_no_pen_from_a_last_row_ending_styled() {
        // capture-pane leaves a row's style open when it runs to the edge.
        for (last_row, style) in [
            (
                "\x1b[38;5;244m\u{2500}\u{2500}\u{2500}\u{2500}",
                (vt100::Color::Idx(244), false),
            ),
            ("\x1b[4mlink", (vt100::Color::Default, true)),
        ] {
            let body = format!("hi\n{last_row}\n");
            let state = PaneSeedState {
                cursor_y: 0,
                pane_height: 2,
                ..PaneSeedState::default()
            };
            let mut grid = new_parser(2, 4, 0);
            feed_whole(
                &mut grid,
                &assemble_seed_stream(body.as_bytes(), &[], &state, (4, 2)),
            );
            // The app's pen is already reset, so its next write sends no SGR.
            feed_whole(&mut grid, b"\x1b[1;1Hok");
            let style_at = |row, col| {
                let cell = grid.screen().cell(row, col).unwrap();
                (cell.fgcolor(), cell.underline())
            };
            assert_eq!(
                style_at(1, 0),
                style,
                "seeded row keeps its style: {last_row:?}"
            );
            assert_eq!(grid.screen().cell(0, 0).unwrap().contents(), "o");
            assert_eq!(
                style_at(0, 0),
                (vt100::Color::Default, false),
                "pen: {last_row:?}"
            );
        }
    }

    #[test]
    fn seeded_cursor_row_reduces_to_cursor_y_when_heights_agree() {
        // The mapping must be the identity on the normal path (any scrollback
        // depth, grid as tall as the pane) and fall back to it when the probe
        // reported no geometry at all.
        let body = |rows: usize| -> Vec<u8> {
            let mut out = Vec::new();
            for i in 0..rows {
                out.extend_from_slice(format!("r{i}\n").as_bytes());
            }
            out
        };
        // (body rows, pane_height, cursor_y, grid rows, expected row)
        let cases: [(usize, u16, u16, u16, u16); 4] = [
            (4, 4, 2, 4, 2),
            // Six rows of scrollback ahead of a 4-row pane.
            (10, 4, 2, 4, 2),
            // No geometry in the probe: keep the plain mapping.
            (4, 0, 2, 4, 2),
            // Grid taller than the pane, so nothing scrolled off: the body's
            // own history still offsets the cursor by its depth.
            (4, 2, 1, 6, 3),
        ];
        for (body_rows, pane_height, cursor_y, rows, want) in cases {
            let state = PaneSeedState {
                cursor_y,
                pane_height,
                ..Default::default()
            };
            assert_eq!(
                seeded_cursor_row(&body(body_rows), &state, rows),
                want,
                "body_rows={body_rows} pane_height={pane_height} cursor_y={cursor_y} rows={rows}"
            );
        }
    }

    #[test]
    fn parse_seed_state_reads_extended_probe_fields() {
        // The probe line carries the drift-detector fields (history_size,
        // pane_height, pane_width) after the mode/cursor fields; all must
        // parse.
        let s = parse_seed_state("1 0 1 0 7 12 0 1 345 48 120");
        assert!(s.alt && !s.mouse && s.mouse_sgr && !s.mouse_all);
        assert_eq!((s.cursor_x, s.cursor_y), (7, 12));
        assert!(!s.cursor_visible && s.app_cursor);
        assert_eq!(
            (s.history_size, s.pane_height, s.pane_width),
            (345, 48, 120)
        );
        assert!(
            !s.bracketed_paste,
            "a probe without the flag field leaves 2004 off"
        );
        assert!(parse_seed_state("1 0 1 0 7 12 0 1 345 48 120 1").bracketed_paste);
        // A truncated line falls back to the old defaults instead of erroring,
        // so a probe against an odd tmux build still seeds something usable.
        let short = parse_seed_state("0 0 0 0 3 4");
        assert_eq!((short.cursor_x, short.cursor_y), (3, 4));
        assert!(short.cursor_visible);
        assert_eq!(
            (short.history_size, short.pane_height, short.pane_width),
            (0, 0, 0)
        );
    }

    #[test]
    fn split_seed_capture_separates_body_and_probe() {
        // The probe rides the same tmux invocation as the capture and lands as
        // the LAST output line. The body must survive byte-for-byte, blank
        // padded rows included, with its own trailing newline intact (that is
        // what `strip_trailing_row_terminator` expects to drop).
        let raw = b"row-a\n\n\nrow-d\n0 0 0 0 5 3 1 0 12 24\n";
        let (body, probe) = split_seed_capture(raw);
        assert_eq!(body, b"row-a\n\n\nrow-d\n");
        let post = parse_seed_state(probe);
        assert_eq!((post.cursor_x, post.cursor_y), (5, 3));
        assert_eq!((post.history_size, post.pane_height), (12, 24));

        // No capture rows at all (a zero-height oddity): the single line is
        // the probe, the body is empty.
        let (body, probe) = split_seed_capture(b"0 0 0 0 1 2 1 0 0 5\n");
        assert!(body.is_empty());
        assert_eq!(parse_seed_state(probe).cursor_y, 2);

        assert_eq!(split_seed_capture(b""), (&b""[..], ""));
    }

    #[test]
    fn is_probe_line_rejects_swallowed_capture_rows() {
        // A chained `capture-pane ; display-message` exits 0 even when the
        // display-message half silently fails (pane died mid-chain, verified
        // on tmux 3.6), so the split can hand back a capture row where the
        // probe belongs. The gate must reject anything that isn't the probe's
        // exact all-numeric field shape.
        let fields = SEED_STATE_FMT.split_whitespace().count();
        let probe = vec!["7"; fields].join(" ");
        assert!(is_probe_line(&probe));
        // Shell-ish pane content.
        assert!(!is_probe_line("$ cargo build --release"));
        assert!(!is_probe_line("zsh: command not found: python"));
        // A tmux older than 3.7 expands `#{bracket_paste_flag}`, the last
        // field, to nothing: still the probe.
        assert!(is_probe_line(&vec!["1"; fields - 1].join(" ")));
        // Numeric but truncated further (an old tmux missing another format
        // variable, or a half-written line).
        assert!(!is_probe_line(&vec!["1"; fields - 2].join(" ")));
        // One extra field is just as wrong as one missing.
        assert!(!is_probe_line(&vec!["1"; fields + 1].join(" ")));
        assert!(!is_probe_line(""));
    }

    #[test]
    fn seed_probe_agreement_detects_drift() {
        // `capture_seed_snapshot` accepts a snapshot only when the probes
        // bracketing the capture compare equal; every drift a mid-seed pane can
        // exhibit must break equality so the seed retries instead of pairing a
        // stale cursor with newer cells.
        let base = parse_seed_state("0 0 0 0 10 20 1 0 100 40 80");
        assert_eq!(base, parse_seed_state("0 0 0 0 10 20 1 0 100 40 80"));
        // Cursor moved (an echo, a CUP).
        assert_ne!(base, parse_seed_state("0 0 0 0 11 20 1 0 100 40 80"));
        // Scrolled with the cursor pinned to the same row: only history grew.
        assert_ne!(base, parse_seed_state("0 0 0 0 10 20 1 0 101 40 80"));
        // Alt-screen flip (a full-screen app starting or quitting).
        assert_ne!(base, parse_seed_state("1 0 0 0 10 20 1 0 100 40 80"));
        // Resize mid-seed changes the cursor's coordinate space.
        assert_ne!(base, parse_seed_state("0 0 0 0 10 20 1 0 100 41 80"));
        // Width-only resize rewraps the body while height, history, and cursor
        // can all compare equal.
        assert_ne!(base, parse_seed_state("0 0 0 0 10 20 1 0 100 40 79"));
        // DECTCEM toggle (app showed/hid the caret between the probes).
        assert_ne!(base, parse_seed_state("0 0 0 0 10 20 0 0 100 40 80"));
    }

    /// A hand-built channel (no tmux, no forwarder) for registry / sample tests.
    fn dummy_channel(name: &str, dir: &std::path::Path) -> (Arc<VtChannel>, Arc<AtomicU8>) {
        dummy_channel_with_input(name, dir, true)
    }

    #[test]
    fn output_only_channel_never_writes_to_the_pane() {
        // An output-only channel (tmux without the dead-pane pipe fix) must
        // steer every keystroke to the send-keys fallback and never touch the
        // socket, even when a forwarder is connected; a full channel delivers.
        for (input, delivered) in [(false, false), (true, true)] {
            let name = format!("aoe_test_vt_input_{input}_{}", std::process::id());
            let dir = tempfile::tempdir().expect("tempdir");
            let listener = UnixListener::bind(dir.path().join("s.sock")).expect("bind");
            let writer = UnixStream::connect(dir.path().join("s.sock")).expect("connect");
            let (mut pane_side, _) = listener.accept().expect("accept");
            pane_side
                .set_read_timeout(Some(Duration::from_millis(100)))
                .expect("read timeout");
            let (channel, lifecycle) = dummy_channel_with_input(&name, dir.path(), input);
            *channel.stream.lock().unwrap() = Some(writer);
            VtLifecycle::Live.store(&lifecycle);
            REGISTRY
                .lock()
                .unwrap()
                .insert(name.clone(), Arc::downgrade(&channel));

            let writer = live_input_writer(&name);
            assert_eq!(writer.is_some(), delivered, "input={input}");
            assert_eq!(
                writer.is_some_and(|writer| writer.write_input(b"x")),
                delivered,
                "input={input}"
            );
            let mut buf = [0u8; 8];
            let got = pane_side.read(&mut buf).unwrap_or(0);
            let want: &[u8] = if delivered { b"x" } else { b"" };
            assert_eq!(&buf[..got], want, "input={input}");

            REGISTRY.lock().unwrap().remove(&name);
        }
    }

    #[test]
    fn output_only_channel_still_reports_the_pane_cursor_mode() {
        // The web terminal re-encodes the browser's normal-mode cursor keys for
        // a DECCKM app before `send-keys -H` delivers them literally, so the
        // grid's cursor mode must stay readable while socket input is off.
        let name = format!("aoe_test_vt_cursor_mode_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let channel = register_live_for_test(&name, dir.path(), false, true);

        assert_eq!(cursor_mode(&name), Some(true));
        assert!(live_input_writer(&name).is_none());

        VtLifecycle::fail(&channel.lifecycle);
        assert_eq!(cursor_mode(&name), None, "a dead grid's mode is stale");

        unregister_for_test(&name);
    }

    /// An authoritative refresh reinstalls the grid rather than standing the
    /// channel down. The install goes through the same fence as the arm-time
    /// seed, so a snapshot still cannot land ahead of bytes the forwarder or
    /// the reader socket are holding; a refresh that cannot capture reports
    /// Failed and leaves the current grid in service.
    #[test]
    fn authoritative_refresh_reseeds_rather_than_standing_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (channel, lifecycle) = dummy_channel("aoe_test_vt_fallback", dir.path());
        VtLifecycle::Live.store(&lifecycle);
        channel.stop.store(true, Ordering::Relaxed);

        let deadline = crate::tmux::TmuxCommandDeadline::with_timeout(Duration::ZERO);
        assert_eq!(
            channel.refresh_authoritatively(&deadline),
            VtRefreshResult::Failed,
            "a capture that cannot run reports Failed, not a stand-down"
        );
        assert_eq!(
            channel.lifecycle(),
            VtLifecycle::Live,
            "a failed refresh must leave the live grid in service"
        );
    }

    /// A channel whose forwarder disconnected is recoverable: the pane usually
    /// comes back under the same tmux name after a restart, so `acquire` must
    /// re-arm rather than hand out the corpse.
    #[test]
    fn failed_registry_entry_is_rearmed_rather_than_reused() {
        let name = format!("aoe_test_vt_failed_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let (channel, lifecycle) = dummy_channel(&name, dir.path());
        VtLifecycle::fail(&lifecycle);
        REGISTRY
            .lock()
            .unwrap()
            .insert(name.clone(), Arc::downgrade(&channel));

        assert_eq!(
            lookup(&name).map(|c| c.lifecycle()),
            Some(VtLifecycle::Failed),
        );
        // No tmux pane backs this name, so the re-arm fails and yields None;
        // the point is that it was attempted rather than short-circuited.
        assert!(VtChannel::acquire(&name).is_none());

        REGISTRY.lock().unwrap().remove(&name);
    }

    #[test]
    fn reader_exit_marks_the_lifecycle_failed() {
        let lifecycle = AtomicU8::new(VtLifecycle::Live as u8);
        VtLifecycle::fail(&lifecycle);
        assert_eq!(VtLifecycle::load(&lifecycle), VtLifecycle::Failed);
    }

    #[test]
    fn expired_deadline_bounds_worker_owned_channel_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (channel, _) = dummy_channel("aoe_test_vt_shutdown", dir.path());
        let channel = Arc::try_unwrap(channel).ok().expect("sole channel owner");
        let deadline = crate::tmux::TmuxCommandDeadline::with_timeout(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));
        let started = Instant::now();
        channel.shutdown_with_deadline(&deadline);
        assert!(channel.stop.load(Ordering::Relaxed));
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(channel);

        let late_dir = tempfile::tempdir().expect("late reader tempdir");
        let sock_path = late_dir.path().join("late-reader.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind late reader");
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = stop.clone();
        let reader = std::thread::spawn(move || {
            let _ = listener.accept();
            let deadline = Instant::now() + Duration::from_millis(750);
            while !reader_stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let started = Instant::now();
        stop_and_wake_reader(&stop, &sock_path);
        reader.join().expect("late reader exits");
        assert!(stop.load(Ordering::Relaxed));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "arm-timeout cleanup must stop a reader accepted after the deadline",
        );
    }

    #[test]
    fn sample_rows_padded_renders_the_visible_grid_at_the_requested_rectangle() {
        // The live composite asks for pane 0's rectangle as tmux reports it,
        // which can differ from the grid's own size mid-resize. Every returned
        // row must occupy exactly the requested width, and there must be
        // exactly the requested number of them, or the panes spliced to the
        // right of this one shift.
        let name = format!("aoe_test_vt_padded_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel(&name, dir.path());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let sample_rows =
            |cols, rows| ch.sample_rows_padded_with_clock(cols, rows, &deadline, || 100);
        ch.parser
            .lock()
            .unwrap()
            .process(b"hello\r\nworld\r\n\x1b[41mfilled");

        // Exact rectangle.
        let sample = sample_rows(20, 4).expect("sample");
        let (rows, cursor) = (sample.rows, sample.cursor);
        assert!(!sample.incomplete, "no bracket open: publishable");
        assert_eq!(rows.len(), 4);
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(
                crate::tmux::utils::strip_ansi(r).chars().count(),
                20,
                "row {i} not padded to width: {r:?}"
            );
        }
        assert!(crate::tmux::utils::strip_ansi(&rows[0]).starts_with("hello"));
        assert!(crate::tmux::utils::strip_ansi(&rows[1]).starts_with("world"));
        // Cursor comes straight off the grid and is always trustworthy.
        assert!(cursor.position_reliable);

        // Narrower and shorter than the grid: truncate, never overflow.
        let rows = sample_rows(6, 2).expect("sample").rows;
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert_eq!(crate::tmux::utils::strip_ansi(r).chars().count(), 6);
        }

        // Taller than the grid (tmux says the pane grew before the grid caught
        // up): the extra rows are blank filler at the right width, not rows
        // borrowed from elsewhere.
        let rows = sample_rows(10, 6).expect("sample").rows;
        assert_eq!(rows.len(), 6);
        for (i, r) in rows.iter().enumerate() {
            let plain = crate::tmux::utils::strip_ansi(r);
            assert_eq!(plain.chars().count(), 10, "row {i}: {r:?}");
            if i >= 4 {
                assert!(plain.trim().is_empty(), "row {i} should be filler: {r:?}");
            }
        }

        // Mid-bracket the rows are a half-drawn repaint. A composite splices
        // them into the window next to panes captured whole, so the sample says
        // so and the preview keeps the frame it has.
        ch.signals.begin_hold(100);
        let held = sample_rows(20, 4).expect("sample");
        assert!(held.incomplete, "mid-bracket rows are not publishable");
        ch.signals.end_hold();
        assert!(!sample_rows(20, 4).expect("sample").incomplete);
    }

    #[test]
    fn acquire_does_not_reuse_a_dead_channel() {
        // Regression for the session-restart corpse: kill_clean recreates the
        // tmux session under the same name, the old channel dies, but a
        // surviving viewer's Arc keeps it registered. `acquire` must refuse
        // the dead entry (pre-fix it returned it, stranding every new viewer
        // on the capture fallback and re-pinning the corpse in the registry).
        let name = format!("aoe_test_vt_dead_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let (dead, _alive) = dummy_channel(&name, dir.path());
        REGISTRY
            .lock()
            .unwrap()
            .insert(name.clone(), Arc::downgrade(&dead));

        // With no real pane to arm against, a correct `acquire` reports None
        // rather than handing back the corpse.
        let got = VtChannel::acquire(&name);
        assert!(
            got.is_none_or(|c| c.is_alive()),
            "acquire must never return a dead channel"
        );

        REGISTRY.lock().unwrap().remove(&name);
    }

    #[test]
    #[serial_test::serial]
    fn live_channel_survives_a_split_before_its_pane() -> anyhow::Result<()> {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_vt_reorder");
        let session = crate::tmux::Session::from_name(guard.name());
        session.create("/tmp", Some("cat"), "default")?;
        let pane = crate::tmux::test_helpers::only_pane_id(guard.name());
        let receipt = session.observe_input_pane(&pane)?;
        let dir = tempfile::tempdir()?;
        let (mut before, lifecycle) = dummy_channel_with_input(guard.name(), dir.path(), false);
        let channel = Arc::get_mut(&mut before).expect("fresh channel");
        channel.target = pane;
        channel.server_pid = receipt.server.pid.to_string();
        channel.physical = Some(receipt);
        VtLifecycle::Live.store(&lifecycle);
        REGISTRY
            .lock()
            .unwrap()
            .insert(guard.name().to_owned(), Arc::downgrade(&before));
        let output = crate::tmux::tmux_command()
            .args(["split-window", "-b", "-d", "-t", &before.target, "cat"])
            .output()?;
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_ne!(
            crate::tmux::utils::first_pane_id_with_deadline(guard.name(), &deadline).as_deref(),
            Some(before.target.as_str()),
        );

        let after = VtChannel::acquire(guard.name()).expect("acquire after reordering");
        assert!(
            Arc::ptr_eq(&before, &after),
            "the original pane did not change"
        );
        Ok(())
    }

    #[test]
    fn paste_through_a_failed_channel_keeps_its_pane_only_while_it_is_in_the_session() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // Also keeps the server up across the kill so the recreated pane gets a new id.
        let other = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_vt_other");
        let shared = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_vt_shared");
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_vt_recreate");
        let tmux = |args: &[&str]| {
            let output = crate::tmux::tmux_command()
                .args(args)
                .output()
                .expect("tmux");
            assert!(output.status.success(), "tmux {args:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let create = |name: &str| {
            let mut args: Vec<String> = ["new-session", "-d", "-s", name, "cat"]
                .iter()
                .map(|arg| arg.to_string())
                .collect();
            crate::tmux::utils::append_pane_base_index_args(&mut args, name);
            tmux(&args.iter().map(String::as_str).collect::<Vec<_>>());
        };
        let link_into_guard = |source: &str| {
            tmux(&[
                "link-window",
                "-d",
                "-s",
                &format!("={source}:"),
                "-t",
                &format!("={}:", guard.name()),
            ]);
        };
        let capture = |pane: &str| tmux(&["capture-pane", "-p", "-t", pane]);
        create(other.name());
        create(shared.name());
        create(guard.name());
        link_into_guard(other.name());
        let dead_pane = crate::tmux::test_helpers::only_pane_id(&format!("={}:^", guard.name()));
        tmux(&["kill-session", "-t", guard.name()]);
        create(guard.name());
        let live_pane = crate::tmux::test_helpers::only_pane_id(guard.name());
        assert_ne!(dead_pane, live_pane);
        let other_pane = crate::tmux::test_helpers::only_pane_id(other.name());
        let shared_pane = crate::tmux::test_helpers::only_pane_id(shared.name());
        let tracked_pane = tmux(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &live_pane,
            "cat",
        ])
        .trim()
        .to_string();
        link_into_guard(shared.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert_eq!(
            crate::tmux::utils::first_pane_id_with_deadline(guard.name(), &deadline),
            Some(live_pane.clone()),
            "the tracked pane must not be the session's first pane"
        );
        let pid = server_pid(&tracked_pane, &deadline).expect("server pid");
        let restarted_pid = format!("{pid}0");

        // `other_pane` was linked into the killed session and outlived it in
        // `other`. Its id also models a restarted server reusing a number.
        let cases = [
            (&tracked_pane, &pid, "kept-tracked", &tracked_pane),
            (&shared_pane, &pid, "kept-linked", &shared_pane),
            (&dead_pane, &pid, "after-recreate", &live_pane),
            (&other_pane, &pid, "lost-link", &live_pane),
            (&tracked_pane, &restarted_pid, "after-restart", &live_pane),
        ];
        for (held_target, held_pid, text, expected) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let (mut held, lifecycle) = dummy_channel(guard.name(), dir.path());
            let channel = Arc::get_mut(&mut held).expect("unshared");
            channel.target = held_target.clone();
            channel.server_pid = held_pid.clone();
            VtLifecycle::fail(&lifecycle);
            REGISTRY
                .lock()
                .unwrap()
                .insert(guard.name().to_string(), Arc::downgrade(&held));

            crate::tmux::Session::from_name(guard.name())
                .paste_text(text)
                .unwrap_or_else(|e| panic!("paste {text} failed: {e}"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !capture(expected).contains(text) {
                assert!(
                    Instant::now() < deadline,
                    "paste {text} never reached {expected}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            for pane in [&live_pane, &tracked_pane, &other_pane, &shared_pane] {
                assert!(
                    pane == expected || !capture(pane).contains(text),
                    "paste {text} also reached {pane}"
                );
            }
        }
    }

    #[test]
    fn concurrent_acquire_for_one_session_serializes_without_deadlock() {
        // Two racing acquires for the same (nonexistent) session must both
        // come back (None here, since there is no pane to arm), not deadlock
        // on the per-session arm lock, and a dead registry entry must not
        // wedge the serialized path either.
        let name = format!("aoe_test_vt_race_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let (dead, _alive) = dummy_channel(&name, dir.path());
        REGISTRY
            .lock()
            .unwrap()
            .insert(name.clone(), Arc::downgrade(&dead));

        let arm_lock = Arc::new(Mutex::new(()));
        ARM_LOCKS
            .lock()
            .unwrap()
            .insert(name.clone(), arm_lock.clone());
        let held_arm = arm_lock.lock().unwrap();
        let n1 = name.clone();
        let t1 = std::thread::spawn(move || VtChannel::acquire(&n1));
        let n2 = name.clone();
        let t2 = std::thread::spawn(move || VtChannel::acquire(&n2));
        let arrival = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&arm_lock) < 4 {
            assert!(
                Instant::now() < arrival,
                "both acquires must reach the held arm lock"
            );
            std::thread::yield_now();
        }
        drop(held_arm);
        drop(arm_lock);
        let r1 = t1.join().expect("thread 1");
        let r2 = t2.join().expect("thread 2");
        assert!(
            r1.is_none_or(|c| c.is_alive()) && r2.is_none_or(|c| c.is_alive()),
            "neither racer may receive a dead channel"
        );
        // Finished arm locks are pruned by the next acquire (the last
        // finisher retains only its own): after an unrelated acquire runs,
        // the raced session's lock must be gone from the map.
        let other = format!("aoe_test_vt_race_other_{}", std::process::id());
        let _ = VtChannel::acquire(&other);
        assert!(
            !ARM_LOCKS.lock().unwrap().contains_key(&name),
            "arm locks must prune once no acquire is in flight"
        );

        REGISTRY.lock().unwrap().remove(&name);
    }

    #[test]
    fn sample_serves_cache_until_grid_gen_bumps() {
        // The cache must key on the grid generation: same gen => cached
        // assembly (even if the parser has quietly advanced, the reader
        // always bumps gen first in real operation); bumped gen => fresh
        // assembly. `reconcile_grid` stays quiescent here because
        // `last_size_check` is fresh, so no tmux fork runs.
        let name = format!("aoe_test_vt_cache_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel(&name, dir.path());

        ch.parser.lock().unwrap().process(b"one");
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);
        let first = ch.sample(4).content;
        assert!(first.contains("one"), "fresh assembly:\n{first:?}");

        // Advance the parser WITHOUT bumping gen: the cache must still serve
        // the old frame (this is what makes an idle pane's cadence cheap).
        ch.parser.lock().unwrap().process(b" two");
        let cached = ch.sample(4).content;
        assert!(
            !cached.contains("two"),
            "same generation must serve the cached assembly:\n{cached:?}"
        );

        // Bump gen (what the reader does per chunk): fresh assembly.
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);
        let fresh = ch.sample(4).content;
        assert!(
            fresh.contains("two"),
            "bumped generation must reassemble:\n{fresh:?}"
        );

        // A different window size also misses the cache.
        let wider = ch.sample(3).content;
        assert!(wider.contains("two"), "window change must reassemble");
    }

    #[test]
    fn seed_replays_application_cursor_mode() {
        // `#{keypad_cursor_flag}` reports DECCKM; the seed must replay it so a
        // channel armed while an app is already in application-cursor mode
        // (vim, a full-screen agent) encodes arrows as `ESC O A` from the
        // first keystroke, instead of misencoding until the app re-emits the
        // mode. This also pins the vt100 primitive: `ESC [ ? 1 h` must
        // surface as `application_cursor()`, which is what `seed_parser`
        // stores into the channel's input-path flag.
        let on = PaneSeedState {
            app_cursor: true,
            ..Default::default()
        };
        let mut p = new_parser(4, 10, 0);
        p.process(&assemble_seed_stream(b"hi\n", &[], &on, (80, 4)));
        assert!(
            p.screen().application_cursor(),
            "keypad_cursor_flag=1 must seed DECCKM"
        );

        let off = PaneSeedState::default();
        let mut p = new_parser(4, 10, 0);
        p.process(&assemble_seed_stream(b"hi\n", &[], &off, (80, 4)));
        assert!(
            !p.screen().application_cursor(),
            "keypad_cursor_flag=0 must leave DECCKM off"
        );
    }

    #[test]
    fn seed_replays_bracketed_paste_mode() {
        // An agent enables DECSET 2004 once at startup. A channel armed later
        // seeds from `capture-pane`, which carries no modes, so the flag must be
        // replayed or the input writer sends a multi-line paste unbracketed and
        // the agent submits it line by line.
        let on = PaneSeedState {
            bracketed_paste: true,
            ..Default::default()
        };
        let mut p = new_parser(4, 10, 0);
        p.process(&assemble_seed_stream(b"hi\n", &[], &on, (80, 4)));
        assert!(
            p.screen().bracketed_paste(),
            "bracket_paste_flag=1 must seed DECSET 2004"
        );

        let mut p = new_parser(4, 10, 0);
        p.process(&assemble_seed_stream(
            b"hi\n",
            &[],
            &PaneSeedState::default(),
            (80, 4),
        ));
        assert!(
            !p.screen().bracketed_paste(),
            "bracket_paste_flag=0 must leave DECSET 2004 off"
        );
    }

    #[test]
    fn reader_bumps_grid_gen_per_chunk() {
        use std::io::Write;

        // The sample cache keys on the grid generation; every parsed chunk
        // must bump it, or a stale cached assembly would be served after new
        // output landed.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: Arc::new(Mutex::new(new_parser(24, 80, 0))),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        conn.write_all(b"first-chunk").expect("write");

        let deadline = Instant::now() + Duration::from_secs(5);
        while grid_gen.load(Ordering::Relaxed) < 1 {
            assert!(Instant::now() < deadline, "reader never bumped grid_gen");
            std::thread::sleep(Duration::from_millis(2));
        }

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn idle_reader_leaves_snapshot_available_during_readiness_wait() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let snapshot = Arc::new(Mutex::new(()));
        let (waiting, idle_rx, resume_tx) = TestRendezvous::new();
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: Arc::new(Mutex::new(new_parser(24, 80, 0))),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: snapshot.clone(),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let conn = UnixStream::connect(&sock).expect("connect");
        let reader = std::thread::spawn(move || {
            let mut waiting = Some(waiting);
            run_reader_with_wait(listener, ctx, chunk_now_ms, |_| {
                if let Some(boundary) = waiting.take() {
                    boundary.hold();
                }
                0
            });
        });
        let reached_idle = idle_rx.recv_timeout(Duration::from_secs(5));
        let available = snapshot.try_lock().is_ok();

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        drop(resume_tx);
        let joined = reader.join();

        reached_idle.expect("reader entered the held readiness operation");
        joined.expect("reader exits");
        assert!(
            available,
            "snapshot must stay available during the readiness wait"
        );
    }

    #[test]
    fn an_idle_reader_links_the_last_glyph_of_a_closed_run() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let parser = Arc::new(Mutex::new(new_parser(2, 20, 0)));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        let url = "https://example.com/idle";
        conn.write_all(osc8(url, "go").as_bytes()).expect("write");

        // The read ends on the run's close, so the `o` mark waits for a read
        // that never comes until the idle poll flushes it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let linked = loop {
            let row = row_to_ansi(&parser.lock().unwrap(), 0, 20);
            if row == format!("\x1b[0m{}", osc8(url, "go")) || Instant::now() > deadline {
                break row;
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
        assert_eq!(linked, format!("\x1b[0m{}", osc8(url, "go")));
        assert!(
            grid_gen.load(Ordering::Relaxed) >= 2,
            "the flush bumps grid_gen"
        );
    }

    #[test]
    fn reader_keeps_published_input_socket_blocking_under_backpressure() {
        use std::io::{Read, Write};

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
        let stream = Arc::new(Mutex::new(None));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: Arc::new(Mutex::new(new_parser(24, 80, 0))),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: stream.clone(),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: lifecycle.clone(),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let mut peer = UnixStream::connect(&sock).expect("connect");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            while VtLifecycle::load(&lifecycle) != VtLifecycle::Live {
                assert!(Instant::now() < deadline, "reader never connected");
                std::thread::sleep(Duration::from_millis(2));
            }

            let mut prefilled = 0;
            {
                let mut published = stream.lock().expect("published stream");
                let input = published.as_mut().expect("reader published input socket");
                let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFL) };
                assert!(flags >= 0, "read input socket flags");
                assert_eq!(flags & libc::O_NONBLOCK, 0, "input socket must block");

                // Darwin send(MSG_DONTWAIT) only avoids waiting for the socket
                // buffer lock; it can still wait for buffer space. Saturate with
                // bounded blocking writes instead, without changing O_NONBLOCK
                // on the open-file description shared with the reader.
                input
                    .set_write_timeout(Some(Duration::from_millis(20)))
                    .unwrap();
                let fill = [b'p'; 4096];
                loop {
                    match input.write(&fill) {
                        Ok(0) => panic!("saturating write made no progress"),
                        Ok(sent) => prefilled += sent,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) => {
                            assert!(
                                matches!(
                                    err.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ),
                                "saturating write failed: {err}"
                            );
                            break;
                        }
                    }
                }
                // A broken delivery must not strand the writer during teardown.
                input
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
            }
            let payload = vec![b'x'; 1024 * 1024];
            let writer_stream = stream.clone();
            let writer_payload = payload.clone();
            let writer = std::thread::spawn(move || {
                writer_stream
                    .lock()
                    .expect("published stream")
                    .as_mut()
                    .expect("reader published input socket")
                    .write_all(&writer_payload)
            });
            let mut prefix = vec![0; prefilled];
            let prefix_read = peer.read_exact(&mut prefix);
            let mut received = vec![0; payload.len()];
            let payload_read = peer.read_exact(&mut received);
            let shutdown = peer.shutdown(std::net::Shutdown::Both);
            let written = writer.join();
            prefix_read.expect("drain saturated socket");
            payload_read.expect("read complete input payload");
            shutdown.expect("shut down native socket");
            written
                .expect("input writer exits")
                .expect("write complete payload");
            assert!(prefix.iter().all(|byte| *byte == b'p'));
            assert_eq!(received, payload, "input payload must arrive exactly once");
        }));

        stop.store(true, Ordering::Relaxed);
        drop(peer);
        let joined = reader.join();
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
        joined.expect("reader exits");
    }

    #[test]
    fn seed_swap_abandons_a_chunk_that_landed_during_capture() {
        use std::io::Write;

        // #3617: `capture_seed_stream` forks tmux, so a chunk can reach the
        // live parser between the snapshot and the swap. Replacing the parser
        // would drop it from both grids and pipe-pane cannot redeliver it, so
        // the swap must stand down instead. Deterministic without tmux: drive
        // `run_reader` over a raw socket, then call the swap directly with the
        // generation a snapshot swap would have sampled before its capture.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let app_cursor = Arc::new(AtomicBool::new(false));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let chunk_seq = Arc::new(AtomicU64::new(0));
        let settled_chunk_seq = Arc::new(AtomicU64::new(0));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: app_cursor.clone(),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: chunk_seq.clone(),
            settled_chunk_seq: settled_chunk_seq.clone(),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");

        // The generation a snapshot swap reads before forking its capture.
        let since = grid_gen.load(Ordering::Relaxed);
        // The pane resumes output while that capture is in flight.
        conn.write_all(b"post-snapshot-chunk").expect("write");
        let deadline = Instant::now() + Duration::from_secs(5);
        while grid_gen.load(Ordering::Relaxed) == since {
            assert!(Instant::now() < deadline, "reader never applied the chunk");
            std::thread::sleep(Duration::from_millis(2));
        }

        let seed =
            assemble_seed_stream(b"snapshot-body\n", &[], &PaneSeedState::default(), (80, 24));
        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                Some(since),
                &seed,
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, 0)),
                    pipe: None,
                },
            ),
            VtRefreshResult::Busy,
            "swap must stand down once a chunk has landed"
        );
        let grid = parser.lock().expect("parser").screen().contents();
        assert!(
            grid.contains("post-snapshot-chunk"),
            "the raced chunk must survive in the live grid:\n{grid:?}"
        );

        // Same swap once the grid is quiet at the sampled generation: applies.
        let quiet = grid_gen.load(Ordering::Relaxed);
        let expected_chunk_seq = chunk_seq.load(Ordering::Acquire);
        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                Some(quiet),
                &seed,
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, expected_chunk_seq)),
                    pipe: None,
                },
            ),
            VtRefreshResult::Refreshed,
            "an unraced swap must apply the snapshot"
        );
        let grid = parser.lock().expect("parser").screen().contents();
        assert!(
            grid.contains("snapshot-body") && !grid.contains("post-snapshot-chunk"),
            "snapshot must replace the grid:\n{grid:?}"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn seed_counts_output_from_before_the_capture_fork_as_captured() {
        use std::io::Write;

        // Arming probes the pane before forking the capture, and a repainting
        // pane lands chunks in that window. tmux parses a chunk before it can
        // run a command sent after it, so those chunks are in the snapshot and
        // must not make the install stand down. A chunk after the fork still must.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let app_cursor = Arc::new(AtomicBool::new(false));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let chunk_seq = Arc::new(AtomicU64::new(0));
        let settled_chunk_seq = Arc::new(AtomicU64::new(0));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: app_cursor.clone(),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: chunk_seq.clone(),
            settled_chunk_seq: settled_chunk_seq.clone(),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        let wait_settled = |n: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while settled_chunk_seq.load(Ordering::Acquire) < n {
                assert!(Instant::now() < deadline, "reader never settled chunk {n}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let no_fence = || SeedInstallFence {
            snapshot: None,
            socket: None,
            control: None,
        };
        let sink = || SeedSink {
            parser: &parser,
            app_cursor: &app_cursor,
            grid_gen: &grid_gen,
        };

        let result = seed_parser_with(
            sink(),
            true,
            (80, 24),
            Some((&chunk_seq, &settled_chunk_seq)),
            no_fence(),
            |sample| {
                conn.write_all(b"probe-window-chunk").expect("write");
                wait_settled(1);
                let sampled = sample();
                let body = assemble_seed_stream(
                    b"snapshot-body\n",
                    &[],
                    &PaneSeedState::default(),
                    (80, 24),
                );
                Some((body, sampled))
            },
        );
        assert_eq!(
            result,
            VtRefreshResult::Refreshed,
            "output settled before the capture fork is part of the snapshot"
        );
        let grid = parser.lock().expect("parser").screen().contents();
        assert!(
            grid.contains("snapshot-body"),
            "snapshot must be installed:\n{grid:?}"
        );

        let result = seed_parser_with(
            sink(),
            true,
            (80, 24),
            Some((&chunk_seq, &settled_chunk_seq)),
            no_fence(),
            |sample| {
                let sampled = sample();
                conn.write_all(b"capture-window-chunk").expect("write");
                wait_settled(2);
                let body = assemble_seed_stream(
                    b"stale-snapshot\n",
                    &[],
                    &PaneSeedState::default(),
                    (80, 24),
                );
                Some((body, sampled))
            },
        );
        assert_eq!(
            result,
            VtRefreshResult::Busy,
            "output after the capture fork must still fence the install"
        );
        let grid = parser.lock().expect("parser").screen().contents();
        assert!(
            grid.contains("capture-window-chunk") && !grid.contains("stale-snapshot"),
            "the raced chunk must survive in the live grid:\n{grid:?}"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn unread_pipe_chunk_blocks_snapshot_replay() {
        use std::io::{Read, Write};

        let (mut reader, mut writer) = UnixStream::pair().expect("pipe pair");
        writer.write_all(b"UNREAD-MARKER").expect("queue output");

        let parser = Mutex::new(new_parser(24, 80, 0));
        let app_cursor = AtomicBool::new(false);
        let grid_gen = AtomicU64::new(0);
        let chunk_seq = AtomicU64::new(0);
        let settled_chunk_seq = AtomicU64::new(0);
        let seed_state = PaneSeedState {
            cursor_x: b"UNREAD-MARKER".len() as u16,
            ..PaneSeedState::default()
        };
        let seed = assemble_seed_stream(b"UNREAD-MARKER\n", &[], &seed_state, (80, 24));

        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                &seed,
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, 0)),
                    pipe: Some(&reader),
                },
            ),
            VtRefreshResult::Busy,
            "a snapshot must not overtake output still queued in the pipe",
        );

        let mut unread = [0; b"UNREAD-MARKER".len()];
        reader.read_exact(&mut unread).expect("drain output");
        parser.lock().unwrap().process(&unread);

        assert_eq!(
            swap_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                &seed,
                (80, 24),
                SeedGuard {
                    chunk: Some((&chunk_seq, &settled_chunk_seq, 0)),
                    pipe: Some(&reader),
                },
            ),
            VtRefreshResult::Refreshed,
            "a drained pipe allows the snapshot to install",
        );

        let contents = parser.lock().unwrap().screen().contents();
        assert!(
            contents.matches("UNREAD-MARKER").count() == 1,
            "the unread pipe chunk must be applied exactly once:\n{contents:?}"
        );
    }

    #[test]
    fn forwarder_read_barrier_blocks_snapshot_installation() {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let (pane_reader, mut pane_writer) = UnixStream::pair().expect("pane pair");
        let (mut reader, forwarder) = UnixStream::pair().expect("data pair");
        let (parent_control, forwarder_control) = UnixStream::pair().expect("control pair");
        let (read_tx, read_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let forwarder_thread = std::thread::spawn(move || {
            let mut pause_once = true;
            pump_pane_output_with_hook(
                pane_reader.as_raw_fd(),
                &forwarder,
                Some(&forwarder_control),
                &mut || {
                    if pause_once {
                        pause_once = false;
                        read_tx.send(()).expect("signal forwarder read");
                        resume_rx.recv().expect("resume forwarder");
                    }
                },
            );
        });

        pane_writer
            .write_all(b"FORWARDER-MARKER")
            .expect("queue pane output");
        read_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("forwarder must pause after reading pane output");

        let parser = Mutex::new(new_parser(6, 40, 0));
        let app_cursor = AtomicBool::new(false);
        let grid_gen = AtomicU64::new(0);
        let control = Mutex::new(DrainControl {
            stream: Some(parent_control),
            next_generation: 0,
            before_deadline: None,
            next_now: None,
        });
        assert_eq!(
            swap_drained_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                b"FORWARDER-MARKER\r\n",
                (40, 6),
                DrainedSeedGuard {
                    guard: SeedGuard {
                        chunk: None,
                        pipe: Some(&reader),
                    },
                    control: &control,
                },
            ),
            VtRefreshResult::Busy,
            "a snapshot must stand down while the forwarder owns a captured byte"
        );

        resume_tx.send(()).expect("resume forwarder");
        let mut forwarded = [0; b"FORWARDER-MARKER".len()];
        reader.read_exact(&mut forwarded).expect("forwarded marker");
        assert_eq!(&forwarded, b"FORWARDER-MARKER");
        drop(pane_writer);
        forwarder_thread.join().expect("forwarder exits");
    }

    /// Input remains usable while drain owns control, before its native deadline.
    #[test]
    fn entered_drain_leaves_input_socket_available() {
        use std::io::{Read, Write};

        let (mut data_reader, data_forwarder) = UnixStream::pair().expect("data pair");
        let (parent_control, mut forwarder_control) = UnixStream::pair().expect("control pair");
        forwarder_control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound probe wait");
        let (before_deadline, entered_rx, resume_tx) = TestRendezvous::new();
        let socket = Arc::new(Mutex::new(Some(data_forwarder)));
        let control = Mutex::new(DrainControl {
            stream: Some(parent_control),
            next_generation: 0,
            before_deadline: Some(before_deadline),
            next_now: None,
        });
        let parser = Mutex::new(new_parser(6, 40, 0));
        let app_cursor = AtomicBool::new(false);
        let grid_gen = AtomicU64::new(0);
        let snapshot = Mutex::new(());
        let seed_socket = Arc::clone(&socket);
        let seed = std::thread::spawn(move || {
            install_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                b"INPUT-MUTEX-SEED\r\n",
                (40, 6),
                SeedGuard {
                    chunk: None,
                    pipe: None,
                },
                SeedInstallFence {
                    snapshot: Some(&snapshot),
                    socket: Some(&seed_socket),
                    control: Some(&control),
                },
            )
        });

        let entered = entered_rx.recv_timeout(Duration::from_secs(5));
        let wrote_input = socket
            .try_lock()
            .map(|mut guard| {
                guard
                    .as_mut()
                    .is_some_and(|stream| stream.write_all(b"x").is_ok())
            })
            .unwrap_or(false);
        let mut input = [0; 1];
        let received_input = wrote_input && data_reader.read_exact(&mut input).is_ok();

        let resumed = resume_tx.send(());
        drop(resume_tx);
        let probe = read_drain_frame(&mut forwarder_control);
        if let Ok((DRAIN_PROBE, generation)) = probe {
            let _ = forwarder_control.write_all(&drain_frame(DRAIN_ACK, generation));
        }
        let result = seed.join();

        entered.expect("drain is held after acquiring control and before its deadline");
        resumed.expect("resume drain");
        assert!(
            received_input,
            "input must traverse the socket while drain is held"
        );
        assert_eq!(&input, b"x");
        assert!(matches!(probe, Ok((DRAIN_PROBE, _))), "receive drain probe");
        // The native deadline can expire after release; drain protocol has separate tests.
        assert!(matches!(
            result.expect("seed exits"),
            VtRefreshResult::Busy | VtRefreshResult::Refreshed
        ));
    }

    #[test]
    fn drain_timeout_ignores_late_ack_and_recovers_on_retry() {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let (mut data_reader, mut data_forwarder) = UnixStream::pair().expect("data pair");
        let (parent_control, mut forwarder_control) = UnixStream::pair().expect("control pair");
        let (probe_tx, probe_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (late_ack_tx, late_ack_rx) = mpsc::channel();
        let (matching_tx, matching_rx) = mpsc::channel();
        let (written_tx, written_rx) = mpsc::channel();
        forwarder_control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let forwarder = std::thread::spawn(move || {
            let (kind, generation) =
                read_drain_frame(&mut forwarder_control).expect("receive first drain probe");
            assert_eq!(kind, DRAIN_PROBE);
            probe_tx.send(()).expect("signal held probe");
            resume_rx.recv().expect("release held pane byte");
            data_forwarder
                .write_all(b"RETRY-MARKER")
                .expect("forward held pane byte");
            late_ack_tx
                .send(
                    forwarder_control
                        .write_all(&drain_frame(DRAIN_ACK, generation))
                        .is_ok(),
                )
                .expect("report late ack");
            let (kind, generation) =
                read_drain_frame(&mut forwarder_control).expect("receive retry drain probe");
            assert_eq!(kind, DRAIN_PROBE);
            matching_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("release matching ACK");
            forwarder_control
                .write_all(&drain_frame(DRAIN_ACK, generation))
                .expect("acknowledge retry probe");
            // The final positive seed is not a scheduling test: queue its ACK
            // before that operation starts its native deadline.
            forwarder_control
                .write_all(&drain_frame(DRAIN_ACK, generation.wrapping_add(1)))
                .expect("prequeue seed ACK");
            written_tx.send(()).expect("matching and seed ACKs written");
            let (kind, next) =
                read_drain_frame(&mut forwarder_control).expect("receive seed probe");
            assert_eq!((kind, next), (DRAIN_PROBE, generation.wrapping_add(1)));
        });

        let control = Mutex::new(DrainControl {
            stream: Some(parent_control),
            next_generation: 0,
            before_deadline: None,
            next_now: None,
        });
        let parser = Mutex::new(new_parser(6, 40, 0));
        let app_cursor = AtomicBool::new(false);
        let grid_gen = AtomicU64::new(0);
        let first = swap_drained_seeded_parser(
            SeedSink {
                parser: &parser,
                app_cursor: &app_cursor,
                grid_gen: &grid_gen,
            },
            None,
            b"RETRY-MARKER\r\n",
            (40, 6),
            DrainedSeedGuard {
                guard: SeedGuard {
                    chunk: None,
                    pipe: Some(&data_reader),
                },
                control: &control,
            },
        );
        probe_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("forwarder receives first probe");
        assert_eq!(
            first,
            VtRefreshResult::Busy,
            "timed-out drain must stand down"
        );
        assert!(
            control.lock().unwrap().stream.is_some(),
            "a timed-out control connection remains available for a correlated retry"
        );

        resume_tx.send(()).expect("release forwarder");
        let mut marker = [0; b"RETRY-MARKER".len()];
        data_reader
            .read_exact(&mut marker)
            .expect("drain late pane byte");
        assert_eq!(&marker, b"RETRY-MARKER");
        assert!(
            late_ack_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("late ack result"),
            "the control stream remains open so the retry can observe generations"
        );

        let (second_read, rejected_rx, resume_read) = TestRendezvous::new();
        let (rejected, written, retried) = std::thread::scope(|scope| {
            let control = &control;
            let retry = scope.spawn(move || {
                let now = Instant::now();
                let mut reads = 0;
                let mut second_read = Some(second_read);
                drain_forwarder_with_io(
                    control,
                    || now,
                    |stream| {
                        reads += 1;
                        if reads == 2 && !second_read.take().unwrap().hold() {
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        read_drain_frame(stream)
                    },
                )
            });
            let rejected = rejected_rx.recv_timeout(Duration::from_secs(5));
            let _ = matching_tx.send(());
            let written = written_rx.recv_timeout(Duration::from_secs(5));
            let _ = resume_read.send(());
            (rejected, written, retry.join())
        });

        control.lock().unwrap().next_now = Some(Instant::now());
        assert_eq!(
            swap_drained_seeded_parser(
                SeedSink {
                    parser: &parser,
                    app_cursor: &app_cursor,
                    grid_gen: &grid_gen,
                },
                None,
                b"RETRY-MARKER\r\n",
                (40, 6),
                DrainedSeedGuard {
                    guard: SeedGuard {
                        chunk: None,
                        pipe: Some(&data_reader),
                    },
                    control: &control,
                },
            ),
            VtRefreshResult::Refreshed,
            "the correlated connection remains usable for the seed retry"
        );
        forwarder.join().expect("forwarder exits");
        rejected.expect("drain rejected the stale ACK before requesting another frame");
        written.expect("matching ACK was written before the next read");
        assert!(
            retried.expect("retry exits"),
            "matching ACK completes the retry"
        );
    }

    #[test]
    fn grid_content_preserves_color() {
        // SGR 31 (red fg) on "X" must round-trip as an SGR escape, not a bare
        // cursor move, so color survives into the preview.
        let mut p = new_parser(2, 20, 0);
        p.process(b"\x1b[31mX\x1b[0m");
        let content = grid_content(&mut p, 2, 20, 2).content;
        assert!(content.contains('X'), "glyph missing:\n{content:?}");
        assert!(
            content.contains("\x1b[31m") || content.contains("31m"),
            "red foreground lost:\n{content:?}"
        );
    }

    #[test]
    fn grid_content_keeps_trailing_styled_fill() {
        // "Hi" then a blue background erased to the end of the line (`ESC[K`
        // with a bg set): cols 2..10 carry a bgcolor but no glyph, like a status
        // bar or selection that runs to the right edge. They must survive as
        // colored spaces, not be trimmed as if blank.
        let mut p = new_parser(2, 10, 0);
        p.process(b"Hi\x1b[44m\x1b[K");
        let content = grid_content(&mut p, 2, 10, 2).content;
        let first = content.split('\n').next().unwrap_or("");
        assert!(
            first.contains("44m"),
            "trailing background fill dropped:\n{content:?}"
        );
        assert!(
            first.matches(' ').count() >= 8,
            "trailing fill should keep its eight cells as spaces:\n{content:?}"
        );
    }

    #[test]
    fn reader_pokes_registered_wakeup_on_grid_change() {
        use std::io::Write;

        // Drive run_reader against a raw socket pair (posing as the
        // pipe-pane forwarder), no tmux needed. This pins the echo-latency
        // wiring: pane output must poke the registered wakeup so the TUI
        // capture worker samples immediately instead of waiting out its poll
        // interval.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let stop = Arc::new(AtomicBool::new(false));
        let stream: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
        let wakeup_slot: Arc<Mutex<Option<ChangeWakeup>>> = Arc::new(Mutex::new(None));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            // Seeded upfront: this test has no capture-pane seed to wait for.
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream,
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: lifecycle.clone(),
            wakeup: wakeup_slot.clone(),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");

        let pair: ChangeWakeup = Arc::new((Mutex::new(0), Condvar::new()));
        *wakeup_slot.lock().unwrap() = Some(pair.clone());
        // Hold the parker's mutex BEFORE writing: the reader's notify takes
        // the same lock, so the wakeup cannot fire into the gap between this
        // write and the wait below (i.e. the wait result is deterministic).
        let guard = pair.0.lock().unwrap();
        conn.write_all(b"echo-marker").expect("write pane output");
        let (wake_guard, res) = pair
            .1
            .wait_timeout_while(guard, Duration::from_secs(5), |generation| *generation == 0)
            .expect("wait");
        // Release the pair's mutex before joining: the reader's exit path
        // notifies the wakeup one last time (death), and that notify takes
        // this same lock. Holding it across `join` would deadlock.
        drop(wake_guard);
        assert!(
            !res.timed_out(),
            "a grid change must poke the registered wakeup"
        );
        // The wake postdates the parse (notify runs after the parser lock is
        // released), so the change is already in the grid.
        assert!(
            parser
                .lock()
                .unwrap()
                .screen()
                .contents()
                .contains("echo-marker"),
            "pane bytes must land in the grid before the wakeup fires"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn osc52_scanner_extracts_clipboard_writes() {
        let hello = Some("hello");
        let cases: [(&[u8], Option<&str>); 11] = [
            (b"before\x1b]52;c;aGVsbG8=\x07after", hello),
            (b"\x1b]52;c;aGVsbG8=\x1b\\", hello),
            (b"\x1b]52;c;aGk\x07", Some("hi")),
            (b"\x1b]52;;aGVsbG8=\x07", hello),
            // Queries and empty writes are not copies.
            (b"\x1b]52;c;?\x07", None),
            (b"\x1b]52;c;\x07", None),
            (b"\x1b]52;c;=====\x07", None),
            // Other sequences are skipped and the latest write wins.
            (
                b"\x1b]0;title\x07\x1b[31m\x1b]521;x\x07\x1b]52;c;aGVsbG8=\x07",
                hello,
            ),
            (b"\x1b]52;c;aGVsbG8=\x07\x1b]52;c;aGk=\x07", Some("hi")),
            // tmux passthrough wrapping, with BEL and doubled-ESC ST.
            (b"\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\", hello),
            (b"\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x1b\x1b\\\x1b\\", hello),
        ];
        for (chunk, expected) in cases {
            assert_eq!(
                Osc52Scanner::new().feed(chunk).as_deref(),
                expected,
                "{:?}",
                String::from_utf8_lossy(chunk)
            );
        }
    }

    #[test]
    fn osc52_scanner_survives_arbitrary_chunk_splits() {
        // pipe-pane delivers reads at arbitrary boundaries; a copy split at
        // every byte position must still extract.
        let seq = b"noise\x1b]52;c;aGVsbG8=\x07more";
        for split in 1..seq.len() {
            let mut s = Osc52Scanner::new();
            let first = s.feed(&seq[..split]);
            let second = s.feed(&seq[split..]);
            assert_eq!(
                first.or(second),
                Some("hello".to_string()),
                "split at byte {split} lost the copy"
            );
        }
    }

    #[test]
    fn reader_publishes_osc52_clipboard_from_pane_stream() {
        use std::io::Write;

        // Drive run_reader against a raw socket (posing as the pipe-pane
        // forwarder): an OSC 52 write in the pane stream must land in the
        // channel's clipboard slot (#2420), while the surrounding bytes
        // still reach the grid.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let stop = Arc::new(AtomicBool::new(false));
        let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
        let clipboard: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: lifecycle.clone(),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: clipboard.clone(),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let settled = ctx.settled_chunk_seq.clone();
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        conn.write_all(b"visible\x1b]52;c;aGVsbG8=\x07")
            .expect("write pane output");

        let deadline = Instant::now() + Duration::from_secs(5);
        let copied = loop {
            if let Some(text) = clipboard.lock().unwrap().take() {
                break Some(text);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(copied.as_deref(), Some("hello"));
        while settled.load(Ordering::Acquire) < 1 {
            assert!(
                Instant::now() < deadline,
                "reader never settled copied chunk"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            parser
                .lock()
                .unwrap()
                .screen()
                .contents()
                .contains("visible"),
            "non-clipboard bytes must still reach the grid"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn reader_keeps_osc8_targets_on_the_grid() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            snapshot: Arc::new(Mutex::new(())),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        conn.write_all(b"see \x1b]8;;https://example.com/repo\x1b\\the repo\x1b]8;;\x1b\\ now")
            .expect("write pane output");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !parser.lock().unwrap().screen().contents().contains(" now")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
        drop(conn);
        reader.join().expect("reader thread");
        assert_eq!(
            row_to_ansi(&parser.lock().unwrap(), 0, 80),
            "\x1b[0msee \x1b]8;;https://example.com/repo\x1b\\the repo\x1b]8;;\x1b\\ now"
        );
    }

    /// tmux only learned to re-emit OSC 8 from `capture-pane -e` in 3.4 (its
    /// CHANGES lists "Add support for OSC 8 hyperlinks" under 3.3a -> 3.4), and
    /// aoe supports older tmux on the capture fallback. Skip rather than fail
    /// there (a missing tmux still fails under `AOE_REQUIRE_TOOLS=1`): the test
    /// is about aoe's handling of what tmux gives it.
    fn tmux_reemits_hyperlinks() -> bool {
        let out = crate::tmux::tmux_command().arg("-V").output();
        let Some(out) = out.ok().filter(|out| out.status.success()) else {
            crate::test_require::fail_if_required("tmux not available");
            return false;
        };
        // Its own threshold, not `parse_tmux_pipe_support`'s: that encodes when
        // `pipe-pane` became usable for the VT channel, and the two matching
        // today is a coincidence a future tmux requirement would silently break.
        const TMUX_OSC8_MIN: (u32, u32) = (3, 4);
        tmux_version(&String::from_utf8_lossy(out.stdout.as_slice())) >= TMUX_OSC8_MIN
    }

    /// `(major, minor)` parsed out of a `tmux -V` line, `(0, 0)` if unreadable.
    fn tmux_version(version: &str) -> (u32, u32) {
        let digits: String = version
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = digits.split('.');
        (
            parts.next().and_then(|p| p.parse().ok()).unwrap_or(0),
            parts.next().and_then(|p| p.parse().ok()).unwrap_or(0),
        )
    }

    /// The unit tests hand-build a `PaneSeedState`; this drives the real
    /// probe/capture/seed path against a live pane whose height differs from
    /// the grid being seeded, which is the shape #3824 turned on. Skips when
    /// tmux is unavailable, like the OSC 8 test below.
    #[test]
    #[serial_test::serial]
    fn real_tmux_seed_lands_the_cursor_on_the_prompt_at_a_shorter_grid() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_seed_geom");
        // The live spec's fixture: scrollback, then a prompt the cursor parks on.
        let script = "for i in $(seq 1 20); do echo \"line-$i\"; done; printf 'READY> '; sleep 30";
        let out = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                guard.name(),
                "-x",
                "80",
                "-y",
                "40",
                script,
                ";",
                "set-option",
                "-t",
                guard.name(),
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(out.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();

        // Wait for the prompt to be painted before seeding.
        let mut probe = PaneSeedState::default();
        for _ in 0..50 {
            probe = pane_seed_state(&target, &deadline).unwrap_or_default();
            if probe.cursor_y == 20 && probe.cursor_x == 7 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            (probe.pane_height, probe.cursor_y, probe.cursor_x),
            (40, 20, 7),
            "fixture must park the cursor on the prompt row of a 40-row pane"
        );

        // Seed a grid SHORTER than the pane, the racing shape: the body's top
        // rows scroll into history and take the prompt with them.
        let rows: u16 = 24;
        let stream = capture_seed_stream(&target, (80, rows), &deadline, || ())
            .expect("capture seed stream")
            .0;
        let mut p = new_parser(rows, 80, SCROLLBACK_LINES);
        p.process(&stream);

        let (cy, cx) = p.screen().cursor_position();
        let contents = p.screen().contents();
        let prompt_row = contents
            .lines()
            .position(|l| l.contains("READY>"))
            .expect("prompt must be on the visible screen");
        assert_eq!(
            (cy as usize, cx),
            (prompt_row, 7),
            "cursor must sit on the prompt row the shorter grid pushed up:\n{contents}"
        );
        assert_eq!(
            contents.lines().filter(|l| l.contains("READY>")).count(),
            1,
            "one prompt row only:\n{contents}"
        );
    }

    /// The seed and the capture fallback against a real tmux: a URL the pane
    /// soft-wrapped comes back flagged on both, and a link an app hard-wrapped
    /// itself keeps its whole target on every row it covers.
    #[test]
    #[serial_test::serial]
    fn real_tmux_keeps_wraps_and_wrapped_links() {
        if !tmux_reemits_hyperlinks() {
            eprintln!("Skipping test: tmux missing or older than 3.4 (no OSC 8)");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_wraps");
        let url = "https://example.com/a-long/path/that-wraps";
        let script = format!(
            concat!(
                r"printf 'see {url} done\n'; ",
                r"printf '\033]8;;{url}\033\\https://example.com/a-long\033]8;;\033\\\n'; ",
                r"printf '  \033]8;;{url}\033\\/path/that-wraps\033]8;;\033\\\n'; ",
                "sleep 30",
            ),
            url = url
        );
        let out = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                guard.name(),
                "-x",
                "30",
                "-y",
                "8",
                &script,
                ";",
                "set-option",
                "-t",
                guard.name(),
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(out.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let link = |text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        let mut seen = (Vec::new(), String::new());
        for _ in 0..50 {
            let stream = capture_seed_stream(&target, (30, 8), &deadline, || ())
                .map(|(stream, ())| stream)
                .unwrap_or_default();
            let mut grid = new_parser(8, 30, SCROLLBACK_LINES);
            feed(&mut grid, &stream);
            let window = grid_content(&mut grid, 8, 30, 8);
            seen = (window.wrapped, window.content);
            if seen.1.contains(&link("/path/that-wraps")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let (wrapped, content) = seen;
        let rows: Vec<&str> = content.lines().collect();
        assert_eq!(
            wrapped,
            vec![0],
            "the soft-wrapped URL spans rows 0 and 1:\n{content}"
        );
        assert!(
            rows[2].contains(&link("https://example.com/a-long")),
            "{content}"
        );
        assert!(rows[3].contains(&link("/path/that-wraps")), "{content}");

        let capture = crate::tmux::Session::from_name(guard.name())
            .capture_window_with_wraps_cached(8, &mut None)
            .expect("capture");
        assert_eq!(capture.wrapped, vec![0], "{}", capture.content);
    }

    /// `capture-pane -e` drops a soft-wrapped link's target past its first
    /// row; the seed and the capture fallback must still carry it there.
    #[test]
    #[serial_test::serial]
    fn real_tmux_keeps_a_soft_wrapped_link_on_every_row() {
        if !tmux_reemits_hyperlinks() {
            eprintln!("Skipping test: tmux missing or older than 3.4 (no OSC 8)");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_wrapped_osc8");
        let url = "https://example.com/a-long/path/that-wraps/twice-over";
        let script = format!(
            r"printf '\033[1mbold\033[0m see \033]8;;{url}\033\\{url}\033]8;;\033\\ done\n'; sleep 30"
        );
        let out = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                guard.name(),
                "-x",
                "20",
                "-y",
                "6",
                &script,
                ";",
                "set-option",
                "-t",
                guard.name(),
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(out.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let link = |text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        let pieces = [
            "https://exa",
            "mple.com/a-long/path",
            "/that-wraps/twice-ov",
            "er",
        ];
        let mut content = String::new();
        for _ in 0..50 {
            let stream = capture_seed_stream(&target, (20, 6), &deadline, || ())
                .map(|(stream, ())| stream)
                .unwrap_or_default();
            let mut grid = new_parser(6, 20, SCROLLBACK_LINES);
            feed(&mut grid, &stream);
            content = grid_content(&mut grid, 6, 20, 6).content;
            if content.contains("done") {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let rows: Vec<&str> = content.lines().collect();
        for (row, piece) in pieces.iter().enumerate() {
            assert!(rows[row].contains(&link(piece)), "row {row}:\n{content}");
        }
        assert!(
            !rows[1].contains("\x1b[1m"),
            "bold must not carry over:\n{content}"
        );

        let session = crate::tmux::Session::from_name(guard.name());
        let capture = session
            .capture_window_with_wraps_cached(6, &mut None)
            .expect("capture");
        assert_eq!(capture.wrapped, vec![0, 1, 2], "{}", capture.content);
        // The TUI's capture fallback, with no VT channel armed.
        let (single, _) = session.capture_pane_with_cursor(6).expect("capture");
        for content in [&capture.content, &single] {
            let want: Vec<(usize, String, String)> = pieces
                .iter()
                .enumerate()
                .map(|(row, piece)| (row, piece.to_string(), url.to_string()))
                .collect();
            let found: Vec<(usize, String, String)> = crate::tmux::osc8::row_links(content)
                .into_iter()
                .filter(|l| l.row < pieces.len())
                .map(|l| (l.row, l.text, l.uri))
                .collect();
            assert_eq!(found, want, "{content}");
        }
    }

    /// The seed and the capture fallback both read `capture-pane -e`, and the
    /// whole fix rests on tmux re-emitting a stored hyperlink there. Assert it
    /// against a real tmux rather than a hand-built fixture, so a change in how
    /// tmux serializes hyperlinks fails here instead of silently making every
    /// preview link inert.
    #[test]
    #[serial_test::serial]
    fn real_tmux_seed_keeps_hyperlinks_on_the_grid() {
        if !tmux_reemits_hyperlinks() {
            eprintln!("Skipping test: tmux missing or older than 3.4 (no OSC 8)");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_osc8_seed");
        // Two shapes that serialize differently: one with text after the link
        // on the same row, one where the link ends the row.
        let script = concat!(
            r"printf 'A: \033]8;;https://example.com/mid\033\\mid link\033]8;;\033\\ after\n'; ",
            r"printf 'B: \033]8;;https://example.com/eol\033\\eol link\033]8;;\033\\\n'; ",
            "sleep 30",
        );
        let out = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                guard.name(),
                "-x",
                "80",
                "-y",
                "24",
                script,
                ";",
                "set-option",
                "-t",
                guard.name(),
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(out.status.success());
        let expected = vec![
            (
                "mid link".to_string(),
                "https://example.com/mid".to_string(),
            ),
            (
                "eol link".to_string(),
                "https://example.com/eol".to_string(),
            ),
        ];
        let links_of = |content: &[u8]| -> Vec<(String, String)> {
            crate::tmux::osc8::row_links(&String::from_utf8_lossy(content))
                .into_iter()
                .map(|l| (l.text, l.uri))
                .collect()
        };
        let target = crate::tmux::test_helpers::only_pane_id(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let mut stream = Vec::new();
        for _ in 0..50 {
            stream = capture_seed_stream(&target, (80, 24), &deadline, || ())
                .map(|(stream, ())| stream)
                .unwrap_or_default();
            if links_of(&stream) == expected {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let mut grid = new_parser(24, 80, SCROLLBACK_LINES);
        feed(&mut grid, &stream);
        let window = grid_content(&mut grid, 24, 80, 24);
        assert_eq!(
            links_of(window.content.as_bytes()),
            expected,
            "capture-pane -e must round-trip both hyperlink shapes"
        );
    }

    #[test]
    fn osc52_observer_publishes_copy_without_a_vt_grid() {
        use std::io::Write;

        // Terminal fallback renders capture-pane cells, not a vt100 grid. Its
        // raw observer must still extract a copy from pipe-pane's byte stream.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(false));
        let clipboard = Arc::new(Mutex::new(None));
        let clipboard_seq = Arc::new(AtomicU64::new(0));
        let output = Arc::new(tokio::sync::watch::channel(0u64).0);
        let reader = {
            let stop = stop.clone();
            let alive = alive.clone();
            let clipboard = clipboard.clone();
            let clipboard_seq = clipboard_seq.clone();
            let output = output.clone();
            std::thread::spawn(move || {
                run_osc52_reader(listener, stop, alive, clipboard, clipboard_seq, output)
            })
        };
        let mut conn = UnixStream::connect(&sock).expect("connect");
        conn.write_all(b"\x1b]52;c;aGVsbG8=\x07")
            .expect("write pane output");

        let deadline = Instant::now() + Duration::from_secs(5);
        while clipboard_seq.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "observer never received OSC 52");
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut existing_viewer = 0;
        let mut newly_connected_viewer = clipboard_seq.load(Ordering::Acquire);
        assert_eq!(
            osc52_clipboard_after(&clipboard, &clipboard_seq, &mut existing_viewer).as_deref(),
            Some("hello")
        );
        assert_eq!(
            osc52_clipboard_after(&clipboard, &clipboard_seq, &mut newly_connected_viewer),
            None,
            "a new viewer must baseline rather than replay an old copy"
        );
        conn.write_all(b"\x1b]52;c;d29ybGQ=\x07")
            .expect("write second pane output");
        while clipboard_seq.load(Ordering::Acquire) < 2 {
            assert!(
                Instant::now() < deadline,
                "observer never received second OSC 52"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            osc52_clipboard_after(&clipboard, &clipboard_seq, &mut existing_viewer).as_deref(),
            Some("world")
        );
        assert_eq!(
            osc52_clipboard_after(&clipboard, &clipboard_seq, &mut newly_connected_viewer)
                .as_deref(),
            Some("world"),
            "each viewer must observe the new copy independently"
        );
        assert!(alive.load(Ordering::Relaxed), "observer never became live");

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    #[serial_test::serial]
    fn osc52_shutdown_closes_only_its_own_live_pipe() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_osc52_replaced");
        let mut args: Vec<String> = ["new-session", "-d", "-s", guard.name(), "cat"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        crate::tmux::utils::append_pane_base_index_args(&mut args, guard.name());
        let created = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        let pane = crate::tmux::test_helpers::only_pane_id(guard.name());
        let show = |format: &str| {
            let output = crate::tmux::tmux_command()
                .args(["display-message", "-p", "-t", &pane, format])
                .output()
                .expect("tmux display-message");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let session = crate::tmux::Session::from_name(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();

        // `replace`: a user pipe-pane lands before shutdown. `alive` is the
        // reader flag, which shutdown must not depend on. `unset_pid` drops
        // the recorded pid, as for a pane armed by an older binary. Release
        // closes a pipe only with `pane_pipe_pid`; the pid-less contract is
        // covered by `osc52_shutdown_without_pipe_pid_leaves_a_replacement_open`.
        if !crate::tmux::test_helpers::pane_pipe_pid_supported(&pane) {
            eprintln!("Skipping test: tmux lacks pane_pipe_pid");
            return;
        }
        let rows = [
            ("live", false, true, false, "0"),
            ("replaced_alive", true, true, false, "1"),
            ("replaced_dead", true, false, false, "1"),
            ("pid_unset", false, true, true, "1"),
        ];
        for (name, replace, alive, unset_pid, pane_pipe) in rows {
            let owner = format!("osc-{name}");
            assert_eq!(
                session.claim_vt_owner_with_deadline(
                    &owner,
                    crate::tmux::session::VT_OWNER_TTL,
                    &deadline
                ),
                OwnerClaim::Claimed
            );
            assert!(session.arm_vt_pipe_if_owner_with_deadline(
                &owner,
                &pane,
                "-O",
                "cat >/dev/null",
                true,
                &deadline,
            ));
            assert_ne!(show("#{@aoe_vt_pipe_pid}"), "", "{name}: pid recorded");
            if replace {
                let replaced = crate::tmux::tmux_command()
                    .args(["pipe-pane", "-O", "-t", &pane, "cat >/dev/null"])
                    .output()
                    .expect("user pipe-pane");
                assert!(replaced.status.success());
            }
            if unset_pid {
                let unset = crate::tmux::tmux_command()
                    .args(["set-option", "-u", "-t", &pane, "@aoe_vt_pipe_pid"])
                    .output()
                    .expect("unset pid");
                assert!(unset.status.success());
            }
            let pid_before = show("#{pane_pipe_pid}");
            let dir = tempfile::tempdir().expect("tempdir");
            let channel = Osc52Channel {
                name: guard.name().to_string(),
                owner_id: owner.clone(),
                target: pane.clone(),
                clipboard: Arc::new(Mutex::new(None)),
                clipboard_seq: Arc::new(AtomicU64::new(0)),
                alive: Arc::new(AtomicBool::new(alive)),
                output: Arc::new(tokio::sync::watch::channel(0u64).0),
                stop: Arc::new(AtomicBool::new(false)),
                reader: Mutex::new(None),
                sock_dir: dir.path().join("sock"),
                sock_path: dir.path().join("sock").join("s.sock"),
                last_owner_hb: Mutex::new(Instant::now()),
            };
            channel.shutdown_with_deadline(&deadline);
            assert_eq!(show("#{pane_pipe}"), pane_pipe, "{name}");
            if pane_pipe == "1" {
                assert_eq!(show("#{pane_pipe_pid}"), pid_before, "{name}: pipe kept");
            }
            for opt in ["@aoe_vt_owner", "@aoe_vt_pipe_owner", "@aoe_vt_pipe_pid"] {
                assert_eq!(show(&format!("#{{{opt}}}")), "", "{opt} {name}");
            }
            let _ = crate::tmux::tmux_command()
                .args(["pipe-pane", "-t", &pane])
                .output();
        }
    }

    #[test]
    fn forwarder_exits_when_the_reader_closes_an_idle_pane_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Keeping the write end open models a pane with no output.
        let _idle_pane =
            unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fds[1]) };
        let stdin_fd = fds[0];
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let path = sock.to_string_lossy().into_owned();
        std::thread::spawn(move || {
            let _ = run_pipe_from(stdin_fd, &path);
            let _ = done_tx.send(());
        });
        let (conn, _) = listener.accept().expect("accept");
        drop(conn);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("forwarder lingered after the reader closed the socket");
    }

    #[test]
    #[serial_test::serial]
    fn osc52_shutdown_without_pipe_pid_leaves_a_replacement_open() {
        if !crate::tmux::test_helpers::tmux_available() || which::which("perl").is_err() {
            crate::test_require::skip_or_fail("tmux or perl not available");
            return;
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_osc52_eof");
        let mut args: Vec<String> = ["new-session", "-d", "-s", guard.name(), "cat"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        crate::tmux::utils::append_pane_base_index_args(&mut args, guard.name());
        let created = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        let pane = crate::tmux::test_helpers::only_pane_id(guard.name());
        let session = crate::tmux::Session::from_name(guard.name());
        let deadline = crate::tmux::TmuxCommandDeadline::new();

        for (name, replace) in [("ours", false), ("replaced", true)] {
            let owner = format!("osc-eof-{name}");
            assert_eq!(
                session.claim_vt_owner_with_deadline(
                    &owner,
                    crate::tmux::session::VT_OWNER_TTL,
                    &deadline
                ),
                OwnerClaim::Claimed
            );
            let dir = tempfile::tempdir().expect("tempdir");
            let sock_path = dir.path().join("s.sock");
            let listener = UnixListener::bind(&sock_path).expect("bind");
            let stop = Arc::new(AtomicBool::new(false));
            let alive = Arc::new(AtomicBool::new(false));
            let reader = {
                let stop = stop.clone();
                let alive = alive.clone();
                std::thread::spawn(move || {
                    run_osc52_reader(
                        listener,
                        stop,
                        alive,
                        Arc::new(Mutex::new(None)),
                        Arc::new(AtomicU64::new(0)),
                        Arc::new(tokio::sync::watch::channel(0u64).0),
                    )
                })
            };
            let forwarder = format!(
                "perl -MIO::Socket::UNIX -e '$s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die; 1 while sysread($s, $b, 4096)' '{}'",
                sock_path.display()
            );
            assert!(session.arm_vt_pipe_if_owner_with_deadline(
                &owner, &pane, "-O", &forwarder, true, &deadline,
            ));
            let connect_by = Instant::now() + Duration::from_secs(5);
            while !alive.load(Ordering::Relaxed) {
                assert!(
                    Instant::now() < connect_by,
                    "{name}: forwarder never connected"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            if replace {
                let replaced = crate::tmux::tmux_command()
                    .args(["pipe-pane", "-O", "-t", &pane, "cat >/dev/null"])
                    .output()
                    .expect("user pipe-pane");
                assert!(replaced.status.success());
            }
            let unset = crate::tmux::tmux_command()
                .args(["set-option", "-u", "-t", &pane, "@aoe_vt_pipe_pid"])
                .output()
                .expect("unset recorded pipe pid");
            assert!(unset.status.success());
            let channel = Osc52Channel {
                name: guard.name().to_string(),
                owner_id: owner,
                target: pane.clone(),
                clipboard: Arc::new(Mutex::new(None)),
                clipboard_seq: Arc::new(AtomicU64::new(0)),
                alive,
                output: Arc::new(tokio::sync::watch::channel(0u64).0),
                stop,
                reader: Mutex::new(Some(reader)),
                sock_dir: dir.path().to_path_buf(),
                sock_path,
                last_owner_hb: Mutex::new(Instant::now()),
            };
            channel.shutdown_with_deadline(&deadline);
            let piped = || crate::tmux::test_helpers::pane_field(&pane, "#{pane_pipe}");
            if replace {
                assert_eq!(piped(), "1", "the user's pipe survives shutdown");
            } else {
                let closed_by = Instant::now() + Duration::from_secs(5);
                // tmux notices a dead pipe only when it next writes pane output.
                while piped() != "0" {
                    assert!(
                        Instant::now() < closed_by,
                        "forwarder EOF never closed the pipe"
                    );
                    let _ = crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &pane, "x"])
                        .output();
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let _ = crate::tmux::tmux_command()
                .args(["pipe-pane", "-t", &pane])
                .output();
        }
    }

    #[test]
    fn osc52_observer_signals_output_and_death() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let alive = Arc::new(AtomicBool::new(false));
        let output = Arc::new(tokio::sync::watch::channel(0u64).0);
        let mut rx = output.subscribe();
        let reader = {
            let alive = alive.clone();
            let output = output.clone();
            std::thread::spawn(move || {
                run_osc52_reader(
                    listener,
                    Arc::new(AtomicBool::new(false)),
                    alive,
                    Arc::new(Mutex::new(None)),
                    Arc::new(AtomicU64::new(0)),
                    output,
                )
            })
        };
        let mut conn = UnixStream::connect(&sock).expect("connect");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut wait_for_change = |what: &str| {
            while !rx.has_changed().unwrap() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(2));
            }
            rx.borrow_and_update();
        };

        conn.write_all(b"prompt$ ").expect("write pane output");
        wait_for_change("output never signalled");
        assert!(alive.load(Ordering::Relaxed));

        drop(conn);
        wait_for_change("death never signalled");
        assert!(!alive.load(Ordering::Relaxed));
        let _ = reader.join();
    }

    #[test]
    fn reader_chunk_timing_distinguishes_stream_from_lone_chunk() {
        use std::io::Write;

        // Socket reads remain separate; arrival times are local test input.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let parser = Arc::new(Mutex::new(new_parser(24, 80, 0)));
        let stop = Arc::new(AtomicBool::new(false));
        let chunk_seq = Arc::new(AtomicU64::new(0));
        let settled_chunk_seq = Arc::new(AtomicU64::new(0));
        let last_chunk_ms = Arc::new(AtomicU64::new(0));
        let prev_gap_ms = Arc::new(AtomicU64::new(u64::MAX));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            // Seeded upfront: this test has no capture-pane seed to wait for.
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq,
            settled_chunk_seq: settled_chunk_seq.clone(),
            last_chunk_ms: last_chunk_ms.clone(),
            prev_gap_ms: prev_gap_ms.clone(),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(ViewerSignals::new()),
        };
        let now = Arc::new(AtomicU64::new(100));
        let reader_now = now.clone();
        let reader = std::thread::spawn(move || {
            run_reader(listener, ctx, || reader_now.load(Ordering::Acquire))
        });
        let mut conn = UnixStream::connect(&sock).expect("connect");

        // Wait for the reader to publish the nth chunk's complete parser
        // and timing state. Writing the next chunk only after the previous is
        // settled also keeps them as separate reads (a unix stream is a byte
        // stream, so two pending writes could otherwise coalesce).
        let wait_seq = |n: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while settled_chunk_seq.load(Ordering::Acquire) < n {
                assert!(
                    Instant::now() < deadline,
                    "reader did not settle {n} chunks"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        for (index, (at, bytes, gap)) in [
            (100, &b"\x1b[2J"[..], u64::MAX),
            (104, &b"partial"[..], 4),
            (109, &b" repaint"[..], 5),
            (149, &b"!"[..], 40),
        ]
        .into_iter()
        .enumerate()
        {
            now.store(at, Ordering::Release);
            conn.write_all(bytes).expect("write chunk");
            wait_seq(index as u64 + 1);
            assert_eq!(last_chunk_ms.load(Ordering::Relaxed), at);
            assert_eq!(prev_gap_ms.load(Ordering::Relaxed), gap);
        }
        assert_eq!(
            parser.lock().unwrap().screen().contents(),
            "partial repaint!"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn grid_content_assembles_scrollback_and_screen() {
        // 4-row screen; 12 distinct lines means several rows scroll into
        // history. Markers are non-substrings of each other (LINE01 vs LINE12).
        let mut p = new_parser(4, 20, 100);
        for i in 1..=12 {
            p.process(format!("LINE{i:02}\r\n").as_bytes());
        }

        // A wide window returns history + screen, history_size > 0.
        let GridWindow {
            content, history, ..
        } = grid_content(&mut p, 100, 20, 4);
        assert!(history > 0, "expected scrollback depth, got {history}");
        assert!(
            content.contains("LINE01"),
            "missing oldest line:\n{content}"
        );
        assert!(
            content.contains("LINE12"),
            "missing newest line:\n{content}"
        );

        // A screen-sized window returns only the live screen (no old history),
        // and the offset is restored to the live edge afterward.
        let screen_only = grid_content(&mut p, 4, 20, 4).content;
        assert!(
            !screen_only.contains("LINE01"),
            "screen-only window should not include scrollback:\n{screen_only}"
        );
        assert_eq!(p.screen().scrollback(), 0, "live-edge offset not restored");
    }

    #[test]
    fn reader_fences_seed_windows_and_still_taps_clipboard() {
        use std::io::Write;

        // Output received before the initial capture is not replayed because
        // that later snapshot already contains it. The read still advances the
        // seed fence, and OSC 52 remains observable while the grid is unseeded.
        // Once seeded, every read advances the same fence before waiting on the
        // parser so an authoritative refresh cannot duplicate a queued chunk.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let seeded = Arc::new(AtomicBool::new(false));
        let parser = Arc::new(Mutex::new(new_parser(6, 40, 0)));
        let clipboard: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let snapshot = Arc::new(Mutex::new(()));
        let stream = Arc::new(Mutex::new(None));
        let app_cursor = Arc::new(AtomicBool::new(false));
        let chunk_seq = Arc::new(AtomicU64::new(0));
        let settled_chunk_seq = Arc::new(AtomicU64::new(0));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: parser.clone(),
            stop: stop.clone(),
            seeded: seeded.clone(),
            snapshot: snapshot.clone(),
            stream: stream.clone(),
            app_cursor: app_cursor.clone(),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: clipboard.clone(),
            chunk_seq: chunk_seq.clone(),
            settled_chunk_seq: settled_chunk_seq.clone(),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: Arc::new(ViewerSignals::new()),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, chunk_now_ms));
        let mut conn = UnixStream::connect(&sock).expect("connect");

        // Pre-seed: pane output plus an OSC 52 copy, all while `seeded == false`.
        conn.write_all(b"PRE-SEED-OUTPUT\x1b]52;c;aGVsbG8=\x07")
            .expect("write pre-seed");
        let deadline = Instant::now() + Duration::from_secs(5);
        while settled_chunk_seq.load(Ordering::Acquire) < 1 {
            assert!(
                Instant::now() < deadline,
                "reader never settled the pre-seed chunk"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            clipboard.lock().unwrap().as_deref(),
            Some("hello"),
            "clipboard must still be tapped while arming"
        );
        assert_eq!(
            grid_gen.load(Ordering::Relaxed),
            0,
            "a dropped pre-seed chunk must not bump the grid generation"
        );

        assert_eq!(chunk_seq.load(Ordering::Acquire), 1);
        assert_eq!(
            settled_chunk_seq.load(Ordering::Acquire),
            1,
            "a discarded pre-seed read must be settled before capture"
        );

        // Hold the parser while a live chunk arrives. The sequence must move
        // before the reader can acquire this lock, otherwise a concurrent seed
        // could install a snapshot containing the chunk and then apply it again.
        let parser_guard = parser.lock().unwrap();
        seeded.store(true, Ordering::Release);
        conn.write_all(b"POST-SEED-OUTPUT")
            .expect("write post-seed");
        let deadline = Instant::now() + Duration::from_secs(5);
        while chunk_seq.load(Ordering::Acquire) < 2 {
            assert!(
                Instant::now() < deadline,
                "reader did not fence queued chunk"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(grid_gen.load(Ordering::Relaxed), 0);
        assert_eq!(
            settled_chunk_seq.load(Ordering::Acquire),
            1,
            "a queued chunk must remain unsettled until it mutates the parser"
        );
        assert!(
            snapshot.try_lock().is_err(),
            "the reader must hold the snapshot fence while waiting to parse"
        );
        let (swap_tx, swap_rx) = std::sync::mpsc::channel();
        let swap_parser = parser.clone();
        let swap_snapshot = snapshot.clone();
        let swap_stream = stream.clone();
        let swap_cursor = app_cursor.clone();
        let swap_grid_gen = grid_gen.clone();
        let swap_chunk_seq = chunk_seq.clone();
        let swap_settled_chunk_seq = settled_chunk_seq.clone();
        let swap = std::thread::spawn(move || {
            let _snapshot = swap_snapshot.lock().expect("reader fence");
            let pipe = swap_stream.lock().expect("socket clone");
            let result = swap_seeded_parser(
                SeedSink {
                    parser: &swap_parser,
                    app_cursor: &swap_cursor,
                    grid_gen: &swap_grid_gen,
                },
                None,
                b"POST-SEED-OUTPUT\r\n",
                (40, 6),
                SeedGuard {
                    chunk: Some((&swap_chunk_seq, &swap_settled_chunk_seq, 1)),
                    pipe: pipe.as_ref(),
                },
            );
            swap_tx.send(result).expect("report seed result");
        });
        // Snapshot ownership was observed before starting the swap, so the
        // held parser cannot mask a missing reader fence.
        stop.store(true, Ordering::Relaxed);
        drop(parser_guard);
        assert_eq!(
            swap_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("seed result"),
            VtRefreshResult::Busy,
            "a snapshot must not replace the parser behind a received chunk"
        );
        swap.join().expect("snapshot exits");
        while settled_chunk_seq.load(Ordering::Acquire) < 2 {
            assert!(Instant::now() < deadline, "post-seed chunk never settled");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(grid_gen.load(Ordering::Relaxed), 1);

        let screen = {
            let p = parser.lock().unwrap();
            let s = p.screen();
            (0..6)
                .map(|r| {
                    (0..40)
                        .map(|c| match s.cell(r, c) {
                            Some(cell) if cell.has_contents() => cell.contents(),
                            _ => " ",
                        })
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            !screen.contains("PRE-SEED"),
            "pre-seed bytes were replayed into the grid (double-applied):\n{screen}"
        );
        assert!(
            screen.contains("POST-SEED-OUTPUT"),
            "post-seed bytes must still reach the grid:\n{screen}"
        );

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn reconcile_step_resizes_and_confirms_drift_before_capture_fallback() {
        // (tmux, grid, pending, grid_gen) -> decision
        let cases = [
            // Geometry and cursor agree: nothing to do, any armed drift clears.
            (
                (80, 24, 5, 3),
                (80, 24, 5, 3),
                None,
                7,
                GridReconcile::InSync,
            ),
            (
                (80, 24, 5, 3),
                (80, 24, 5, 3),
                Some(7),
                7,
                GridReconcile::InSync,
            ),
            // Geometry wins over a cursor mismatch: the reflow moves it anyway.
            (
                (80, 30, 5, 3),
                (80, 24, 9, 9),
                None,
                7,
                GridReconcile::Resize,
            ),
            (
                (81, 24, 5, 3),
                (80, 24, 5, 3),
                Some(7),
                7,
                GridReconcile::Resize,
            ),
            // First sighting of a cursor mismatch only arms; a probe that raced
            // the byte stream must not cost a reseed.
            (
                (80, 24, 5, 3),
                (80, 24, 4, 3),
                None,
                7,
                GridReconcile::ArmDrift,
            ),
            // Still mismatched but the grid took output in between, so the
            // earlier probe was a race, not drift. Re-arm at the new generation.
            (
                (80, 24, 5, 3),
                (80, 24, 4, 3),
                Some(7),
                8,
                GridReconcile::ArmDrift,
            ),
            // Same mismatch, generation unchanged: no output could explain it.
            (
                (80, 24, 5, 3),
                (80, 24, 4, 3),
                Some(7),
                7,
                GridReconcile::Reseed,
            ),
            // Row drift alone is enough (the doubled-output case shifts rows,
            // not columns).
            (
                (80, 24, 5, 6),
                (80, 24, 5, 3),
                Some(0),
                0,
                GridReconcile::Reseed,
            ),
            // A pane parked at a pending wrap: tmux reports `cursor_x ==
            // pane_width` (verified against tmux 3.6) while the seeded grid is
            // clamped to `pane_width - 1` by vt100's CUP. Reading that as drift
            // reseeds every other pass forever, since the reseed reproduces
            // the same clamped column.
            (
                (10, 5, 10, 0),
                (10, 5, 9, 0),
                None,
                7,
                GridReconcile::InSync,
            ),
            (
                (10, 5, 10, 0),
                (10, 5, 9, 0),
                Some(7),
                7,
                GridReconcile::InSync,
            ),
            // The clamp is per-pane-width, not a blanket "ignore column 9".
            (
                (80, 24, 10, 0),
                (80, 24, 9, 0),
                Some(7),
                7,
                GridReconcile::Reseed,
            ),
        ];
        for (tmux, grid, pending, gen, want) in cases {
            assert_eq!(
                reconcile_step(tmux, grid, pending, gen),
                want,
                "tmux={tmux:?} grid={grid:?} pending={pending:?} gen={gen}"
            );
        }
    }

    #[test]
    fn parse_size_cursor_rejects_short_or_non_numeric_probes() {
        // A partial parse would hand `reconcile_step` a bogus cursor, which reads
        // as drift and reseeds the grid every pass. Short and unparseable lines
        // must come back None so the reconcile pass simply skips.
        let cases = [
            ("80 24 5 3", Some((80u16, 24u16, 5u16, 3u16))),
            // tmux pads with a trailing newline.
            ("80 24 5 3\n", Some((80, 24, 5, 3))),
            // Extra trailing fields are ignored, not an error.
            ("80 24 5 3 99", Some((80, 24, 5, 3))),
            // A pane that vanished mid-probe: fewer fields than asked for.
            ("80 24 5", None),
            ("80 24", None),
            ("", None),
            // A format tmux could not resolve comes back non-numeric.
            ("80 24 5 #{cursor_y}", None),
            // Negative / overflowing values are not u16.
            ("80 24 -1 3", None),
            ("80 24 5 99999", None),
        ];
        for (raw, want) in cases {
            assert_eq!(parse_size_cursor(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn sync_output_scanner_tracks_2026_across_chunks_and_param_lists() {
        let mut sc = SyncOutputScanner::new();
        let mut out = Vec::new();
        let mut scan = |sc: &mut SyncOutputScanner, chunk: &[u8]| {
            out.clear();
            sc.feed(chunk, &mut out);
            out.clone()
        };
        assert!(scan(&mut sc, b"plain text \x1b[31m").is_empty());
        // Split at every byte boundary of the opener.
        let opener = b"\x1b[?2026h";
        for (i, _) in opener.iter().enumerate().skip(1) {
            let mut split = SyncOutputScanner::new();
            assert!(scan(&mut split, &opener[..i]).is_empty());
            assert_eq!(scan(&mut split, &opener[i..]), vec![true], "split at {i}");
        }
        assert_eq!(scan(&mut sc, b"\x1b[?2026h"), vec![true]);
        // 2026 inside a parameter list, closing.
        assert_eq!(scan(&mut sc, b"\x1b[?25;2026l"), vec![false]);
        // Other private modes are not the bracket.
        assert!(scan(&mut sc, b"\x1b[?1049h\x1b[?25l").is_empty());
        // A non-private CSI with 2026 is not the bracket either.
        assert!(scan(&mut sc, b"\x1b[2026h").is_empty());
        // Every transition in a chunk is reported, in order: one socket read
        // can carry the end of one repaint and the start of the next.
        assert_eq!(
            scan(&mut sc, b"\x1b[?2026h frame \x1b[?2026l"),
            vec![true, false]
        );
        assert_eq!(
            scan(&mut sc, b"tail \x1b[?2026l head \x1b[?2026h"),
            vec![false, true]
        );
    }

    #[test]
    fn sync_hold_plan_gives_each_bracket_its_own_lifetime() {
        // (transitions in one chunk, plan)
        for (events, want) in [
            (
                &[][..],
                SyncHoldPlan {
                    open: false,
                    restart: false,
                    close: false,
                },
            ),
            (
                &[true][..],
                SyncHoldPlan {
                    open: true,
                    restart: false,
                    close: false,
                },
            ),
            (
                &[false][..],
                SyncHoldPlan {
                    open: false,
                    restart: false,
                    close: true,
                },
            ),
            // A whole repaint in one read: hold across the apply, release after.
            (
                &[true, false][..],
                SyncHoldPlan {
                    open: true,
                    restart: false,
                    close: true,
                },
            ),
            // Back-to-back brackets: the new one must not inherit the old age.
            (
                &[false, true][..],
                SyncHoldPlan {
                    open: true,
                    restart: true,
                    close: false,
                },
            ),
            (
                &[false, true, false, true][..],
                SyncHoldPlan {
                    open: true,
                    restart: true,
                    close: false,
                },
            ),
        ] {
            assert_eq!(SyncHoldPlan::from_events(events), want, "{events:?}");
        }

        // The restart is what refreshes the timestamp: a bare re-open keeps
        // the running bracket's age (its abandon window must stay bounded),
        // while a close-then-open starts a new one.
        let signals = ViewerSignals::new();
        let stale = u64::MAX;
        signals.sync_hold_since_ms.store(stale, Ordering::Relaxed);
        SyncHoldPlan::from_events(&[true]).begin(&signals, || 100);
        assert_eq!(signals.sync_hold_since_ms.load(Ordering::Relaxed), stale);
        SyncHoldPlan::from_events(&[false, true]).begin(&signals, || 100);
        let fresh = signals.sync_hold_since_ms.load(Ordering::Relaxed);
        assert_ne!(fresh, stale, "a new bracket gets a new timestamp");
        // The restart is one store: the previous repaint's tail bytes have not
        // been applied yet, so a hold released even briefly here would let a
        // sampler cache that half-drawn grid as a whole frame.
        assert_ne!(fresh, 0, "and the hold is never dropped between them");
    }

    #[test]
    fn viewer_signals_hold_opens_and_closes() {
        let signals = ViewerSignals::new();
        assert!(!signals.hold_active_at(100));
        signals.begin_hold(100);
        assert!(signals.hold_active_at(100));
        // Re-opening does not restart the clock.
        let since = signals.sync_hold_since_ms.load(Ordering::Relaxed);
        signals.begin_hold(101);
        assert_eq!(signals.sync_hold_since_ms.load(Ordering::Relaxed), since);
        signals.end_hold();
        assert!(!signals.hold_active_at(100));
        assert!(!signals.incomplete_within(100));

        // A repaint slower than the wakeup hold stops suppressing publication
        // but must still read as incomplete, or the sampler would serve the
        // half-drawn grid instead of the last whole frame it already has.
        signals.begin_hold(100);
        let since = signals.sync_hold_since_ms.load(Ordering::Relaxed);
        for (elapsed, hold, incomplete) in [
            (0, true, true),
            (SYNC_HOLD_MAX_MS - 1, true, true),
            (SYNC_HOLD_MAX_MS, false, true),
            (SYNC_BRACKET_ABANDON_MS - 1, false, true),
            // Past this the app is stuck and its partial screen is all there is.
            (SYNC_BRACKET_ABANDON_MS, false, false),
        ] {
            let now = since + elapsed;
            assert_eq!(signals.hold_active_at(now), hold, "hold at {elapsed}ms");
            assert_eq!(
                signals.incomplete_within(now),
                incomplete,
                "incomplete at {elapsed}ms"
            );
        }
    }

    #[test]
    fn repeated_close_open_reads_cannot_freeze_the_view() {
        // A full-screen agent repainting continuously delivers
        // `tail(A) close(A) open(B) head(B)` in one socket read, over and over.
        // Each read restarts the bracket hold, and none of them ever ends one:
        // if that also refreshed the incomplete run, the sampler would serve
        // its last complete frame forever and the view would freeze. The run is
        // therefore stamped once and left alone, so the abandon window still
        // expires and publication resumes (torn at worst, never frozen).
        let signals = ViewerSignals::new();
        signals.begin_hold(100);
        let run_started = signals.incomplete_since_ms.load(Ordering::Relaxed);
        let mut bracket = signals.sync_hold_since_ms.load(Ordering::Relaxed);
        for read in 1..=50 {
            SyncHoldPlan::from_events(&[false, true]).begin(&signals, || 100 + read);
            let next = signals.sync_hold_since_ms.load(Ordering::Relaxed);
            assert!(next >= bracket, "read {read}: bracket hold moves forward");
            bracket = next;
            assert_eq!(
                signals.incomplete_since_ms.load(Ordering::Relaxed),
                run_started,
                "read {read}: an unsampled close does not extend the abandon window"
            );
        }
        assert!(
            !signals.incomplete_within(run_started + SYNC_BRACKET_ABANDON_MS),
            "the run still expires, so frames publish again"
        );

        // A read that ends outside a bracket is a frame the viewers can sample:
        // it ends the run, and the next repaint gets a whole fresh hold.
        SyncHoldPlan::from_events(&[false]).end(&signals);
        assert_eq!(signals.incomplete_since_ms.load(Ordering::Relaxed), 0);
        assert!(!signals.incomplete_within(100));
        signals.begin_hold(100);
        assert!(signals.incomplete_within(100));
        assert!(signals.hold_active_at(100));
    }

    #[test]
    fn a_restart_over_a_settled_grid_starts_the_incomplete_run() {
        // One read can open a bracket, close it and open the next over a grid
        // that was not mid-repaint when the read arrived. That still takes the
        // restart path, and it still leaves the second repaint half applied, so
        // it has to START the run rather than only move the bracket: with no
        // run the grid reads as publishable and the tear goes out.
        let signals = ViewerSignals::new();
        assert_eq!(signals.incomplete_since_ms.load(Ordering::Relaxed), 0);
        let plan = SyncHoldPlan::from_events(&[true, false, true]);
        assert!(plan.restart, "the last opener follows a close");
        assert!(!plan.close, "and the read ends inside the new bracket");
        plan.begin(&signals, || 100);
        assert!(
            signals.incomplete_within(100),
            "the half-applied repaint is held"
        );
        assert!(signals.hold_active_at(100));
        assert_ne!(signals.incomplete_since_ms.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reader_holds_viewer_wakeups_inside_a_synchronized_output_bracket() {
        use std::io::Write;

        // A full-screen agent brackets each repaint in DEC 2026. The grid
        // keeps parsing (generation bumps) but viewers must not wake until
        // the bracket closes, or they would sample a half-drawn frame.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let grid_gen = Arc::new(AtomicU64::new(0));
        let signals = Arc::new(ViewerSignals::new());
        let wakeup: ChangeWakeup = Arc::new((Mutex::new(0u64), Condvar::new()));
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: Arc::new(Mutex::new(new_parser(24, 80, 0))),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(true)),
            snapshot: Arc::new(Mutex::new(())),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(Some(wakeup.clone()))),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: Arc::new(AtomicU64::new(0)),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: grid_gen.clone(),
            signals: signals.clone(),
        };
        let rx = signals.changed_tx.subscribe();
        let parser = ctx.parser.clone();
        let settled = ctx.settled_chunk_seq.clone();
        let reader = std::thread::spawn(move || run_reader(listener, ctx, || 100));
        let mut conn = UnixStream::connect(&sock).expect("connect");

        conn.write_all(b"\x1b[?2026h\x1b[2J\x1b[HPART-A")
            .expect("write");
        let deadline = Instant::now() + Duration::from_secs(5);
        while settled.load(Ordering::Acquire) < 1 {
            assert!(Instant::now() < deadline, "reader never parsed the chunk");
            std::thread::sleep(Duration::from_millis(2));
        }
        // Settlement precedes notification; the parser lock closes that window.
        drop(parser.lock().unwrap());
        assert!(
            signals.hold_active_at(100),
            "bracket opened: hold must be active"
        );
        assert!(
            !rx.has_changed().unwrap(),
            "no viewer wake inside the bracket"
        );
        assert_eq!(
            *wakeup.0.lock().unwrap(),
            0,
            "no poller wake inside the bracket"
        );

        conn.write_all(b"\x1b[5;1HPART-B\x1b[?2026l")
            .expect("write");
        while settled.load(Ordering::Acquire) < 2 {
            assert!(Instant::now() < deadline, "reader never parsed the close");
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(parser.lock().unwrap());
        assert!(
            !signals.hold_active_at(100),
            "bracket closed: hold released"
        );
        assert!(
            rx.has_changed().unwrap(),
            "viewers wake when the frame completes"
        );
        assert_eq!(*wakeup.0.lock().unwrap(), 1);

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn reader_releases_a_bracket_closed_before_the_grid_is_seeded() {
        use std::io::Write;

        // Reads that arrive before the seed are discarded: the snapshot taken
        // later already contains them. A bracket opened and closed inside that
        // window must still end, or its timestamp survives into the seeded
        // grid and the next repaint is born already past its abandon window.
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let settled = Arc::new(AtomicU64::new(0));
        let signals = Arc::new(ViewerSignals::new());
        let ctx = ReaderCtx {
            snapshot_contended: None,
            parser: Arc::new(Mutex::new(new_parser(24, 80, 0))),
            stop: stop.clone(),
            seeded: Arc::new(AtomicBool::new(false)),
            stream: Arc::new(Mutex::new(None)),
            app_cursor: Arc::new(AtomicBool::new(false)),
            snapshot: Arc::new(Mutex::new(())),
            lifecycle: Arc::new(AtomicU8::new(VtLifecycle::Starting as u8)),
            wakeup: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            chunk_seq: Arc::new(AtomicU64::new(0)),
            settled_chunk_seq: settled.clone(),
            last_chunk_ms: Arc::new(AtomicU64::new(0)),
            prev_gap_ms: Arc::new(AtomicU64::new(u64::MAX)),
            grid_gen: Arc::new(AtomicU64::new(0)),
            signals: signals.clone(),
        };
        let reader = std::thread::spawn(move || run_reader(listener, ctx, || 100));
        let mut conn = UnixStream::connect(&sock).expect("connect");
        let deadline = Instant::now() + Duration::from_secs(5);
        let await_chunk = |seq: u64| {
            while settled.load(Ordering::Acquire) < seq {
                assert!(
                    Instant::now() < deadline,
                    "reader never consumed chunk {seq}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        conn.write_all(b"\x1b[?2026h\x1b[2JPART-A").expect("write");
        await_chunk(1);
        assert!(signals.hold_active_at(100), "pre-seed opener still holds");

        conn.write_all(b"PART-B\x1b[?2026l").expect("write");
        await_chunk(2);
        assert!(
            !signals.hold_active_at(100),
            "pre-seed close releases the hold"
        );
        assert!(!signals.incomplete_within(100));

        stop.store(true, Ordering::Relaxed);
        drop(conn);
        let _ = reader.join();
    }

    #[test]
    fn sample_serves_last_complete_frame_while_bracket_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel("aoe-vt-hold-test", dir.path());
        ch.parser.lock().unwrap().process(b"before");
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let first = ch.sample_with_clock(4, &deadline, || 100).content;
        assert!(first.contains("before"));

        // Output lands inside a bracket: the sample must not follow it yet.
        ch.signals.begin_hold(100);
        ch.parser.lock().unwrap().process(b"\r\x1b[Kafter");
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);
        let held = ch.sample_with_clock(4, &deadline, || 100).content;
        assert_eq!(
            held, first,
            "mid-bracket sample serves the last complete frame"
        );

        ch.signals.end_hold();
        let fresh = ch.sample_with_clock(4, &deadline, || 100).content;
        assert!(
            fresh.contains("after"),
            "closing the bracket publishes the new frame"
        );
        assert!(!fresh.contains("before"));
    }

    #[test]
    fn a_resize_holds_every_viewer_off_the_grid_until_the_parser_catches_up() {
        // The expectation is declared before tmux resizes, so there is no
        // window where the pane has moved and the parser's old layout is still
        // publishable, and it lives on the shared channel: a viewer that did
        // not drive the resize renders the same stale cells if it does not see
        // it. Only reaching the geometry clears it, whichever path gets there.
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel("aoe-vt-resync-test", dir.path());
        assert!(!ch.grid_resync_pending(), "a settled grid owes nothing");

        ch.expect_grid_size(40, 10);
        assert!(ch.grid_resync_pending());
        assert_eq!(ch.pending_resync_target(), Some((40, 10)));

        // A reseed that comes back Busy or Failed leaves the stored geometry
        // alone, so the expectation stands and the viewers stay on snapshots.
        assert!(ch.grid_resync_pending());

        // Committing the geometry is what clears it.
        ch.cols.store(40, Ordering::Relaxed);
        ch.rows.store(10, Ordering::Relaxed);
        assert_eq!(ch.pending_resync_target(), None);
        assert!(!ch.grid_resync_pending());

        // A resize that turned out not to be ours withdraws its own
        // expectation, and only its own: another viewer's newer one stands.
        ch.begin_resize(80, 24).abandon();
        assert!(!ch.grid_resync_pending());
        let mine = ch.begin_resize(80, 24);
        let theirs = ch.begin_resize(100, 30);
        mine.abandon();
        assert_eq!(
            ch.pending_resync_target(),
            Some((100, 30)),
            "a superseded expectation must not clear the live one"
        );
        drop(theirs);

        // Same again with both viewers asking for the SAME geometry (#3817).
        // An ownership handover is exactly that shape, and the geometry cannot
        // tell the two declarations apart: the loser's withdrawal must not take
        // the winner's still-pending resize with it.
        let mine = ch.begin_resize(100, 30);
        let theirs = ch.begin_resize(100, 30);
        mine.abandon();
        assert_eq!(
            ch.pending_resync_target(),
            Some((100, 30)),
            "an identical declaration is still someone else's"
        );
        drop(theirs);
        assert!(
            ch.grid_resync_pending(),
            "and it outlives the resize window"
        );

        // The mirror of it: naming the declaration protects a NEWER one, which
        // has replaced this token, but not an older resize still running behind
        // it. Both viewers declare before either learns who owns the pane size,
        // so the one that declared second is as likely to be the one that turns
        // out not to own it.
        ch.cols.store(100, Ordering::Relaxed);
        ch.rows.store(30, Ordering::Relaxed);
        let owner = ch.begin_resize(132, 43);
        let follower = ch.begin_resize(132, 43);
        follower.abandon();
        assert_eq!(
            ch.pending_resync_target(),
            Some((132, 43)),
            "a live resize still owes its geometry after a later one withdraws"
        );
        drop(owner);
        ch.cols.store(40, Ordering::Relaxed);
        ch.rows.store(10, Ordering::Relaxed);
        ch.expect_grid_size(100, 30);

        // tmux is the authority on whether the grid is behind, and reconcile
        // hands its answer here. A pane that already matches the grid owes
        // nothing: this expectation described a resize tmux refused or clamped,
        // and honoring it would strand every viewer on capture-pane over a
        // geometry that is never coming. Note this resolves the request without
        // a reseed ever succeeding, so no failing retry can extend it.
        let grid = (
            ch.cols.load(Ordering::Relaxed),
            ch.rows.load(Ordering::Relaxed),
        );
        ch.observe_pane_geometry(grid, ch.resize_observation());
        assert!(!ch.grid_resync_pending(), "an unmet request is dropped");

        // With nothing outstanding, a probe opens no gate of its own: ordinary
        // drift is the reseed's job, not this one's.
        ch.observe_pane_geometry((132, 43), ch.resize_observation());
        assert!(!ch.grid_resync_pending(), "reconcile opens no expectation");

        // A pane that disagrees while one IS outstanding is a real divergence:
        // it is re-aimed at tmux's own geometry and holds for as long as the
        // reseed takes, however many attempts that is.
        drop(ch.begin_resize(1, 1));
        ch.observe_pane_geometry((132, 43), ch.resize_observation());
        assert_eq!(ch.pending_resync_target(), Some((132, 43)));
        for _ in 0..10 {
            // Every failed reseed re-declares the same target; none of them
            // may quietly retire it while the pane still disagrees.
            ch.expect_grid_size(132, 43);
            assert!(ch.grid_resync_pending(), "a live divergence stays gated");
        }
        ch.cols.store(132, Ordering::Relaxed);
        ch.rows.store(43, Ordering::Relaxed);
        assert!(!ch.grid_resync_pending(), "landing the reseed ends it");
    }

    #[test]
    fn a_geometry_probe_that_straddles_a_resize_cannot_retire_it() {
        // Two viewers. The owner declares a resize, a follower reads the pane
        // before tmux applies it, and the resize then lands while the reseed
        // comes back Busy. The follower's probe now says the pane matches the
        // grid, which was true when it was taken and is not any more: retiring
        // the expectation on it would put the follower straight back on a grid
        // laid out for the size the pane just left, with no settle window of
        // its own and a second to wait before it could look again.
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel("aoe-vt-resize-race", dir.path());
        let settled = (
            ch.cols.load(Ordering::Relaxed),
            ch.rows.load(Ordering::Relaxed),
        );

        // Owner: resize to 100x30 declared, tmux has not applied it yet.
        let in_flight = ch.begin_resize(100, 30);
        // Follower: probe starts here and reads the pane's pre-resize size.
        let probe = ch.resize_observation();
        // Owner: tmux applies the resize, the reseed fails, the window closes.
        drop(in_flight);

        ch.observe_pane_geometry(settled, probe);
        assert_eq!(
            ch.pending_resync_target(),
            Some((100, 30)),
            "a probe that straddled the resize must not retire it"
        );

        // A probe taken wholly inside the window is no better.
        let in_flight = ch.begin_resize(100, 30);
        let probe = ch.resize_observation();
        ch.observe_pane_geometry(settled, probe);
        assert!(ch.grid_resync_pending(), "nor one taken mid-resize");
        drop(in_flight);

        // Nor one taken while TWO viewers are resizing (#3817). An ownership
        // handover leaves the old caller's declaration open while the new
        // owner opens its own, and counting resizes by parity reads that pair
        // as quiescent: the follower would retire an expectation with both
        // resizes still running and go straight back to the old layout.
        let old_owner = ch.begin_resize(100, 30);
        let new_owner = ch.begin_resize(100, 30);
        let probe = ch.resize_observation();
        ch.observe_pane_geometry(settled, probe);
        assert!(
            ch.grid_resync_pending(),
            "overlapping resizes must not read as none in flight"
        );
        // The new owner's resize lands, its reseed comes back Busy, and the old
        // caller then loses the ownership check and withdraws. Both resize
        // windows are closed now, but the grid is still laid out for the size
        // the pane left, so every follower stays gated: the withdrawal names
        // the old caller's own declaration, not the identical live one.
        drop(new_owner);
        old_owner.abandon();
        let probe = ch.resize_observation();
        ch.observe_pane_geometry((100, 30), probe);
        assert_eq!(
            ch.pending_resync_target(),
            Some((100, 30)),
            "a follower stays gated while the reseed still owes the geometry"
        );
        // The retry lands and the gate opens for every viewer.
        ch.cols.store(100, Ordering::Relaxed);
        ch.rows.store(30, Ordering::Relaxed);
        assert!(
            !ch.grid_resync_pending(),
            "a landed reseed resumes the grid"
        );

        // A probe with no resize anywhere near it is the case that may retire
        // an expectation, and still does.
        ch.expect_grid_size(80, 24);
        let probe = ch.resize_observation();
        ch.observe_pane_geometry((100, 30), probe);
        assert!(
            !ch.grid_resync_pending(),
            "a quiescent probe still resolves a request the pane never took"
        );
    }

    #[test]
    fn sample_reports_a_mid_bracket_cache_miss_as_incomplete() {
        // The single-entry cache serves the last complete frame only for the
        // window it was assembled for. A second viewer at a different window
        // misses it and can only serialize the grid, which mid-bracket is half
        // drawn: that payload must carry its own "do not publish", because the
        // caller's later hold check can see an expired hold or a closed
        // bracket and would publish the tear.
        let dir = tempfile::tempdir().expect("tempdir");
        let (ch, _alive) = dummy_channel("aoe-vt-partial-test", dir.path());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        ch.parser.lock().unwrap().process(b"whole");
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);
        let cached = ch.sample_with_clock(4, &deadline, || 100);
        assert!(cached.content.contains("whole"));
        assert!(!cached.incomplete);

        // A repaint opens a bracket and only its first half has been applied.
        ch.signals.begin_hold(100);
        ch.parser.lock().unwrap().process(b"\r\x1b[Kpart");
        ch.grid_gen.fetch_add(1, Ordering::Relaxed);

        let hit = ch.sample_with_clock(4, &deadline, || 100);
        assert_eq!(hit.content, cached.content, "cache hit stays whole");
        assert!(!hit.incomplete);

        let miss = ch.sample_with_clock(3, &deadline, || 100);
        assert!(miss.content.contains("part"), "cache miss reassembles");
        assert!(miss.incomplete, "a mid-bracket assembly is not publishable");

        // The bracket closing after the sample does not make that payload
        // publishable: completeness travels with it.
        ch.signals.end_hold();
        assert!(miss.incomplete);

        let after = ch.sample_with_clock(3, &deadline, || 100);
        assert!(!after.incomplete, "a closed bracket publishes again");
        assert!(after.content.contains("part"));
    }
}
