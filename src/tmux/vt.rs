//! Shared in-process VT channel.
//!
//! A `tmux pipe-pane` stream feeds a pane's raw output into an in-process
//! [`vt100::Parser`] (alt-screen buffer, cursor, mouse and DEC modes).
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
use crate::tmux::session::{OwnerClaim, VtPipeScope};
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

pub fn run_pipe(socket: &str) -> std::io::Result<()> {
    run_pipe_from(libc::STDIN_FILENO, socket)
}

/// Returns as soon as the reader closes the socket, even with the pane idle;
/// tmux then clears the pipe because this process exits.
fn run_pipe_from(stdin_fd: std::os::fd::RawFd, socket: &str) -> std::io::Result<()> {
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
        pump_pane_output(stdin_fd, &sock_w, ctl);
        _ = sock_w.shutdown(std::net::Shutdown::Write);
    });

    _ = std::io::copy(&mut &sock_r, &mut std::io::sink());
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
fn pump_pane_output(stdin_fd: std::os::fd::RawFd, sock_w: &UnixStream, ctl: Option<UnixStream>) {
    pump_pane_output_with_hook(stdin_fd, sock_w, ctl, &mut || {});
}

fn pump_pane_output_with_hook<F: FnMut()>(
    stdin_fd: std::os::fd::RawFd,
    mut sock_w: &UnixStream,
    mut ctl: Option<UnixStream>,
    after_read: &mut F,
) {
    use std::io::Write;
    let mut buf = [0u8; 8192];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ctl.as_ref().map_or(-1, AsRawFd::as_raw_fd),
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
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let Some(mut control) = ctl.as_ref() else {
                continue;
            };
            match read_drain_frame(control) {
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
                    if ack
                        && control
                            .write_all(&drain_frame(DRAIN_ACK, generation))
                            .is_err()
                    {
                        ctl = None;
                    }
                }
                Ok(_) | Err(_) => ctl = None,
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
    #[cfg(any(test, debug_assertions))]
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
    #[cfg(any(test, debug_assertions))]
    let fixed_now = control.next_now.take();
    #[cfg(any(test, debug_assertions))]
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
pub const SCROLLBACK_LINES: usize = 2000;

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

/// DECCKM from the live grid only if it represents the same pane as guarded input.
pub fn cursor_mode_for_pane(
    session: &str,
    pane: &crate::session::LegacyToolObservation,
) -> Option<bool> {
    lookup(session)
        .filter(|channel| channel.is_alive() && channel.matches_input_pane(pane))
        .map(|channel| channel.app_cursor.load(Ordering::Relaxed))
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
pub enum VtUnavailable {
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
/// modes, cursor, and hide flag come from `capture_seed_snapshot` and are
/// woven into the byte stream by `assemble_seed_stream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VtRefreshResult {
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
    _ = cache.set(supported);
    supported
}

pub(super) fn parse_tmux_pipe_support(version: &str) -> Option<bool> {
    parse_tmux_version(version).map(|v| v >= (3, 4))
}

pub(super) fn parse_tmux_version(version: &str) -> Option<(u32, u32)> {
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
                _ = contended.send(());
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
    _ = UnixStream::connect(sock_path);
}

/// Pump the forwarder's output into the grid until it closes or we stop.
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
    // The seed fence inspects the data socket queue through this descriptor.
    if let Ok(w) = conn.try_clone() {
        *ctx.stream.lock().unwrap() = Some(w);
    }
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
    VtLifecycle::fail(&ctx.lifecycle);
    // Wake parked viewers so they observe the death promptly
    // instead of waiting out their heartbeat sleep.
    ctx.signals.end_hold();
    ctx.notify_viewers();
}

/// By id when known: a rename changes the session name, not its id.
fn release_session(
    receipt: Option<&crate::session::LegacyToolObservation>,
    name: &str,
) -> crate::tmux::Session {
    crate::tmux::Session::from_name(receipt.map_or(name, |r| &r.identity.session_id))
}

/// One shared vt100 grid fed by a `pipe-pane` output stream.
pub struct VtChannel {
    /// tmux session name; the registry key.
    name: String,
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
pub struct VtSample {
    pub content: String,
    pub cursor: Option<PaneCursor>,
    /// Rows of `content` that soft-wrap onto the next row, ascending.
    pub wrapped: Vec<u32>,
    /// True when `content` was serialized from a grid inside an unclosed
    /// synchronized-output bracket, i.e. a half-drawn frame. Decided under the
    /// same parser lock that assembled `content`, so a caller's publish
    /// decision describes the state the payload came from; a later
    /// [`VtChannel::sync_hold_active`] call can see an expired hold or an
    /// entirely different bracket.
    pub incomplete: bool,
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
pub struct ResizeInFlight<'a> {
    channel: &'a VtChannel,
    /// The declaration this resize opened, so a withdrawal names that one and
    /// not whatever has since replaced it.
    token: u64,
    withdrawn: bool,
}

impl ResizeInFlight<'_> {
    /// The resize never ran (this caller turned out not to own the pane size):
    /// withdraw its expectation, unless a newer declaration has replaced it or
    /// another resize is still in flight behind it (see `ResizeState::finish`
    /// for why both). Marks rather than acts, so closing the window and
    /// withdrawing the declaration are the one locked step below.
    pub fn abandon(mut self) {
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
pub struct VtRowsSample {
    pub rows: Vec<String>,
    pub cursor: PaneCursor,
    pub incomplete: bool,
}

impl VtChannel {
    pub fn pane_id(&self) -> &str {
        &self.target
    }

    /// The shared channel for `session`, arming one if none is live. `Err` when
    /// tmux is too old, another process owns the pipe, or any step fails; callers
    /// then use capture/send-keys.
    #[cfg(test)]
    pub fn acquire(session: &str) -> Option<Arc<VtChannel>> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        Self::acquire_with_deadline(session, &deadline).ok()
    }

    pub fn acquire_with_deadline(
        session: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Arc<VtChannel>, VtUnavailable> {
        // A dead entry (the session was recreated) must not be reused.
        if let Some(ch) = lookup(session) {
            match ch.matches_live_pane(deadline) {
                Ok(true) => return Ok(ch),
                Ok(false) => {}
                Err(_) => return Err(VtUnavailable::Other),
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
                match ch.matches_live_pane(deadline) {
                    Ok(true) => Ok(ch),
                    Ok(false) => {
                        ch.shutdown_with_deadline(deadline);
                        Self::arm_and_register(session, deadline)
                    }
                    Err(_) => Err(VtUnavailable::Other),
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

    fn matches_live_pane(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> anyhow::Result<bool> {
        if self.lifecycle() != VtLifecycle::Live {
            return Ok(false);
        }
        let Some(physical) = &self.physical else {
            return Ok(true);
        };
        match crate::tmux::utils::observe_input_pane(&self.name, &self.target, deadline) {
            Ok(observed) => Ok(&observed == physical),
            Err(error) if error.is::<crate::tmux::InputTargetChanged>() => Ok(false),
            Err(error) => Err(error),
        }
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
        if let Err(error) = std::fs::remove_dir_all(&sock_dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                session.release_vt_owner_with_deadline(&owner, deadline);
                return Err(VtUnavailable::Other);
            }
        }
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
            _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return Err(VtUnavailable::Other);
        };
        let Some(exe) = std::env::current_exe().ok() else {
            _ = std::fs::remove_dir_all(&sock_dir);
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
        // The grid needs the pipe, so it replaces any existing pipe-pane. Release closes
        // it only when the recorded pid matches, so the replaced pipe is not restored.
        // The observer can poll instead, so it refuses to arm over one.
        let armed = session.arm_vt_pipe_if_owner_with_deadline(
            &owner,
            &target,
            "-O",
            &pipe_cmd,
            VtPipeScope::Grid,
            deadline,
        );
        if !armed {
            tracing::warn!(%target, "vt: tmux pipe-pane failed; falling back to capture");
            stop_and_wake_reader(&stop, &sock_path);
            // Free the owner lock we claimed above so another process can arm
            // right away instead of waiting out the TTL on our failed attempt.
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            _ = reader.join();
            _ = std::fs::remove_dir_all(&sock_dir);
            return Err(VtUnavailable::Other);
        }
        let control_stop = stop.clone();
        let control_drain = drain.clone();
        std::thread::spawn(move || {
            run_drain_listener(control_listener, control_stop, control_drain)
        });

        // Publish only after the data and drain sockets both connect.
        let connect_deadline = (Instant::now() + Duration::from_millis(500)).min(deadline.deadline);
        while VtLifecycle::load(&lifecycle) != VtLifecycle::Live
            || drain.lock().unwrap().stream.is_none()
        {
            if Instant::now() >= connect_deadline {
                tracing::warn!(%target, "vt: forwarder did not connect; falling back to capture");
                stop_and_wake_reader(&stop, &sock_path);
                _ = UnixStream::connect(&control_path);
                session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
                _ = reader.join();
                _ = std::fs::remove_dir_all(&sock_dir);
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
            _ = UnixStream::connect(&control_path);
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            _ = reader.join();
            _ = std::fs::remove_dir_all(&sock_dir);
            return Err(VtUnavailable::Other);
        }
        tracing::info!(
            %target,
            cols,
            rows,
            pid = std::process::id(),
            "vt output channel armed"
        );

        Ok(Self {
            name: name.to_string(),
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
    pub fn refresh_authoritatively(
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
    pub fn sample_with_deadline(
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
    /// Unlike `sample` this never reaches into scrollback: a
    /// composite shows the live window only, since panes have independent
    /// histories with no coherent way to stack them.
    ///
    /// `want_cols` / `want_rows` come from tmux's view of the pane, which can
    /// briefly disagree with the grid mid-resize. Padding and truncating to the
    /// requested rectangle keeps that frame merely stale instead of shifting
    /// every pane to its right.
    pub fn sample_rows_padded_with_deadline(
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
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.signals.changed_tx.subscribe()
    }

    /// Start a clipboard consumer at the current sequence, skipping writes
    /// that predate it (a newly opened viewer must not replay an old copy).
    pub fn clipboard_sequence(&self) -> u64 {
        self.signals.clipboard_seq.load(Ordering::Acquire)
    }

    /// The latest OSC 52 write after `seen`, advancing only this consumer's
    /// cursor. Non-consuming, unlike [`Self::take_clipboard`], so every viewer
    /// observes the event.
    pub fn clipboard_after(&self, seen: &mut u64) -> Option<String> {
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
    pub fn set_grid_size_with_deadline(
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
    pub fn begin_resize(&self, cols: u16, rows: u16) -> ResizeInFlight<'_> {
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
    pub fn grid_resync_pending(&self) -> bool {
        self.pending_resync_target().is_some()
    }

    /// The geometry still owed, for a caller that wants to drive the reseed
    /// rather than wait for the periodic reconcile.
    pub fn pending_resync_target(&self) -> Option<(u16, u16)> {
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
    pub fn reconcile_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        self.reconcile_grid(deadline);
    }

    /// Time since this channel armed (and seeded from `capture-pane`).
    pub fn seed_age(&self) -> Duration {
        self.armed_at.elapsed()
    }

    /// Moves with every chunk of pane output, inside a synchronized-output bracket too.
    pub fn output_generation(&self) -> u64 {
        self.grid_gen.load(Ordering::Relaxed)
    }

    /// Whether the pane is inside a synchronized-output bracket, i.e. the grid
    /// currently holds a frame the app has not finished drawing.
    pub fn sync_hold_active(&self) -> bool {
        self.signals.hold_active()
    }

    /// Whether the forwarder is connected and the reader loop is running. A
    /// channel that never connected, or whose pipe has since closed, reports
    /// `false` so input and capture fall back to the legacy tmux path instead
    /// of writing into a dead socket or sampling a frozen grid.
    pub fn is_alive(&self) -> bool {
        self.lifecycle() == VtLifecycle::Live
    }

    pub(crate) fn lifecycle(&self) -> VtLifecycle {
        VtLifecycle::load(&self.lifecycle)
    }
    #[cfg(debug_assertions)]
    pub fn e2e_owner(&self) -> &str {
        &self.owner_id
    }

    /// Take the newest OSC 52 clipboard write the pane has emitted since the
    /// last call, if any. Consuming and single-slot (a newer copy overwrites
    /// an unconsumed older one), so exactly one consumer should drain it: the
    /// TUI capture worker, which forwards it to the host clipboard. Queries
    /// and empty writes are filtered out at the scanner, so a taken value is
    /// always non-empty text.
    pub fn take_clipboard(&self) -> Option<String> {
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
    pub fn set_change_wakeup(&self, wakeup: ChangeWakeup) {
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
    pub fn chunk_timing(&self) -> Option<(u64, u64)> {
        if self.chunk_seq.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let since_last = chunk_now_ms().saturating_sub(self.last_chunk_ms.load(Ordering::Relaxed));
        Some((since_last, self.prev_gap_ms.load(Ordering::Relaxed)))
    }

    pub fn input_receipt(&self) -> Option<&crate::session::LegacyToolObservation> {
        self.physical.as_ref()
    }

    pub fn matches_input_pane(&self, physical: &crate::session::LegacyToolObservation) -> bool {
        self.physical.as_ref() == Some(physical)
    }

    pub fn shutdown_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        release_session(self.physical.as_ref(), &self.name).release_vt_pipe_owner_with_deadline(
            &self.owner_id,
            &self.target,
            deadline,
        );
        _ = UnixStream::connect(&self.sock_path);
        _ = UnixStream::connect(self.sock_dir.join("c.sock"));
        if let Some(reader) = self.reader.lock().unwrap().take() {
            _ = reader.join();
        }
        // The reader's end is closed; drop ours so the forwarder sees EOF.
        *self.stream.lock().unwrap() = None;
        self.drain.lock().unwrap().stream = None;
        _ = std::fs::remove_dir_all(&self.sock_dir);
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
pub struct Osc52Channel {
    name: String,
    receipt: Option<crate::session::LegacyToolObservation>,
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
    pub fn acquire(
        name: &str,
        receipt: Option<&crate::session::LegacyToolObservation>,
    ) -> Option<Arc<Self>> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        Self::acquire_for_pane(name, receipt, &deadline)
    }

    pub fn acquire_with_deadline(
        name: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<Arc<Self>> {
        Self::acquire_for_pane(name, None, deadline)
    }

    fn acquire_for_pane(
        name: &str,
        receipt: Option<&crate::session::LegacyToolObservation>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<Arc<Self>> {
        let matches = |channel: &Self| {
            receipt.is_none_or(|receipt| channel.receipt.as_ref() == Some(receipt))
        };
        if let Some(channel) = lookup_osc52(name).filter(|channel| channel.is_alive()) {
            return matches(&channel).then_some(channel);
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
                matches(&channel).then_some(channel)
            } else {
                Self::arm(name, receipt, deadline).map(|channel| {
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

    fn arm(
        name: &str,
        receipt: Option<&crate::session::LegacyToolObservation>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<Self> {
        if !tmux_supports_pipe_pane_io(deadline) {
            return None;
        }
        let target = match receipt {
            Some(receipt) => receipt.identity.pane_id.clone(),
            None => super::utils::first_pane_id_with_deadline(name, deadline)?,
        };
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
            _ = std::fs::remove_dir_all(&sock_dir);
            session.release_vt_owner_with_deadline(&owner, deadline);
            return None;
        };
        let Some(exe) = std::env::current_exe().ok() else {
            _ = std::fs::remove_dir_all(&sock_dir);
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
        let scope = receipt.map_or(VtPipeScope::Unpiped, VtPipeScope::Bound);
        let armed = session
            .arm_vt_pipe_if_owner_with_deadline(&owner, &target, "-O", &pipe_cmd, scope, deadline);
        if !armed {
            stop.store(true, Ordering::Relaxed);
            session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
            _ = UnixStream::connect(&sock_path);
            _ = reader.join();
            _ = std::fs::remove_dir_all(&sock_dir);
            return None;
        }
        let connect_deadline = (Instant::now() + Duration::from_millis(500)).min(deadline.deadline);
        while !alive.load(Ordering::Relaxed) {
            if Instant::now() >= connect_deadline {
                stop.store(true, Ordering::Relaxed);
                session.release_vt_pipe_owner_with_deadline(&owner, &target, deadline);
                _ = UnixStream::connect(&sock_path);
                _ = reader.join();
                _ = std::fs::remove_dir_all(&sock_dir);
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Some(Self {
            name: name.to_string(),
            receipt: receipt.cloned(),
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

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// The pane this observer's pipe is armed on.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// A per-viewer receiver that changes on every pane write and when the
    /// observer dies (then [`Self::is_alive`] is false).
    pub fn subscribe_output(&self) -> tokio::sync::watch::Receiver<u64> {
        self.output.subscribe()
    }

    /// Start a new consumer at the current event sequence. This intentionally
    /// skips a value emitted before the consumer began observing, mirroring the
    /// old per-WebSocket watch receiver's `borrow_and_update` baseline.
    pub fn clipboard_sequence(&self) -> u64 {
        self.clipboard_seq.load(Ordering::Acquire)
    }

    /// Return the latest clipboard write after `seen`, advancing only this
    /// consumer's cursor. Unlike a destructive slot read, every WebSocket can
    /// mark an event seen while only its size owner forwards it.
    pub fn clipboard_after(&self, seen: &mut u64) -> Option<String> {
        osc52_clipboard_after(&self.clipboard, &self.clipboard_seq, seen)
    }

    /// Keep the exclusive pipe owner lease alive while the terminal snapshot
    /// worker still observes this pane.
    pub fn refresh_owner_heartbeat(&self) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.refresh_owner_heartbeat_with_deadline(&deadline);
    }

    pub fn refresh_owner_heartbeat_with_deadline(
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
    pub fn shutdown_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        let session = release_session(self.receipt.as_ref(), &self.name);
        session.release_vt_pipe_owner_with_deadline(&self.owner_id, &self.target, deadline);
        _ = UnixStream::connect(&self.sock_path);
        if let Some(reader) = self.reader.lock().unwrap().take() {
            _ = reader.join();
        }
        _ = std::fs::remove_dir_all(&self.sock_dir);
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
    // Shutdown joins the observer even when the connected pane is idle.
    if let Err(error) = conn.set_read_timeout(Some(Duration::from_millis(200))) {
        tracing::warn!(%error, "vt: cannot bound the OSC 52 observer's idle read");
        return;
    }
    alive.store(true, Ordering::Relaxed);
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

/// Test double for a channel that never armed a pipe.
#[cfg(any(test, debug_assertions))]
fn dummy_output_channel(name: &str, dir: &std::path::Path) -> (Arc<VtChannel>, Arc<AtomicU8>) {
    let lifecycle = Arc::new(AtomicU8::new(VtLifecycle::Starting as u8));
    let ch = Arc::new(VtChannel {
        name: name.to_string(),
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

/// Publish a test grid with the same physical receipt as a real pipe.
#[cfg(any(test, debug_assertions))]
pub fn register_live_for_test(
    name: &str,
    dir: &std::path::Path,
    app_cursor: bool,
) -> Arc<VtChannel> {
    let (mut channel, lifecycle) = dummy_output_channel(name, dir);
    let (receipt, _, _) =
        crate::tmux::utils::observe_pane(name, &crate::tmux::TmuxCommandDeadline::new())
            .expect("observe the test pipe's pane")
            .expect("the test pipe has a pane");
    let fixture = Arc::get_mut(&mut channel).unwrap();
    fixture.target.clone_from(&receipt.identity.pane_id);
    fixture.server_pid = receipt.server.pid.to_string();
    fixture.physical = Some(receipt);
    channel.app_cursor.store(app_cursor, Ordering::Relaxed);
    VtLifecycle::Live.store(&lifecycle);
    REGISTRY
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::downgrade(&channel));
    channel
}

/// [`register_live_for_test`] holding `target`, as a channel armed on that pane would.
#[cfg(any(test, debug_assertions))]
pub fn register_live_target_for_test(
    name: &str,
    dir: &std::path::Path,
    target: &str,
) -> Arc<VtChannel> {
    let (mut channel, lifecycle) = dummy_output_channel(name, dir);
    Arc::get_mut(&mut channel).expect("fresh channel").target = target.to_string();
    VtLifecycle::Live.store(&lifecycle);
    REGISTRY
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::downgrade(&channel));
    channel
}

#[cfg(any(test, debug_assertions))]
pub struct HeldVtDrain {
    drain: Arc<Mutex<DrainControl>>,
    original: Option<DrainControl>,
    peer: UnixStream,
    probes: std::sync::mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

#[cfg(any(test, debug_assertions))]
impl HeldVtDrain {
    pub fn observed_probe(&mut self) -> bool {
        self.probes.recv_timeout(Duration::from_secs(5)).is_ok()
    }

    pub fn acknowledge_next(&mut self) {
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

#[cfg(any(test, debug_assertions))]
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

#[cfg(any(test, debug_assertions))]
impl VtChannel {
    pub fn hold_drain_for_test(&self) -> HeldVtDrain {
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

#[cfg(any(test, debug_assertions))]
pub fn unregister_for_test(name: &str) {
    REGISTRY.lock().unwrap().remove(name);
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn assert_same_visible_grid(whole: &Grid, split: &Grid, case: usize, bytes: &[u8]) {
        let a = whole.screen();
        let b = split.screen();
        assert_eq!(
            a.cursor_position(),
            b.cursor_position(),
            "case {case}: {bytes:?}"
        );
        assert_eq!(
            a.alternate_screen(),
            b.alternate_screen(),
            "case {case}: {bytes:?}"
        );
        assert_eq!(
            a.application_cursor(),
            b.application_cursor(),
            "case {case}: {bytes:?}"
        );
        assert_eq!(a.hide_cursor(), b.hide_cursor(), "case {case}: {bytes:?}");
        assert_eq!(
            a.bracketed_paste(),
            b.bracketed_paste(),
            "case {case}: {bytes:?}"
        );
        assert_eq!(
            a.mouse_protocol_mode(),
            b.mouse_protocol_mode(),
            "case {case}: {bytes:?}"
        );
        assert_eq!(
            a.mouse_protocol_encoding(),
            b.mouse_protocol_encoding(),
            "case {case}: {bytes:?}"
        );
        let (rows, cols) = a.size();
        for row in 0..rows.get() {
            assert_eq!(
                a.row_wrapped(row),
                b.row_wrapped(row),
                "case {case}, row {row}: {bytes:?}"
            );
            for col in 0..cols.get() {
                let a = a.cell(row, col).expect("visible cell");
                let b = b.cell(row, col).expect("visible cell");
                let (a_text, a_id) = crate::tmux::osc8::split_cell(a.contents());
                let (b_text, b_id) = crate::tmux::osc8::split_cell(b.contents());
                assert_eq!(
                    (
                        a_text,
                        a_id.and_then(|id| whole.callbacks().uri(id)),
                        cell_sgr(a),
                        a.is_wide(),
                        a.is_wide_continuation(),
                    ),
                    (
                        b_text,
                        b_id.and_then(|id| split.callbacks().uri(id)),
                        cell_sgr(b),
                        b.is_wide(),
                        b.is_wide_continuation(),
                    ),
                    "case {case}, cell ({row}, {col}): {bytes:?}"
                );
            }
        }
    }

    #[test]
    fn hostile_grid_streams_match_random_chunks() {
        let mut rng = crate::tmux::hostile_input::Rng::new(0x6351_08a1_62df_937b);
        for case in 0..10_000 {
            let bytes = rng.stream();
            let mut whole = new_parser(3, 24, 4);
            let mut split = new_parser(3, 24, 4);
            feed_whole(&mut whole, &bytes);
            let mut offset = 0;
            while offset < bytes.len() {
                let end = offset + rng.chunk_len(bytes.len() - offset);
                feed(&mut split, &bytes[offset..end]);
                offset = end;
            }
            flush(&mut split);
            assert_same_visible_grid(&whole, &split, case, &bytes);
            // Mode 47 exposes either hidden grid without clearing its cells.
            for switch in [&b"\x1b[?47l"[..], &b"\x1b[?47h"[..]] {
                feed_whole(&mut whole, switch);
                feed_whole(&mut split, switch);
                assert_same_visible_grid(&whole, &split, case, &bytes);
            }
        }
    }

    #[test]
    fn hostile_grid_streams_match_at_every_split() {
        let cases: [&[u8]; 6] = [
            "\x1b]8;;https://a.example/\x1b\\é漢🦀a\u{301}❤\u{fe0f}\x1b]8;;\x07".as_bytes(),
            "a\u{e0100}\u{e0101}b".as_bytes(),
            "\x1b]8;;https://a.example/\x07a\x1b[31m\u{301}❤\u{fe0f}\x1b[0mZ".as_bytes(),
            "\x1b]8;;https://a.example/\x07primary\x1b[?1049halt\x1b[?1049lback".as_bytes(),
            "\x1b]8;;https://a.example/\x07old\x1bcnew\x1b]8;;https://b.example/\x07next"
                .as_bytes(),
            // Half a stray mark must not join the next byte into a new one.
            b"a\xf3\xa0\x84\x80\xf3\xa0\x84\x81\x88",
        ];
        for (case, bytes) in cases.into_iter().enumerate() {
            let mut whole = new_parser(3, 24, 4);
            feed_whole(&mut whole, bytes);
            let halves = (1..bytes.len()).map(|at| {
                let (head, tail) = bytes.split_at(at);
                vec![head, tail]
            });
            for chunks in halves.chain([bytes.chunks(1).collect()]) {
                let mut split = new_parser(3, 24, 4);
                for chunk in chunks {
                    feed(&mut split, chunk);
                }
                flush(&mut split);
                assert_same_visible_grid(&whole, &split, case, bytes);
            }
        }
        // An idle flush mid-mark must not hand the grid half of it either.
        let bytes = b"a\xf3\xa0\x84\x80\xf3\xa0\x84\x81\x88";
        let mut whole = new_parser(3, 24, 4);
        let mut split = new_parser(3, 24, 4);
        feed_whole(&mut whole, bytes);
        feed_whole(&mut split, &bytes[..8]);
        feed_whole(&mut split, &bytes[8..]);
        assert_same_visible_grid(&whole, &split, 0, bytes);
    }

    fn assert_scanner_chunks(bytes: &[u8], mut chunk_len: impl FnMut(usize) -> usize) {
        let want_copy = Osc52Scanner::new().feed(bytes);
        let mut want_sync = Vec::new();
        SyncOutputScanner::new().feed(bytes, &mut want_sync);
        let mut clipboard = Osc52Scanner::new();
        let mut sync = SyncOutputScanner::new();
        let mut got_copy = None;
        let mut got_sync = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let end = offset + chunk_len(bytes.len() - offset);
            let chunk = &bytes[offset..end];
            if let Some(copy) = clipboard.feed(chunk) {
                got_copy = Some(copy);
            }
            sync.feed(chunk, &mut got_sync);
            offset = end;
        }
        assert_eq!(got_copy, want_copy, "clipboard: {bytes:?}");
        assert_eq!(got_sync, want_sync, "synchronized output: {bytes:?}");
    }

    #[test]
    fn hostile_scanner_streams_match_random_chunks() {
        let mut rng = crate::tmux::hostile_input::Rng::new(0x6351_52c5_6202_6f91);
        for _ in 0..10_000 {
            let bytes = rng.stream();
            assert_scanner_chunks(&bytes, |remaining| rng.chunk_len(remaining));
        }
    }

    #[test]
    fn hostile_scanner_streams_match_one_byte_chunks() {
        for bytes in [
            &b"\x1b]52;c;aGVsbG8=\x07\x1b]52;c;aGk\x1b\\"[..],
            b"\x1bPtmux;\x1b\x1b]52;c;eA==\x1b\x1b\\\x1b\\",
            b"\x1b]52;c;bad!\x07\xff\x1b]52;c;?\x07\x1b]52;c;eQ==\x07",
            b"\x1b[?2026h\x1b[?25;2026l\x1b[?2026h\x1b[?2026",
            b"\x1b]52;c;eA==\x1b",
        ] {
            assert_scanner_chunks(bytes, |_| 1);
        }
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

    /// A hand-built channel (no tmux, no forwarder) for registry / sample tests.
    fn dummy_channel(name: &str, dir: &std::path::Path) -> (Arc<VtChannel>, Arc<AtomicU8>) {
        dummy_output_channel(name, dir)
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
        let (mut before, lifecycle) = dummy_output_channel(guard.name(), dir.path());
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

        let unavailable = VtChannel::acquire_with_deadline(
            guard.name(),
            &crate::tmux::TmuxCommandDeadline::expiring_after_commands(0),
        );
        assert!(matches!(unavailable, Err(VtUnavailable::Other)));
        assert!(
            before.is_alive(),
            "an unknown probe cannot shut down the shared channel"
        );
        let after = VtChannel::acquire(guard.name()).expect("acquire after reordering");
        assert!(
            Arc::ptr_eq(&before, &after),
            "the original pane did not change"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn grid_shutdown_frees_its_lease_after_a_rename() -> anyhow::Result<()> {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_vt_renamed");
        let session = crate::tmux::Session::from_name(guard.name());
        session.create("/tmp", Some("cat"), "default")?;
        let dir = tempfile::tempdir()?;
        let grid = register_live_for_test(guard.name(), dir.path(), false);
        assert!(session.claim_vt_owner(&grid.owner_id, crate::tmux::VT_OWNER_TTL));
        let renamed = crate::tmux::test_helpers::TmuxTestSession::from_name(format!(
            "{}_renamed",
            guard.name()
        ));
        session.rename(renamed.name())?;

        grid.shutdown_with_deadline(&crate::tmux::TmuxCommandDeadline::new());

        let owner = crate::tmux::test_helpers::pane_field(&grid.target, "#{@aoe_vt_owner}");
        assert_eq!(owner, "");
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
            assert!(
                output.status.success(),
                "tmux {args:?}: {}, {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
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
                Some(forwarder_control),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn forwarder_closes_control_after_failed_ack_but_keeps_forwarding() {
        use std::io::{Read, Write};
        use std::net::Shutdown;

        let (pane_reader, mut pane_writer) = UnixStream::pair().unwrap();
        let (mut reader, forwarder) = UnixStream::pair().unwrap();
        let (mut parent, mut control) = UnixStream::pair().unwrap();
        control.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            control.write_all(b"ack").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        let mut fd = libc::pollfd {
            fd: parent.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 0);
        parent.write_all(&drain_frame(DRAIN_PROBE, 0)).unwrap();

        let thread = std::thread::spawn(move || {
            pump_pane_output(pane_reader.as_raw_fd(), &forwarder, Some(control));
        });
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
        assert_ne!(fd.revents & libc::POLLHUP, 0);
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        pane_writer.write_all(b"marker").unwrap();
        let mut marker = [0; 6];
        reader.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"marker");
        drop(pane_writer);
        thread.join().unwrap();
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
        reader.join().expect("join the reader");
    }

    #[test]
    #[serial_test::serial]
    fn osc52_arm_follows_the_bound_pane_but_refuses_a_respawn() -> anyhow::Result<()> {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let guard = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_osc52_bound");
        let session = crate::tmux::Session::from_name(guard.name());
        session.create("/tmp", Some("exec cat"), "default")?;
        let original = crate::tmux::test_helpers::only_pane_id(guard.name());
        let receipt = session.observe_input_pane(&original)?;
        let other = crate::tmux::test_helpers::split_pane(guard.name(), "exec cat");
        let window = format!("={}:7", guard.name());
        let tmux = |args: &[&str]| -> anyhow::Result<String> {
            let out = crate::tmux::tmux_command().args(args).output()?;
            anyhow::ensure!(
                out.status.success(),
                "tmux {args:?}: {}, {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        tmux(&["break-pane", "-d", "-s", &original, "-t", &window])?;
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let owner = "bound-osc52-test";
        assert_eq!(
            session.claim_vt_owner_with_deadline(
                owner,
                crate::tmux::session::VT_OWNER_TTL,
                &deadline,
            ),
            OwnerClaim::Claimed,
        );
        let arm = || {
            session.arm_vt_pipe_if_owner_with_deadline(
                owner,
                &original,
                "-O",
                "cat >/dev/null",
                VtPipeScope::Bound(&receipt),
                &deadline,
            )
        };
        assert!(arm(), "moving a pane must not change its receipt");
        assert_eq!(
            tmux(&["display-message", "-p", "-t", &original, "#{pane_pipe}"])?,
            "1"
        );
        assert_eq!(
            tmux(&["display-message", "-p", "-t", &other, "#{pane_pipe}"])?,
            "0"
        );
        tmux(&["pipe-pane", "-t", &original])?;
        tmux(&["respawn-pane", "-k", "-t", &original, "exec cat"])?;
        assert!(
            !arm(),
            "a replacement with the same pane ID must not be observed"
        );
        assert_eq!(
            tmux(&["display-message", "-p", "-t", &original, "#{pane_pipe}"])?,
            "0"
        );
        Ok(())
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
        // closes a pipe only with `pane_pipe_pid`.
        if !crate::tmux::test_helpers::pane_pipe_pid_supported(&pane) {
            eprintln!("Skipping test: tmux lacks pane_pipe_pid");
            return;
        }
        let receipt = session.observe_input_pane(&pane).expect("receipt");
        let renamed = format!("{}_renamed", guard.name());
        let _renamed_guard = crate::tmux::test_helpers::TmuxTestSession::from_name(renamed.clone());
        let rows = [
            ("live", false, true, false, "0"),
            ("replaced_alive", true, true, false, "1"),
            ("replaced_dead", true, false, false, "1"),
            ("pid_unset", false, true, true, "1"),
            ("renamed", false, true, false, "0"),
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
                VtPipeScope::Unpiped,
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
                receipt: (name == "renamed").then(|| receipt.clone()),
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
            if name == "renamed" {
                session.rename(&renamed).expect("rename");
            }
            channel.shutdown_with_deadline(&deadline);
            assert_eq!(show("#{pane_pipe}"), pane_pipe, "{name}");
            if pane_pipe == "1" {
                assert_eq!(show("#{pane_pipe_pid}"), pid_before, "{name}: pipe kept");
            }
            for opt in ["@aoe_vt_owner", "@aoe_vt_pipe_owner", "@aoe_vt_pipe_pid"] {
                assert_eq!(show(&format!("#{{{opt}}}")), "", "{opt} {name}");
            }
            _ = crate::tmux::tmux_command()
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
            let result = run_pipe_from(stdin_fd, &path);
            _ = done_tx.send(result);
        });
        let (conn, _) = listener.accept().expect("accept");
        drop(conn);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("forwarder lingered after the reader closed the socket")
            .expect("run the forwarder");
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
        reader.join().expect("join the reader");
    }
}
