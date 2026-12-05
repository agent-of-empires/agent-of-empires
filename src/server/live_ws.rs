//! Live terminal view for the web dashboard.
//!
//! The agent surface renders from the shared VT channel (`crate::tmux::vt`)
//! when one can be armed (`[tmux] vt_live`, tmux >= 3.4, unix): the pane's
//! bytes stream through `pipe-pane` into an in-process grid, frames publish
//! the moment the grid changes (held while the app is inside a DEC 2026
//! synchronized-output bracket, so a half-drawn repaint is never shipped),
//! and on tmux 3.8 or newer keystrokes go back over the same socket
//! (older tmux delivers them with `send-keys`). The paired host and
//! container shells, and every fallback, poll `tmux capture-pane` snapshots
//! on a cadence and deliver input with `tmux send-keys -H`. Either way there
//! is no PTY and no `tmux attach`: scrollback is just a bigger window the
//! client renders and scrolls natively, and the agent keeps running while
//! the user reads.
//!
//! Input retains its admitted native generation, physical pane and original
//! channel. Every effect revalidates that scope, including a delayed Enter;
//! a failed pipe write is never replayed through another transport.
//!
//! Pane JSON shapes are defined in `crate::daemon::live`.
//! One WebSocket serves each viewer at `/sessions/{id}/live-ws`.
//!
//! Server -> client, JSON text frames:
//!   `{"type":"frame","content":"<ANSI text>","rows":..,"history":..,
//!     "cursor":{"x":..,"y":..}|null,
//!     "altScreen":bool,"mouse":bool,"mouseSgr":bool}`
//!   `content` is verbatim `capture-pane -e` output for the requested
//!   window: history lines first, the live screen as the last `rows`
//!   lines (trailing blank screen rows preserved). `altScreen` /`mouse` /
//!   `mouseSgr` mirror tmux's `#{alternate_on}` / `#{mouse_any_flag}` /
//!   `#{mouse_sgr_flag}`: when the pane is a full-screen mouse app the
//!   client forwards the wheel to it (as input bytes) instead of widening
//!   the capture window, since the alternate screen has no scrollback.
//!   A composited frame also carries `"pane0"` as
//!   `{"cols":..,"rows":..,"left":..,"top":..}`. Cursor coordinates are
//!   translated onto the window grid before emission; clients subtract the
//!   same origin when forwarding pointer cells. Single-pane frames serialize
//!   `pane0` as `null`. The origin fields are optional for older clients and
//!   default to zero for frames from older servers. Every frame carries a
//!   monotonic `seq`. `wrapped`, when present, lists the rows whose line
//!   continues on the next row (a soft wrap), so the client can join them
//!   before finding URLs. Rows carry OSC 8 hyperlinks on both transports, each
//!   row opening and closing its own.
//!   `{"type":"patch","seq":..,"base":..,"shift":k,"lines":[[i,"<ANSI>"],..],
//!     ...same geometry/cursor/flag fields as a frame}`: sent instead of a
//!   frame when the client advertised `caps.patch` and few rows changed. The
//!   client drops the first `shift` rows of its previous window (history
//!   grew by that many lines), appends `shift` blank rows, then replaces the
//!   listed rows; `wrapped` describes the whole patched window. `base` names
//!   the `seq` the patch applies to; a client that
//!   is not at `base` sends `{"type":"resync"}` and receives a full frame.
//!   `{"type":"size_owner","is_owner":bool,"owner"?:"web"|"tui"}`: whether
//!     this client holds the session's size-owner lock. Only the owner
//!     resizes the shared tmux window and may type; a non-owner renders
//!     best-effort at the owner's grid until it sends `claim`.
//!     `owner` names the holder for a non-owner when its lock id says what
//!     it is (`live-*` is a Web dashboard view, `tui-*` a TUI in live mode),
//!     and is absent otherwise. A visible
//!     non-owner at fast cadence auto-reclaims the lock (claim, never
//!     steal) once the holder releases it, so ownership returns without
//!     another `claim`.
//!   `{"type":"transport","grid":bool,"reason"?:"pipe_owned"}`: which transport
//!     is producing frames, sent on the first frame and whenever it flips.
//!     `false` means the capture fallback, which cannot suppress a half-drawn
//!     repaint; `reason` is present when another process owns the pane's
//!     `pipe-pane`. Once such a socket becomes the size owner (`claim`,
//!     `claim_if_vacant`, `resize`, or auto-reclaim), the daemon keeps trying
//!     to arm the grid on it for a few seconds (the other process frees the
//!     pipe when it loses the lock), then sends `grid: true`; the client does
//!     not reconnect. Losing the lock releases a grid armed this way.
//!   `{"type":"clipboard","text":"..."}`: an OSC 52 clipboard write emitted
//!     by the pane. The browser resolves it against the user gesture that
//!     triggered the agent's copy action.
//!
//! Client -> server:
//!   Binary frames: raw bytes for the pane (keystrokes, escape
//!     sequences, bracketed paste). Dropped in read-only mode and for a
//!     non-owner client.
//!   `{"type":"paste","text":"..","submit":bool}`: paste `text` through
//!     tmux's paste buffer, gated like binary input, and press Enter after
//!     it when `submit` is set.
//!   `{"type":"resize","cols":..,"rows":..}`: claim the size-owner lock
//!     and, if won, resize the (detached) tmux window to the client's
//!     grid. The lock lives in tmux user options so the web desktop view
//!     and the native TUI honor the same owner; it is released (and
//!     `window-size latest` restored) when the owner disconnects.
//!   `{"type":"claim"}`: explicit take-over from a non-owner; steals the
//!     lock even from a live holder and sizes the window to this client.
//!   `{"type":"window","lines":N}`: total capture window (history +
//!     screen). Clamped to [screen rows, MAX_WINDOW_LINES].
//!   `{"type":"cadence","fast":bool}`: capture cadence. Fast while the
//!     client is at the live edge and visible; idle while reading
//!     scrollback or backgrounded. Like the TUI's live mode, the loop
//!     keeps capturing while the user reads (the agent runs on); a
//!     scrolled-up client just asks for a bigger window and renders it
//!     against a stable position via its spacer model.
//!   `{"type":"resync"}`: the client lost patch continuity; the next publish
//!     is a full frame.
//!   `{"type":"caps","deflate":bool,"patch":bool}`: client capability
//!     advertisement. `patch:true` enables row patches (above).
//!     With `deflate:true`, frame messages switch from JSON text to
//!     BINARY: a connection-lifetime raw-deflate stream, sync-flushed per
//!     frame, carrying `u32-LE length || frame JSON` records in the
//!     plaintext. One stream (not per-message compression) on purpose:
//!     consecutive frames are near-identical, so the shared dictionary
//!     turns each into back-references, a delta encoding without diff
//!     heuristics. Clients without `DecompressionStream` (and stale PWA
//!     bundles, which never send caps) keep receiving text frames;
//!     `size_owner` and close frames stay text/control always. Old
//!     servers ignore the unknown message type harmlessly.

use crate::daemon::NativePreparationExt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tracing::{debug, warn};

use super::pane::{
    close_early, wait_for_tmux_ready, PaneReadiness, CLOSE_CODE_GOING_AWAY, CLOSE_CODE_PTY_DEAD,
    CLOSE_CODE_TRY_AGAIN_LATER,
};
use super::AppState;
use crate::daemon::live::{
    LiveClientMessage, LiveCursor, LiveOwnerKind, LivePane0, LivePaneMeta, LiveServerMessage,
    LiveTransportReason,
};
use crate::tmux::{SIZE_OWNER_HEARTBEAT, SIZE_OWNER_TTL};

/// Capture cadence while the client is at the live edge. Matches the
/// TUI's live-send fast interval: tight enough that typed echo feels
/// attach-like, while the content dedup keeps idle panes free.
const CAPTURE_INTERVAL_FAST_MS: u64 = 50;
/// Cadence while the client reads scrollback or is backgrounded. The
/// scrolled-up window can be thousands of lines, so frames are big;
/// at this rate a streaming agent costs at most a few frames per second.
const CAPTURE_INTERVAL_IDLE_MS: u64 = 250;
/// Minimum gap between snapshot samples. This caps a spewing pane at roughly
/// 60fps instead of continuously forking capture-pane.
const FRAME_MIN_INTERVAL_MS: u64 = 16;
/// Wait ceiling while a VT channel drives the loop. Output wakes the loop
/// itself, so the timer only serves the size-owner heartbeat and death checks.
const GRID_CEILING_MS: u64 = 250;
/// After the owner resizes the window, frames whose pane geometry still
/// disagrees with the requested grid are withheld for this long, so the client
/// sees one clean repaint instead of a clear, a half-draw, and a settle.
const RESIZE_SETTLE_MS: u64 = 300;
/// Gap between retries of a VT reseed a resize could not land. Each retry forks
/// `capture-pane` and only runs while one is outstanding; several fit inside
/// the settle window below, so an ordinary `Busy` (a chunk landed under the
/// capture) is absorbed without the client ever leaving the grid.
const GRID_RESYNC_RETRY: Duration = Duration::from_millis(120);
/// A freshly armed channel seeded from `capture-pane`, which cannot tell
/// whether the app was mid-repaint. Its first publish waits for output to
/// arrive and go quiet for this long (a torn seed is completed by the rest of
/// the repaint; a whole one is confirmed by the next bracket closing).
const FIRST_PUBLISH_QUIET_MS: u64 = 30;
/// Upper bound on that first-publish wait, so an idle pane still paints.
const FIRST_PUBLISH_MAX_WAIT_MS: u64 = 150;
/// A channel older than this was seeded long before this viewer connected;
/// its grid has been reconciled by live output and needs no opening hold.
const FRESH_SEED_MAX_AGE: Duration = Duration::from_secs(1);
/// How long after a take-over a socket that opened on the capture fallback,
/// because another process held the pane's pipe, keeps trying to arm the
/// grid. The TUI frees the pipe on its next tick, and a holder that died lets
/// its lease lapse within one TTL.
#[cfg(unix)]
const GRID_REARM_WINDOW: Duration = Duration::from_secs(crate::tmux::VT_OWNER_TTL.as_secs() * 2);
/// Gap between those arming attempts.
#[cfg(unix)]
const GRID_REARM_RETRY: Duration = Duration::from_millis(250);
/// Gap between snapshot observer arming retries. A refused attempt runs five
/// tmux commands (pane list, owner read, claim, guarded arm, release) and
/// spawns and joins one reader thread, so this interval bounds that cost.
#[cfg(unix)]
const OBSERVER_RETRY: Duration = Duration::from_secs(2);

/// One re-arm attempt: the lock is re-checked before and after acquiring so a
/// socket that lost it never adopts the channel.
#[cfg(unix)]
enum Rearm {
    Armed(Arc<crate::tmux::vt::VtChannel>),
    LockLost,
    Retry,
}

/// How often the grid path re-checks the window's pane count. A split window
/// is composited from `capture-pane`, which the single-pane grid cannot do.
const PANE_COUNT_PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// Row patches beyond this fraction of the window are sent as full frames.
const PATCH_MAX_CHANGED_RATIO: f32 = 0.5;
/// Upper bound on the capture window. tmux history defaults to 2000
/// lines per pane; this leaves headroom for raised limits without
/// letting a client demand unbounded captures.
const MAX_WINDOW_LINES: usize = 4000;
/// Floor for the capture window when the client hasn't sized yet.
const DEFAULT_WINDOW_LINES: usize = 50;
/// Keepalive ping interval; the recv side relies on the browser's pong.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Floor between drift re-asserts (see the capture loop): both known
/// writers dedup, so this only matters against an unknown one.
const REASSERT_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// After a drift target proves unreachable (same geometry didn't move after
/// the last re-assert), wait this long before retrying it once, so a transient
/// tmux failure still recovers without spinning the 2s repaint loop.
const STUCK_REASSERT_RETRY: Duration = Duration::from_secs(30);

/// The owner loop's view of a size drift: the grid the client wants versus the
/// pane tmux currently yields. Two identical tuples across re-asserts mean the
/// last resize changed nothing, i.e. the target is unreachable.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DriftGeometry {
    want_cols: u16,
    want_rows: u16,
    pane_cols: u16,
    pane_rows: u16,
}

/// Suppresses re-asserting a drift target that has proven unreachable.
/// Re-asserting an identical resize only repaints the pane (#2766); recovery is
/// preserved because any genuine geometry change is a different tuple and a
/// stuck tuple is retried once after [`STUCK_REASSERT_RETRY`].
struct ReassertGuard {
    last: Option<(DriftGeometry, Instant)>,
    retry_after: Duration,
}

impl ReassertGuard {
    fn new(retry_after: Duration) -> Self {
        Self {
            last: None,
            retry_after,
        }
    }

    /// True when this drift geometry should trigger a re-assert. Suppresses an
    /// identical geometry seen within `retry_after` of the last re-assert (the
    /// previous resize changed nothing, so repeating it can't help); allows a
    /// changed geometry immediately and an unchanged one again after the retry
    /// window elapses.
    fn should_reassert(&mut self, geom: DriftGeometry, now: Instant) -> bool {
        match self.last {
            Some((last, at)) if last == geom && now.duration_since(at) < self.retry_after => false,
            _ => {
                self.last = Some((geom, now));
                true
            }
        }
    }

    /// Forget the last target so the next drift re-asserts immediately. Called
    /// when the pane reaches the requested grid.
    fn reset(&mut self) {
        self.last = None;
    }
}

/// Bracketed-paste delimiters and remaining ESC bytes are removed before terminal input.
pub(crate) fn strip_paste_escapes(text: &mut String) {
    // SAFETY: We only omit ASCII delimiters or ESC, so retained UTF-8 bytes stay in order.
    let bytes = unsafe { text.as_mut_vec() };
    let (mut read, mut write) = (0, 0);
    while read < bytes.len() {
        if bytes[read] == 0x1b {
            let remaining = &bytes[read..];
            if remaining.starts_with(b"\x1b[200~") || remaining.starts_with(b"\x1b[201~") {
                read += 6;
            } else {
                read += 1;
            }
        } else {
            bytes[write] = bytes[read];
            read += 1;
            write += 1;
        }
    }
    bytes.truncate(write);
}
/// A submit drops trailing line breaks, since Enter follows.
fn paste_payload(mut text: String, submit: bool) -> String {
    strip_paste_escapes(&mut text);
    if submit {
        let len = text.trim_end_matches(['\r', '\n']).len();
        text.truncate(len);
    }
    text
}

/// Keep paste and Enter on the captured writer, ordered with earlier keystrokes.
fn deliver_paste(
    session: &crate::tmux::Session,
    text: &str,
    submit: bool,
    enter_delay_ms: u64,
    body_delivered: impl FnOnce(),
) -> anyhow::Result<()> {
    if session.live_input_mode().is_none() {
        return if submit {
            session.send_keys_with_delivery(text, enter_delay_ms, body_delivered)
        } else {
            session.paste_live_text(text)?;
            body_delivered();
            Ok(())
        };
    }
    deliver_paste_via_channel(session, text, submit, body_delivered, || {
        if enter_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(enter_delay_ms));
        }
    })
}

fn deliver_paste_via_channel(
    session: &crate::tmux::Session,
    text: &str,
    submit: bool,
    body_delivered: impl FnOnce(),
    wait_before_enter: impl FnOnce(),
) -> anyhow::Result<()> {
    match (submit, crate::tmux::submit_text(text)) {
        (true, crate::tmux::SubmitText::Literal(payload)) => {
            session.send_live_raw_bytes(payload.as_bytes())?;
        }
        _ => session.paste_live_text(text)?,
    }
    body_delivered();
    if submit {
        wait_before_enter();
        session.send_live_raw_bytes(b"\r")?;
    }
    Ok(())
}

/// Which transport renders a live surface. The agent pane takes the shared VT
/// grid when one can be armed; the paired shells stay on snapshots, whose
/// seed-free capture avoids the doubled-prompt repaint a shell can show while
/// a grid seeds under it (#3315).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveTransport {
    Grid,
    Snapshot,
}

struct LiveCaptureOptions {
    transport: LiveTransport,
    observation: Option<Arc<TerminalObservation>>,
    #[cfg(test)]
    test_hooks: TestHooks,
}

/// Shared per-connection knobs the recv loop writes and the capture
/// loop reads.
struct LiveSettings {
    window_lines: AtomicUsize,
    fast: AtomicBool,
    /// Grid from the latest client resize. Rows double as the window
    /// floor so a shrunk window can never clip the live screen; both
    /// dimensions feed the drift re-assert below.
    screen_rows: AtomicU64,
    screen_cols: AtomicU64,
    /// True while this connection holds the cross-process size-owner lock.
    /// Only the owner resizes the tmux window and accepts input; the capture
    /// loop flips this false when the lock is lost to another client.
    is_owner: AtomicBool,
    /// Client advertised `caps.deflate`: frames go out as the compressed
    /// binary stream instead of JSON text. Set-once (a client never revokes).
    deflate: AtomicBool,
    /// Client advertised `caps.patch`: publish row patches when few rows
    /// changed. Set-once.
    patch: AtomicBool,
    /// The next publish must be a full frame (client resync).
    force_full: AtomicBool,
    /// [`live_now_ms`] until which frames at a pane geometry other than the
    /// requested grid are withheld after an owner resize; 0 when none.
    resize_settle_until_ms: AtomicU64,
    /// [`live_now_ms`] until which the capture loop retries arming the grid
    /// after a take-over; 0 when none.
    #[cfg(unix)]
    grid_rearm_until_ms: AtomicU64,
    /// The holder kind the last `size_owner` sent named; `None` until the first one. Held
    /// while a `size_owner` is built and sent, so a holder update can't overtake a claim reply.
    sent_holder: tokio::sync::Mutex<Option<Option<LiveOwnerKind>>>,
}

impl LiveSettings {
    fn new() -> Self {
        Self {
            window_lines: AtomicUsize::new(DEFAULT_WINDOW_LINES),
            fast: AtomicBool::new(true),
            screen_rows: AtomicU64::new(0),
            screen_cols: AtomicU64::new(0),
            is_owner: AtomicBool::new(false),
            deflate: AtomicBool::new(false),
            patch: AtomicBool::new(false),
            force_full: AtomicBool::new(false),
            resize_settle_until_ms: AtomicU64::new(0),
            #[cfg(unix)]
            grid_rearm_until_ms: AtomicU64::new(0),
            sent_holder: tokio::sync::Mutex::new(None),
        }
    }

    #[cfg(unix)]
    fn request_grid_rearm(&self) {
        self.grid_rearm_until_ms.store(
            live_now_ms() + GRID_REARM_WINDOW.as_millis() as u64,
            Ordering::Relaxed,
        );
    }

    #[cfg(unix)]
    fn grid_rearm_pending(&self) -> bool {
        live_now_ms() < self.grid_rearm_until_ms.load(Ordering::Relaxed)
    }

    /// Withhold frames still at the old geometry after a resize this connection
    /// drove as size owner, so the client sees one clean repaint. Whether the
    /// VT parser caught up is tracked on the shared channel, not here: every
    /// viewer of it has to stay off the grid until it does.
    fn record_owner_resize(&self, owned: bool) {
        if let Some(settle_until_ms) = resize_follow_up(owned, live_now_ms()) {
            self.resize_settle_until_ms
                .store(settle_until_ms, Ordering::Relaxed);
        }
    }
}

static LIVE_CLOCK: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

fn live_now_ms() -> u64 {
    LIVE_CLOCK.elapsed().as_millis() as u64
}

/// Whether a frame must be withheld during the post-resize settle window:
/// the window is open and the pane has not yet reached the requested grid.
fn resize_settle_holds(now_ms: u64, until_ms: u64, want: (u16, u16), have: (u16, u16)) -> bool {
    now_ms < until_ms && want != have
}

/// When old-geometry frames stop being withheld after a resize this connection
/// drove, or `None` when it did not own the resize and nothing moved.
fn resize_follow_up(owned: bool, now_ms: u64) -> Option<u64> {
    owned.then(|| now_ms + RESIZE_SETTLE_MS)
}

/// Resize the pane as size owner and rebuild the VT grid to match.
///
/// The channel is told the new geometry BEFORE tmux is asked for it, so there
/// is no window where the pane has resized and viewers are still free to
/// publish the parser's old layout; an expectation whose resize turns out not
/// to be ours is withdrawn. The resize stays marked in flight for as long as
/// the guard lives, so another viewer probing the pane's size across it cannot
/// mistake a not-yet-applied resize for one tmux refused. `Busy` (a chunk
/// landed under the capture, common while an agent streams) and `Failed` leave
/// the expectation standing, which is what keeps grid transport suspended until
/// a retry lands.
#[cfg(unix)]
fn resize_and_reseed(
    session: &crate::tmux::Session,
    who: &str,
    ch: Option<&crate::tmux::vt::VtChannel>,
    cols: u16,
    rows: u16,
) -> bool {
    let in_flight = ch.map(|ch| ch.begin_resize(cols, rows));
    let owned = session.resize_window_if_owner(who, cols, rows);
    match (owned, ch, in_flight) {
        (true, Some(ch), _guard) => {
            let deadline = crate::tmux::TmuxCommandDeadline::new();
            ch.set_grid_size_with_deadline(cols, rows, &deadline);
        }
        (false, _, Some(guard)) => guard.abandon(),
        _ => {}
    }
    owned
}

#[cfg(not(unix))]
fn resize_and_reseed(session: &crate::tmux::Session, who: &str, cols: u16, rows: u16) -> bool {
    session.resize_window_if_owner(who, cols, rows)
}

/// The VT grid renders a single-pane window within its scrollback depth; a
/// split window is composited from `capture-pane`.
#[cfg(unix)]
fn grid_transport_eligible(pane_count: Option<u16>, window_lines: usize) -> bool {
    pane_count == Some(1) && window_lines <= crate::tmux::vt::SCROLLBACK_LINES
}

/// Resolve a pending resize expectation while the grid is out of service.
///
/// Reconciling first is what ends it either way: tmux is asked for the pane's
/// real size, which drops an expectation the pane never took and re-aims a real
/// divergence at the geometry it does have. Every viewer does that much, since
/// the snapshot fallback samples nothing and would otherwise leave the channel
/// unread. The reseed after it is the size owner's fast path, and takes the
/// cross-process lock into account: the local flag lags a steal by up to a
/// heartbeat, and rebuilding the shared parser on a stale one would aim it at a
/// geometry the new owner has already moved the pane away from.
#[cfg(unix)]
fn retry_pending_resync(
    name: &str,
    who: &str,
    is_owner: bool,
    ch: Option<&crate::tmux::vt::VtChannel>,
    deadline: &crate::tmux::TmuxCommandDeadline,
) {
    let Some(ch) = ch else {
        return;
    };
    if ch.pending_resync_target().is_none() {
        return;
    }
    ch.reconcile_with_deadline(deadline);
    let Some((cols, rows)) = ch.pending_resync_target() else {
        return;
    };
    if !is_owner || !crate::tmux::Session::from_name(name).refresh_size_owner(who) {
        return;
    }
    ch.set_grid_size_with_deadline(cols, rows, deadline);
}

/// Rewrite bare cursor-key sequences for an app in DECCKM (application
/// cursor) mode. The browser always emits the normal-mode `CSI A..D/H/F`;
/// `send-keys -H` delivered those verbatim and tmux never translated them,
/// so arrows misfired in vim-like apps. Modified forms (`CSI 1;5A`) are left
/// alone: they carry no mode-dependent encoding.
fn translate_cursor_keys(bytes: &[u8], app_cursor: bool) -> std::borrow::Cow<'_, [u8]> {
    if !app_cursor || !bytes.contains(&0x1b) {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b
            && bytes.get(i + 1) == Some(&b'[')
            && bytes
                .get(i + 2)
                .is_some_and(|c| matches!(c, b'A'..=b'D' | b'H' | b'F'))
        {
            out.extend_from_slice(&[0x1b, b'O', bytes[i + 2]]);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Bytes the pane should receive for `raw` browser input. Neither transport
/// translates keys (the socket bypasses tmux, `send-keys -H` is literal), so
/// cursor keys are re-encoded for the pane's DECCKM state whenever a live grid
/// knows it, including an output-only channel on tmux older than 3.8.
fn pane_input_bytes<'a>(
    session: &crate::tmux::Session,
    raw: &'a [u8],
) -> std::borrow::Cow<'a, [u8]> {
    match session.live_cursor_mode() {
        Some(app_cursor) => translate_cursor_keys(raw, app_cursor),
        None => std::borrow::Cow::Borrowed(raw),
    }
}

/// Split a frame's content into rows. Both transports terminate every row,
/// including the last, with `\n`, so the trailing empty piece is not a row.
fn frame_lines(content: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// Rows of `next` that differ from `prev` once `prev` is slid up by `shift`
/// rows (history grew by `shift` lines, so row `i` of the new window was row
/// `i + shift` of the old). `None` when a full frame is the better message:
/// the windows differ in height, or more than [`PATCH_MAX_CHANGED_RATIO`] of
/// the rows changed.
fn plan_patch<'a>(
    prev: &[String],
    next: &[&'a str],
    shift: usize,
) -> Option<Vec<(usize, &'a str)>> {
    if prev.len() != next.len() || next.is_empty() {
        return None;
    }
    let n = next.len();
    let shift = shift.min(n);
    let mut changed = Vec::new();
    for (i, row) in next.iter().enumerate() {
        let old = prev.get(i + shift).map(String::as_str).unwrap_or("");
        if *row != old {
            changed.push((i, *row));
        }
    }
    if changed.len() as f32 > n as f32 * PATCH_MAX_CHANGED_RATIO {
        return None;
    }
    Some(changed)
}

/// Only the size owner of a writable connection may type or paste.
fn input_allowed(read_only: bool, is_owner: bool) -> bool {
    !read_only && is_owner
}

/// JSON control frame telling the client whether it currently owns the
/// session's size (and may resize/type) or is a read-only viewer. A non-owner
/// also learns which kind of window holds the lock, unless the lock still
/// names this connection.
fn size_owner_json(is_owner: bool, holder: Option<&str>, own_id: &str) -> String {
    let owner = holder_kind(is_owner, holder, own_id);
    live_json(&LiveServerMessage::SizeOwner { is_owner, owner })
}

fn holder_kind(is_owner: bool, holder: Option<&str>, own_id: &str) -> Option<LiveOwnerKind> {
    holder
        .filter(|holder| !is_owner && *holder != own_id)
        .and_then(LiveOwnerKind::from_owner_id)
}

/// The `size_owner` a non-owner gets after re-reading the holder: `None` when the client
/// has had none yet, or the last one named the same kind.
fn holder_update(
    sent: &mut Option<Option<LiveOwnerKind>>,
    holder: Option<&str>,
    own_id: &str,
) -> Option<String> {
    let kind = holder_kind(false, holder, own_id);
    if (*sent)? == kind {
        return None;
    }
    *sent = Some(kind);
    Some(size_owner_json(false, holder, own_id))
}

async fn read_size_holder(tmux_name: &str) -> Option<String> {
    let name = tmux_name.to_string();
    tokio::task::spawn_blocking(move || crate::tmux::Session::from_name(&name).size_owner())
        .await
        .ok()
        .flatten()
        .map(|(id, _)| id)
}

/// Sends [`size_owner_json`], reading the holder from tmux for a non-owner, and records the
/// kind it named.
async fn send_size_owner(
    tx: &tokio::sync::mpsc::Sender<Message>,
    settings: &LiveSettings,
    tmux_name: &str,
    is_owner: bool,
    own_id: &str,
) {
    let mut sent = settings.sent_holder.lock().await;
    let holder = if is_owner {
        None
    } else {
        read_size_holder(tmux_name).await
    };
    *sent = Some(holder_kind(is_owner, holder.as_deref(), own_id));
    let json = size_owner_json(is_owner, holder.as_deref(), own_id);
    let _ = tx.send(Message::Text(json.into())).await;
}

/// Tells a non-owner when the kind of window holding the lock changes, such as the TUI
/// taking it from another tab or the lock going vacant.
async fn refresh_size_holder(
    tx: &tokio::sync::mpsc::Sender<Message>,
    settings: &LiveSettings,
    tmux_name: &str,
    own_id: &str,
) {
    let mut sent = settings.sent_holder.lock().await;
    if settings.is_owner.load(Ordering::Relaxed) {
        return;
    }
    let holder = read_size_holder(tmux_name).await;
    if let Some(json) = holder_update(&mut sent, holder.as_deref(), own_id) {
        let _ = tx.send(Message::Text(json.into())).await;
    }
}

fn clipboard_json(text: &str) -> String {
    live_json(&LiveServerMessage::Clipboard { text: text.into() })
}

/// Which transport is producing frames. The grid can be unavailable for
/// reasons no user can see (an old tmux, a pane that would not seed, a split
/// window), and the fallback tears where the grid does not, so a viewer
/// debugging "it still tears" needs to know which one it has.
fn transport_json(grid: bool, reason: Option<LiveTransportReason>) -> String {
    live_json(&LiveServerMessage::Transport { grid, reason })
}

/// Names pipe contention only when it is why the grid is not in use, not a split
/// window or a history depth the grid cannot serve.
#[cfg(unix)]
fn transport_reason(
    grid: bool,
    pipe_owned: bool,
    pane_count: Option<u16>,
    window_lines: usize,
) -> Option<LiveTransportReason> {
    (!grid && pipe_owned && grid_transport_eligible(pane_count, window_lines))
        .then_some(LiveTransportReason::PipeOwned)
}

/// Whether this connection may push the pane's OSC 52 copies into the
/// viewer's browser clipboard. Mirrors the input gate: a `--read-only`
/// viewer never typed or clicked, so an agent copy driven by whoever *is*
/// driving the session must not silently rewrite that viewer's system
/// clipboard (the browser side falls back to an ungestured
/// `writeClipboard` when no selection release armed the write).
#[cfg(unix)]
fn clipboard_forward_enabled(
    mode: crate::session::config::TmuxSettingMode,
    read_only: bool,
) -> bool {
    !read_only && mode != crate::session::config::TmuxSettingMode::Disabled
}

/// Connection-lifetime deflate stream for frame messages (module doc, `caps`).
/// One raw-deflate stream sync-flushed per frame, so every binary WS message
/// is immediately decodable while the compression dictionary carries across
/// frames: consecutive captures share most of their content, so each frame
/// compresses to back-references into the previous ones. That cross-frame
/// reuse is the point; per-message compression can't see it, and it is what
/// keeps scroll bursts (60fps of near-identical screens) to a few hundred
/// bytes each instead of the full window.
struct FrameDeflater {
    stream: flate2::Compress,
    input: Vec<u8>,
}

impl FrameDeflater {
    fn new() -> Self {
        Self {
            // Raw deflate, no zlib wrapper.
            stream: flate2::Compress::new(flate2::Compression::fast(), false),
            input: Vec::new(),
        }
    }

    /// Compress one frame into one binary WS payload. The plaintext record is
    /// `u32-LE length || json`, so the client re-splits the decompressed byte
    /// stream into frames no matter how the inflater chunks its output.
    /// Returns `None` on a corrupt stream state (not expected in practice);
    /// the caller then degrades to text frames, which every client accepts.
    fn frame(&mut self, json: &str) -> Option<Vec<u8>> {
        self.input.clear();
        self.input
            .extend_from_slice(&(json.len() as u32).to_le_bytes());
        self.input.extend_from_slice(json.as_bytes());
        let mut out = Vec::with_capacity(self.input.len() / 8 + 64);
        let mut consumed = 0usize;
        loop {
            out.reserve(1024);
            let before = self.stream.total_in();
            self.stream
                .compress_vec(
                    &self.input[consumed..],
                    &mut out,
                    flate2::FlushCompress::Sync,
                )
                .ok()?;
            consumed += (self.stream.total_in() - before) as usize;
            // A sync flush is done once all input is consumed and zlib left
            // spare output room after the call (nothing still pending).
            if consumed == self.input.len() && out.len() < out.capacity() {
                return Some(out);
            }
        }
    }
}

/// One iteration's fetch result, normalizing the vt100-grid sample and the
/// legacy capture-pane fork onto the same downstream publish/death logic.
enum CaptureOutcome {
    /// A renderable frame: ANSI content, the cursor (reliability-filtered
    /// before publishing), and the rows that soft-wrap.
    Frame(String, Option<crate::tmux::PaneCursor>, Vec<u32>),
    /// The pane looks gone (dead channel, or an empty capture). Counts toward
    /// the dead-probe threshold before the connection closes.
    Dead,
}

static LIVE_CLIENT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Default, serde::Deserialize)]
pub struct LiveTerminalQuery {
    #[serde(default)]
    observe: bool,
    expected: Option<String>,
    observe_expected: Option<String>,
}

struct TerminalObservation {
    fence: Arc<crate::session::NativeInputFence>,
    physical: Arc<crate::session::LegacyToolObservation>,
    expected: String,
    observe_expected: String,
}

impl TerminalObservation {
    fn sample(&self, lines: usize) -> anyhow::Result<(String, Option<crate::tmux::PaneCursor>)> {
        let (guard, ()) = self
            .fence
            .lock_pane_observation_project(|row, storage| {
                let expected = crate::session::projection::recovery_selection(row, storage)?;
                anyhow::ensure!(expected == self.expected, "observation selection changed");
                anyhow::ensure!(
                    crate::session::projection::recovery_observation_selection(
                        &expected,
                        &self.physical,
                    )? == self.observe_expected,
                    "observation pane changed"
                );
                Ok(())
            })?
            .ok_or_else(|| anyhow::anyhow!("observation unavailable"))?;
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let probe = || -> anyhow::Result<()> {
            let observed =
                crate::tmux::utils::probe_owned_pane_readiness(&self.physical, &deadline, false)?;
            anyhow::ensure!(
                observed.is_some_and(|(state, _, _)| matches!(
                    state,
                    crate::tmux::utils::PaneProbe::Alive | crate::tmux::utils::PaneProbe::Dead
                )),
                "observation pane unavailable"
            );
            Ok(())
        };
        probe()?;
        let result = crate::tmux::Session::from_observation("", Arc::clone(&self.physical))
            .capture_pane_with_cursor_with_deadline(lines, &deadline)?;
        probe()?;
        drop(guard);
        Ok(result)
    }
}

type LiveWake = (
    Arc<AppState>,
    String,
    crate::daemon::NativePreparationIdentity,
);

fn split_live_route(
    route: anyhow::Result<(
        crate::tmux::Session,
        crate::daemon::NativePreparationIdentity,
    )>,
    state: Arc<AppState>,
    id: String,
) -> (anyhow::Result<crate::tmux::Session>, Option<LiveWake>) {
    match route {
        Ok((session, expected)) => (Ok(session), Some((state, id, expected))),
        Err(error) => (Err(error), None),
    }
}

fn capture_live_route(
    instance: &crate::session::Instance,
    name: &str,
    physical: Option<Arc<crate::session::LegacyToolObservation>>,
) -> anyhow::Result<(
    crate::tmux::Session,
    crate::daemon::NativePreparationIdentity,
)> {
    let storage = crate::session::Storage::open_reference(&instance.source_profile)?;
    let binding = storage.bound_profile_identity()?;
    let expected = crate::daemon::NativePreparationIdentity::from_instance(instance, binding);
    let fence = crate::session::NativeInputFence::capture(
        &instance.source_profile,
        &instance.id,
        instance.created_at,
        instance.lifecycle_generation,
        false,
        Some(binding),
    )?;
    Ok((
        capture_live_input_with_fence(name, physical, fence)?,
        expected,
    ))
}

#[cfg(test)]
fn capture_live_input(
    instance: &crate::session::Instance,
    name: &str,
    physical: Option<Arc<crate::session::LegacyToolObservation>>,
) -> anyhow::Result<crate::tmux::Session> {
    let fence = instance.native_input_fence(false)?;
    capture_live_input_with_fence(name, physical, fence)
}

fn capture_live_input_with_fence(
    name: &str,
    physical: Option<Arc<crate::session::LegacyToolObservation>>,
    fence: Arc<crate::session::NativeInputFence>,
) -> anyhow::Result<crate::tmux::Session> {
    let physical = match physical {
        Some(physical) => physical,
        None => Arc::new(
            crate::tmux::utils::observe_pane(name, &crate::tmux::TmuxCommandDeadline::new())?
                .ok_or(crate::session::NativeInputError::Ownership)?
                .0,
        ),
    };
    Ok(crate::tmux::Session::from_observation(name, physical).with_native_input_fence(fence))
}

async fn reject_live_input(
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    stop: &tokio_util::sync::CancellationToken,
    name: &str,
    error: anyhow::Error,
) {
    warn!(target: "terminal.ws", tmux = %name, kind = "live", "input delivery stopped: {}", error);
    let close = Message::Close(Some(axum::extract::ws::CloseFrame {
        code: CLOSE_CODE_TRY_AGAIN_LATER,
        reason: "input_unavailable".into(),
    }));
    if out_tx.send(close).await.is_ok() {
        stop.cancelled().await;
    }
}

pub async fn live_terminal_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<LiveTerminalQuery>,
) -> impl IntoResponse {
    debug!(target: "terminal.ws", session = %id, kind = "live", "ws route entered");
    if let Some(resp) = super::api::cityhall_block(&state) {
        return resp;
    }
    let instances = state.instances.read().await;
    let target = instances.iter().find(|i| i.id == id).cloned();
    drop(instances);

    let read_only = state.read_only;
    let shutdown = state.shutdown.clone();
    let work = state.runtime.work.clone();

    // Input into the pane is the operator typing in this session, which wakes it.
    match target {
        Some(inst) => {
            let tmux_name = crate::tmux::Session::resolve_name(&inst.id, &inst.title);
            // Plugin-declared agents read their paste delay from configuration. Resolve it
            // after dropping the `instances` guard so disk I/O cannot block writers.
            let enter_delay_ms = inst.send_keys_enter_delay();
            if query.observe {
                let (Some(expected), Some(observe_expected)) =
                    (query.expected, query.observe_expected)
                else {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        "observation witnesses required",
                    )
                        .into_response();
                };
                if expected.is_empty() || observe_expected.is_empty() {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        "observation witnesses required",
                    )
                        .into_response();
                }
                let Some(physical) = inst.agent_pane.physical.clone() else {
                    return (axum::http::StatusCode::CONFLICT, "observation_unavailable")
                        .into_response();
                };
                let observation = tokio::task::spawn_blocking(move || {
                    let fence = crate::session::NativeInputFence::capture_route(
                        &inst.source_profile,
                        &inst.id,
                        inst.created_at,
                        inst.lifecycle_generation,
                        true,
                        None,
                    )?;
                    let observation = Arc::new(TerminalObservation {
                        fence,
                        physical,
                        expected,
                        observe_expected,
                    });
                    observation.sample(1)?;
                    Ok::<_, anyhow::Error>(observation)
                })
                .await;
                let Ok(Ok(observation)) = observation else {
                    return (axum::http::StatusCode::CONFLICT, "observation_unavailable")
                        .into_response();
                };
                let input = crate::tmux::Session::from_observation(
                    &tmux_name,
                    Arc::clone(&observation.physical),
                );
                return ws
                    .protocols(["aoe-auth"])
                    .on_upgrade(move |socket| async move {
                        let _ = work
                            .run(
                                "server.observe_terminal",
                                handle_live_ws_inner(
                                    socket,
                                    tmux_name,
                                    Ok(input),
                                    LiveInput {
                                        read_only: true,
                                        wake: None,
                                    },
                                    shutdown,
                                    LiveCaptureOptions {
                                        transport: LiveTransport::Snapshot,
                                        observation: Some(observation),
                                        #[cfg(test)]
                                        test_hooks: TestHooks::default(),
                                    },
                                    0,
                                ),
                            )
                            .await;
                    })
                    .into_response();
            }
            let input_name = tmux_name.clone();
            let input = tokio::task::spawn_blocking(move || {
                let physical = inst.agent_pane.physical.clone();
                capture_live_route(&inst, &input_name, physical)
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            let (input, wake) = split_live_route(input, state, id);
            ws.protocols(["aoe-auth"])
                .on_upgrade(move |socket| async move {
                    let _ = work
                        .run(
                            "server.live_terminal",
                            handle_live_ws(
                                socket,
                                tmux_name,
                                input,
                                LiveInput { read_only, wake },
                                shutdown,
                                LiveTransport::Grid,
                                enter_delay_ms,
                            ),
                        )
                        .await;
                })
                .into_response()
        }
        None => {
            warn!(target: "terminal.ws", session = %id, kind = "live", "session not found, returning 404");
            (axum::http::StatusCode::NOT_FOUND, "Session not found").into_response()
        }
    }
}

/// Index of the paired terminal a `live-ws` / ensure request targets.
/// Defaults to 0 (the historical single terminal); index >= 1 are the
/// additional web dashboard terminal tabs. See #2437.
#[derive(Deserialize, Default)]
pub struct TerminalIndexQuery {
    #[serde(default)]
    pub index: u32,
}

/// Live view for the paired host shell (TerminalSession). Mirrors the
/// paired PTY route's pane revival so a dead shell heals on reconnect.
pub async fn live_paired_terminal_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<TerminalIndexQuery>,
) -> impl IntoResponse {
    live_shell_ws(
        ws,
        state,
        id,
        q.index,
        "paired-live",
        |state, id, inst, index| {
            Box::pin(async move {
                let name = super::pane::respawn_paired_if_dead(state, id, inst, index).await?;
                Ok((name, None))
            })
        },
    )
    .await
}

/// Live view for the paired in-container shell.
pub async fn live_container_terminal_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<TerminalIndexQuery>,
) -> impl IntoResponse {
    live_shell_ws(
        ws,
        state,
        id,
        q.index,
        "container-live",
        |state, id, inst, index| {
            Box::pin(async move {
                if state.read_only {
                    let name =
                        super::pane::respawn_container_if_dead(state, id, inst, index).await?;
                    return Ok((name, None));
                }
                let binding = crate::session::Storage::open_reference(&inst.source_profile)?;
                let expected = crate::daemon::NativePreparationIdentity::from_instance(
                    inst,
                    binding.bound_profile_identity()?,
                );
                let (target, _) = super::pane::ensure_native_container_terminal(
                    state,
                    id,
                    index,
                    None,
                    Some(expected),
                )
                .await?;
                Ok((target.tmux_session.clone(), Some(target)))
            })
        },
    )
    .await
}

type RespawnFn = for<'a> fn(
    &'a Arc<AppState>,
    &'a str,
    &'a crate::session::Instance,
    u32,
) -> std::pin::Pin<
    Box<
        dyn Future<Output = anyhow::Result<(String, Option<crate::daemon::TerminalTarget>)>>
            + Send
            + 'a,
    >,
>;

async fn live_shell_ws(
    ws: WebSocketUpgrade,
    state: Arc<AppState>,
    id: String,
    index: u32,
    kind: &'static str,
    respawn: RespawnFn,
) -> axum::response::Response {
    debug!(target: "terminal.ws", session = %id, kind = %kind, index, "ws route entered");
    // CityHall mode has no terminal surface; refuse the PTY relay outright so
    // the lockdown holds against a direct WS connection, not just a hidden UI.
    if let Some(resp) = super::api::cityhall_block(&state) {
        return resp;
    }
    if index > super::pane::MAX_TERMINAL_INDEX {
        warn!(target: "terminal.ws", session = %id, kind = %kind, index, "terminal index out of range");
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "Terminal index out of range",
        )
            .into_response();
    }
    let instances = state.instances.read().await;
    let inst = instances.iter().find(|i| i.id == id).cloned();
    drop(instances);

    let Some(inst) = inst else {
        warn!(target: "terminal.ws", session = %id, kind = %kind, "session not found, returning 404");
        return (axum::http::StatusCode::NOT_FOUND, "Session not found").into_response();
    };

    let prepare_inst = inst.clone();
    let revive_state = state.clone();
    let revive_id = id.clone();
    let revived = state
        .runtime
        .work
        .run("server.revive_shell", async move {
            respawn(&revive_state, &revive_id, &prepare_inst, index).await
        })
        .await;
    let (tmux_name, prepared_target) = match revived {
        Ok(Ok(target)) => target,
        Ok(Err(e)) => {
            if let Some(response) = super::api::lifecycle_rejection(&state, &e) {
                return response;
            }
            if e.is::<crate::session::NativeStoreUnavailable>() {
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            warn!(target: "terminal.ws", session = %id, kind = %kind, "failed to revive shell: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to revive terminal",
            )
                .into_response();
        }
        Err(super::runtime::RuntimeWorkError::ShuttingDown) => {
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(super::runtime::RuntimeWorkError::Interrupted) => {
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let input_name = tmux_name.clone();
    let input = tokio::task::spawn_blocking(move || {
        let mut instance = inst;
        let physical = if let Some(target) = prepared_target {
            anyhow::ensure!(
                target.profile == instance.source_profile,
                crate::session::NativeInputError::Ownership
            );
            instance.lifecycle_generation = target.lifecycle_generation;
            Some(
                target
                    .physical
                    .ok_or(crate::session::NativeInputError::Ownership)?,
            )
        } else {
            None
        };
        capture_live_route(&instance, &input_name, physical)
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    let read_only = state.read_only;
    let shutdown = state.shutdown.clone();
    let work = state.runtime.work.clone();
    let (input, wake) = split_live_route(input, state, id);
    ws.protocols(["aoe-auth"])
        .on_upgrade(move |socket| async move {
            let _ = work
                .run(
                    "server.live_shell",
                    handle_live_ws(
                        socket,
                        tmux_name,
                        input,
                        LiveInput { read_only, wake },
                        shutdown,
                        LiveTransport::Snapshot,
                        0,
                    ),
                )
                .await;
        })
        .into_response()
}

/// Where a pane's input goes: whether this viewer may type, and the session it belongs to,
/// so accepted input clears that row's Ignore marker.
struct LiveInput {
    read_only: bool,
    wake: Option<LiveWake>,
}

struct InputWake {
    requests: tokio::sync::mpsc::Sender<()>,
    worker: tokio::task::JoinHandle<()>,
}

impl InputWake {
    fn spawn((state, id, expected): LiveWake) -> Self {
        let (requests, mut queued) = tokio::sync::mpsc::channel(1);
        let worker = tokio::spawn(async move {
            while queued.recv().await.is_some() {
                if let Err(error) = state
                    .session_service
                    .touch_after_direct_input(id.clone(), expected.clone())
                    .await
                {
                    warn!(target: "terminal.ws", session = %id, %error,
                        "failed to wake an ignored session after input");
                }
            }
        });
        Self { requests, worker }
    }

    fn request(&self) {
        let _ = self.requests.try_send(());
    }

    async fn stop(self) {
        drop(self.requests);
        let _ = self.worker.await;
    }
}

/// `enter_delay_ms` is the agent's paste-burst guard before a submitting Enter; 0 for shells.
async fn handle_live_ws(
    socket: WebSocket,
    tmux_name: String,
    input: anyhow::Result<crate::tmux::Session>,
    access: LiveInput,
    shutdown: tokio_util::sync::CancellationToken,
    transport: LiveTransport,
    enter_delay_ms: u64,
) {
    handle_live_ws_inner(
        socket,
        tmux_name,
        input,
        access,
        shutdown,
        LiveCaptureOptions {
            transport,
            observation: None,
            #[cfg(test)]
            test_hooks: TestHooks::default(),
        },
        enter_delay_ms,
    )
    .await;
}

/// Runs between a re-arm's channel acquire and its final lock check.
#[cfg(test)]
type RearmHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    witness_cycles: bool,
    rearm: Option<RearmHook>,
}

#[cfg(test)]
struct CaptureCycleWitness(Option<tokio::sync::mpsc::OwnedPermit<Message>>, bool, bool);

#[cfg(test)]
impl Drop for CaptureCycleWitness {
    fn drop(&mut self) {
        if let Some(permit) = self.0.take() {
            permit.send(Message::Text(
                serde_json::json!({"type": "test_cycle", "grid": self.1, "settled_seed": self.2})
                    .to_string()
                    .into(),
            ));
        }
    }
}

async fn handle_live_ws_inner(
    mut socket: WebSocket,
    tmux_name: String,
    input: anyhow::Result<crate::tmux::Session>,
    access: LiveInput,
    shutdown: tokio_util::sync::CancellationToken,
    capture: LiveCaptureOptions,
    enter_delay_ms: u64,
) {
    let transport = capture.transport;
    let observation = capture.observation;
    let observing = observation.is_some();
    #[cfg(test)]
    let test_hooks = capture.test_hooks;
    let input = match input {
        Ok(input) => input,
        Err(error) => {
            warn!(target: "terminal.ws", tmux = %tmux_name, kind = "live", "input admission refused: {}", error);
            close_early(&mut socket, CLOSE_CODE_TRY_AGAIN_LATER, "input_unavailable").await;
            return;
        }
    };
    if !observing {
        match wait_for_tmux_ready(&tmux_name).await {
            PaneReadiness::Ready => {}
            PaneReadiness::Dead => {
                warn!(target: "terminal.ws", tmux = %tmux_name, kind = "live", "pane dead, closing 4001");
                close_early(&mut socket, CLOSE_CODE_PTY_DEAD, "pty_dead").await;
                return;
            }
            PaneReadiness::NotReady => {
                warn!(target: "terminal.ws", tmux = %tmux_name, kind = "live", "tmux not ready, closing 1013");
                close_early(&mut socket, CLOSE_CODE_TRY_AGAIN_LATER, "tmux_not_ready").await;
                return;
            }
        }
    }
    let LiveInput { read_only, wake } = access;
    let wake = if read_only {
        None
    } else {
        wake.map(InputWake::spawn)
    };

    let settings = Arc::new(LiveSettings::new());
    // Identifies this connection in the cross-process size-owner lock (shared
    // with the web PTY attach and the native TUI via tmux user options).
    let owner_id = format!(
        "live-{}",
        LIVE_CLIENT_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    // Wakes the capture loop out of its inter-capture sleep.
    let nudge = Arc::new(tokio::sync::Notify::new());

    #[cfg(unix)]
    let config = crate::session::config::Config::load_or_warn();
    #[cfg(unix)]
    let clipboard_forward = clipboard_forward_enabled(config.tmux.clipboard, read_only);
    // The agent surface renders from the shared VT grid when one arms (the native TUI
    // preview shares it).
    #[cfg(unix)]
    let vt_acquired = if transport == LiveTransport::Grid && config.tmux.vt_live {
        let name = tmux_name.clone();
        tokio::task::spawn_blocking(move || {
            let deadline = crate::tmux::TmuxCommandDeadline::new();
            crate::tmux::vt::VtChannel::acquire_with_deadline(&name, &deadline)
        })
        .await
        .ok()
    } else {
        None
    };
    #[cfg(unix)]
    let vt_pipe_owned = matches!(
        vt_acquired,
        Some(Err(crate::tmux::vt::VtUnavailable::PipeOwned))
    );
    #[cfg(unix)]
    let vt = vt_acquired.and_then(Result::ok);
    // The grid this socket renders from. The capture loop fills it when a
    // take-over lets a socket that opened on the fallback arm one; resizes
    // read it to reseed that grid.
    #[cfg(unix)]
    let vt_slot = Arc::new(std::sync::Mutex::new(vt.clone()));
    #[cfg(not(unix))]
    let _ = transport;
    // Snapshot surfaces arm a raw observer that builds no grid. It carries OSC 52
    // and wakes the capture loop on pane output, so an idle pane is not polled.
    #[cfg(unix)]
    let observer_wanted = transport == LiveTransport::Snapshot || clipboard_forward;
    #[cfg(unix)]
    let osc52 = if observer_wanted && vt.is_none() {
        let name = tmux_name.clone();
        tokio::task::spawn_blocking(move || crate::tmux::vt::Osc52Channel::acquire(&name))
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let input = Arc::new(if observing {
        input
    } else {
        input.capture_input_channel()
    });
    let (mut ws_sender, mut ws_receiver) = socket.split();

    // Frames and pings funnel through one channel so the sender task is
    // the only writer on the socket.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(8);

    // Capture loop.
    let capture_settings = Arc::clone(&settings);
    let capture_nudge = Arc::clone(&nudge);
    let capture_tx = out_tx.clone();
    let capture_tmux = tmux_name.clone();
    let capture_owner = owner_id.clone();
    #[cfg(unix)]
    let mut capture_osc52 = osc52;
    #[cfg(unix)]
    let mut capture_vt = vt.clone();
    #[cfg(unix)]
    let capture_slot = Arc::clone(&vt_slot);
    let capture_stop = shutdown.child_token();
    let capture_cancelled = capture_stop.clone();
    let capture_task = tokio::spawn(async move {
        #[cfg(unix)]
        let mut osc52_seen = capture_osc52
            .as_ref()
            .map_or(0, |source| source.clipboard_sequence());
        #[cfg(unix)]
        let mut vt_clipboard_seen = capture_vt.as_ref().map_or(0, |ch| ch.clipboard_sequence());
        // This connection's own change receiver.
        #[cfg(unix)]
        let mut vt_rx = capture_vt.as_ref().map(|ch| ch.subscribe());
        // Opened on the fallback because another process held the pipe: taking
        // the size lock may let this socket arm the grid.
        #[cfg(unix)]
        let rearm_eligible = vt_pipe_owned;
        #[cfg(unix)]
        let mut vt_pipe_owned = vt_pipe_owned;
        // The grid in `capture_vt` came from a re-arm, so losing the lock releases it.
        #[cfg(unix)]
        let mut rearmed_vt = false;
        #[cfg(unix)]
        let mut last_grid_rearm = Instant::now() - GRID_REARM_RETRY;
        #[cfg(unix)]
        let mut last_observer_try = Instant::now();
        // Output of the snapshot observer; `None` polls. While it is live, a cycle
        // that is not `dirty` skips the capture and only runs maintenance.
        #[cfg(unix)]
        let mut output_rx = capture_osc52.as_ref().map(|ch| ch.subscribe_output());
        #[cfg(unix)]
        let mut dirty = true;
        #[cfg(unix)]
        let mut wake = Wake::Timeout;
        // Pane 0 of the snapshot path, re-resolved after a failed capture.
        #[cfg(unix)]
        let mut pane0: Option<String> = None;
        // Size of pane 0 at the last answered probe, to catch a resize that
        // produces no pane output.
        #[cfg(unix)]
        let mut pane_size: Option<(u16, u16)> = None;
        let mut pane_history: Option<u32> = None;
        // Pane count of the window, re-probed at most once per PANE_COUNT_PROBE_INTERVAL
        // while the grid path or the snapshot observer is in use.
        #[cfg(unix)]
        let mut pane_count: (Option<u16>, Instant) =
            (None, Instant::now() - PANE_COUNT_PROBE_INTERVAL);
        #[cfg(unix)]
        let mut first_publish_wait_started: Option<Instant> = None;
        let mut last_published: Option<(String, Option<crate::tmux::PaneCursor>, Vec<u32>)> = None;
        // Announced on the first frame and whenever it flips, so a client can
        // report the transport rather than infer it.
        let mut announced_transport: Option<(bool, Option<LiveTransportReason>)> = None;
        // Patch baseline.
        let mut last_sent: Option<(Vec<String>, u32)> = None;
        let mut seq: u64 = 0;
        let mut stats = LiveStats::default();
        // Created on the first frame after the client advertises deflate;
        // lives for the connection so the dictionary spans frames.
        let mut deflater: Option<FrameDeflater> = None;
        let mut dead_probes: u32 = 0;
        let mut last_reassert = std::time::Instant::now() - REASSERT_MIN_INTERVAL;
        #[cfg(unix)]
        let mut last_grid_resync = Instant::now() - GRID_RESYNC_RETRY;
        let mut reassert_guard = ReassertGuard::new(STUCK_REASSERT_RETRY);
        let mut last_heartbeat = std::time::Instant::now() - SIZE_OWNER_HEARTBEAT;
        let mut last_reclaim = std::time::Instant::now() - SIZE_OWNER_HEARTBEAT;
        let mut last_holder_check = std::time::Instant::now();
        loop {
            if capture_cancelled.is_cancelled() {
                break;
            }
            // Whatever demoted this socket, a re-armed grid is not its to keep.
            // Other viewers keep their own handles.
            #[cfg(unix)]
            if rearmed_vt && !capture_settings.is_owner.load(Ordering::Relaxed) {
                capture_vt = None;
                vt_rx = None;
                // Drop outside the guard so channel teardown does not run under the mutex.
                let released = capture_slot.lock().unwrap().take();
                drop(released);
                rearmed_vt = false;
            }
            // A take-over freed the pipe another process held when this socket
            // opened: arm the grid here rather than make the client reconnect,
            // which would release the lock it just took.
            #[cfg(unix)]
            if rearm_eligible
                && capture_vt.is_none()
                && capture_settings.is_owner.load(Ordering::Relaxed)
                && capture_settings.grid_rearm_pending()
                && last_grid_rearm.elapsed() >= GRID_REARM_RETRY
            {
                let name = capture_tmux.clone();
                let who = capture_owner.clone();
                #[cfg(test)]
                let hook = test_hooks.rearm.clone();
                let armed = tokio::task::spawn_blocking(move || {
                    let session = crate::tmux::Session::from_name(&name);
                    if !session.refresh_size_owner(&who) {
                        return Rearm::LockLost;
                    }
                    let deadline = crate::tmux::TmuxCommandDeadline::new();
                    match crate::tmux::vt::VtChannel::acquire_with_deadline(&name, &deadline) {
                        Ok(ch) => {
                            #[cfg(test)]
                            if let Some(hook) = hook.as_ref() {
                                hook();
                            }
                            if session.refresh_size_owner(&who) {
                                Rearm::Armed(ch)
                            } else {
                                Rearm::LockLost
                            }
                        }
                        Err(_) => Rearm::Retry,
                    }
                })
                .await;
                last_grid_rearm = Instant::now();
                match armed {
                    Ok(Rearm::Armed(ch)) => {
                        vt_clipboard_seen = ch.clipboard_sequence();
                        vt_rx = Some(ch.subscribe());
                        *capture_slot.lock().unwrap() = Some(Arc::clone(&ch));
                        capture_vt = Some(ch);
                        vt_pipe_owned = false;
                        rearmed_vt = true;
                        // A fresh seed gets the same settle wait as a socket that opened on it.
                        last_published = None;
                        first_publish_wait_started = None;
                    }
                    Ok(Rearm::LockLost) => {
                        capture_settings.is_owner.store(false, Ordering::Relaxed);
                        send_size_owner(
                            &capture_tx,
                            &capture_settings,
                            &capture_tmux,
                            false,
                            &capture_owner,
                        )
                        .await;
                    }
                    _ => {}
                }
            }
            // The grid serves single-pane windows within its scrollback depth;
            // a split window is composited from capture-pane.
            #[cfg(unix)]
            let live_grid = capture_vt.as_ref().filter(|ch| ch.is_alive()).cloned();
            // A resize whose reseed did not land left the parser at the old geometry.
            #[cfg(unix)]
            if last_grid_resync.elapsed() >= GRID_RESYNC_RETRY
                && live_grid
                    .as_ref()
                    .is_some_and(|ch| ch.grid_resync_pending())
            {
                let name = capture_tmux.clone();
                let who = capture_owner.clone();
                let is_owner = capture_settings.is_owner.load(Ordering::Relaxed);
                let ch = live_grid.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let deadline = crate::tmux::TmuxCommandDeadline::new();
                    retry_pending_resync(&name, &who, is_owner, ch.as_deref(), &deadline);
                })
                .await;
                // Throttle from the end of the attempt.
                last_grid_resync = Instant::now();
            }

            // A dead observer is released so the retry below can re-arm it.
            #[cfg(unix)]
            if capture_osc52.as_ref().is_some_and(|ch| !ch.is_alive()) {
                output_rx = None;
                if let Some(dead) = capture_osc52.take() {
                    let _ = tokio::task::spawn_blocking(move || {
                        dead.shutdown_with_deadline(&crate::tmux::TmuxCommandDeadline::new());
                    })
                    .await;
                }
            }
            // A leftover pipe refuses the guarded arm until the pane next writes.
            #[cfg(unix)]
            if observer_retry_due(
                transport == LiveTransport::Snapshot,
                capture_vt.is_none() && capture_osc52.is_none(),
                last_observer_try.elapsed(),
            ) {
                last_observer_try = Instant::now();
                let name = capture_tmux.clone();
                capture_osc52 = tokio::task::spawn_blocking(move || {
                    crate::tmux::vt::Osc52Channel::acquire(&name)
                })
                .await
                .ok()
                .flatten();
                if let Some(ch) = capture_osc52.as_ref() {
                    osc52_seen = ch.clipboard_sequence();
                    output_rx = Some(ch.subscribe_output());
                    dirty = true;
                }
            }
            #[cfg(unix)]
            let idle_frame = {
                dirty |= last_published.is_none()
                    || dead_probes > 0
                    || capture_settings.force_full.load(Ordering::Relaxed)
                    || capture_settings
                        .resize_settle_until_ms
                        .load(Ordering::Relaxed)
                        != 0;
                let due = capture_due(
                    pane_observed(output_rx.is_some(), pane_count.0),
                    dirty,
                    wake,
                );
                wake = Wake::Timeout;
                if due {
                    if let Some(rx) = output_rx.as_mut() {
                        rx.borrow_and_update();
                    }
                    None
                } else {
                    last_published.clone()
                }
            };

            let sample_started = std::time::Instant::now();
            let lines = capture_settings.window_lines.load(Ordering::Relaxed);

            // Fetch tmux's authoritative rendered cells.
            let outcome: CaptureOutcome;
            #[cfg(unix)]
            let mut grid_frame = false;
            // An idle cycle skips the capture and stays out of the sample stats.
            #[cfg(unix)]
            let idle_cycle;
            #[cfg(not(unix))]
            let idle_cycle = false;
            // Set from the sample itself, not from a later hold check.
            #[cfg(unix)]
            let mut grid_incomplete = false;
            if let Some(observation) = observation.as_ref() {
                #[cfg(unix)]
                {
                    idle_cycle = false;
                }
                let observation = Arc::clone(observation);
                outcome = match tokio::task::spawn_blocking(move || observation.sample(lines)).await
                {
                    Ok(Ok((content, cursor))) => CaptureOutcome::Frame(content, cursor, Vec::new()),
                    _ => {
                        let _ = capture_tx
                            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: CLOSE_CODE_TRY_AGAIN_LATER,
                                reason: "observation_unavailable".into(),
                            })))
                            .await;
                        break;
                    }
                };
            } else {
                #[cfg(unix)]
                {
                    if (live_grid.is_some()
                        || vt_pipe_owned
                        || output_rx.is_some()
                        || pane0.is_some())
                        && pane_count.1.elapsed() >= PANE_COUNT_PROBE_INTERVAL
                    {
                        let name = capture_tmux.clone();
                        // Advance the probe clock even on failure, or a tmux that cannot answer
                        // would be re-forked on every capture cycle instead of once a second.
                        let probed = tokio::task::spawn_blocking(move || window_pane_probe(&name))
                            .await
                            .ok()
                            .flatten();
                        pane_count = (
                            probed.as_ref().map(|p| p.count).or(pane_count.0),
                            Instant::now(),
                        );
                        // A moved pane keeps its id and stays capturable, so the cached
                        // target and the observer are rebound when pane 0 changes.
                        if let Some(probe) = probed {
                            if changed(pane_size, probe.size)
                                || changed(pane_history, probe.history)
                            {
                                dirty = true;
                            }
                            pane_size = Some(probe.size);
                            pane_history = Some(probe.history);
                            if pane0.as_deref().is_some_and(|p| p != probe.pane0) {
                                pane0 = None;
                                dirty = true;
                            }
                            if capture_osc52
                                .as_ref()
                                .is_some_and(|ch| ch.target() != probe.pane0)
                            {
                                let old = capture_osc52.take();
                                let name = capture_tmux.clone();
                                capture_osc52 = tokio::task::spawn_blocking(move || {
                                    if let Some(old) = old {
                                        old.shutdown_with_deadline(
                                            &crate::tmux::TmuxCommandDeadline::new(),
                                        );
                                    }
                                    crate::tmux::vt::Osc52Channel::acquire(&name)
                                })
                                .await
                                .ok()
                                .flatten();
                                osc52_seen = capture_osc52
                                    .as_ref()
                                    .map_or(0, |ch| ch.clipboard_sequence());
                                output_rx = capture_osc52.as_ref().map(|ch| ch.subscribe_output());
                                dirty = true;
                            }
                        } else {
                            // An unanswered probe leaves the cached pane unverified, so
                            // re-resolve it through the session.
                            pane0 = None;
                            dirty = true;
                        }
                    }
                    let captured = idle_frame.is_none();
                    idle_cycle = !captured;
                    outcome = match (idle_frame, live_grid) {
                        (Some((content, cursor, wrapped)), _) => {
                            CaptureOutcome::Frame(content, cursor, wrapped)
                        }
                        (None, Some(ch)) if grid_transport_eligible(pane_count.0, lines) => {
                            grid_frame = true;
                            match tokio::task::spawn_blocking(move || {
                                let deadline = crate::tmux::TmuxCommandDeadline::new();
                                ch.sample_with_deadline(lines, &deadline)
                            })
                            .await
                            {
                                Ok(sample) => {
                                    grid_incomplete = sample.incomplete;
                                    CaptureOutcome::Frame(
                                        sample.content,
                                        sample.cursor,
                                        sample.wrapped,
                                    )
                                }
                                Err(_) => break,
                            }
                        }
                        (None, _) => {
                            let name = capture_tmux.clone();
                            let mut cached = pane0.take();
                            let joined = tokio::task::spawn_blocking(move || {
                                let result = crate::tmux::Session::from_name(&name)
                                    .capture_window_with_wraps_cached(lines, &mut cached);
                                (result, cached)
                            })
                            .await;
                            let Ok((result, cached)) = joined else { break };
                            pane0 = cached;
                            match result {
                                Ok(capture)
                                    if !capture.content.is_empty()
                                        || capture
                                            .cursor
                                            .as_ref()
                                            .is_some_and(|c| c.position_reliable) =>
                                {
                                    CaptureOutcome::Frame(
                                        capture.content,
                                        capture.cursor,
                                        capture.wrapped,
                                    )
                                }
                                Ok(_) => CaptureOutcome::Dead,
                                Err(_) => break,
                            }
                        }
                    };
                    // Output that raced the capture needs another one.
                    if captured {
                        dirty = output_rx
                            .as_ref()
                            .is_some_and(|rx| rx.has_changed().unwrap_or(true));
                    }
                }
                #[cfg(not(unix))]
                {
                    let name = capture_tmux.clone();
                    outcome = match tokio::task::spawn_blocking(move || {
                        crate::tmux::Session::from_name(&name)
                            .capture_window_with_wraps_cached(lines, &mut None)
                    })
                    .await
                    {
                        Ok(Ok(capture))
                            if !capture.content.is_empty()
                                || capture.cursor.as_ref().is_some_and(|c| c.position_reliable) =>
                        {
                            CaptureOutcome::Frame(capture.content, capture.cursor, capture.wrapped)
                        }
                        Ok(Ok(_)) => CaptureOutcome::Dead,
                        _ => break,
                    };
                }
            }

            #[cfg(test)]
            let _cycle_witness = CaptureCycleWitness(
                if test_hooks.witness_cycles {
                    capture_tx.clone().reserve_owned().await.ok()
                } else {
                    None
                },
                {
                    #[cfg(unix)]
                    {
                        grid_frame
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                },
                {
                    #[cfg(unix)]
                    {
                        capture_vt
                            .as_ref()
                            .is_some_and(|ch| ch.seed_age() >= FRESH_SEED_MAX_AGE)
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                },
            );
            if !idle_cycle {
                stats.samples += 1;
                stats.sample_micros += sample_started.elapsed().as_micros() as u64;
            }

            match outcome {
                CaptureOutcome::Frame(content, cursor, wrapped) => {
                    dead_probes = 0;
                    let cursor = cursor.filter(|c| c.position_reliable);
                    // Keep the size-owner lock alive while we hold it, and
                    // notice promptly if another client took over (then we
                    // demote ourselves to a read-only viewer).
                    if !read_only
                        && capture_settings.is_owner.load(Ordering::Relaxed)
                        && last_heartbeat.elapsed() >= SIZE_OWNER_HEARTBEAT
                    {
                        last_heartbeat = std::time::Instant::now();
                        let name = capture_tmux.clone();
                        let who = capture_owner.clone();
                        let still_owner = tokio::task::spawn_blocking(move || {
                            crate::tmux::Session::from_name(&name).refresh_size_owner(&who)
                        })
                        .await
                        .unwrap_or(false);
                        if !still_owner {
                            capture_settings.is_owner.store(false, Ordering::Relaxed);
                            send_size_owner(
                                &capture_tx,
                                &capture_settings,
                                &capture_tmux,
                                false,
                                &capture_owner,
                            )
                            .await;
                        }
                    }
                    // Auto-reclaim.
                    else if !read_only
                        && !capture_settings.is_owner.load(Ordering::Relaxed)
                        && capture_settings.fast.load(Ordering::Relaxed)
                        && last_reclaim.elapsed() >= SIZE_OWNER_HEARTBEAT
                    {
                        let cols = capture_settings.screen_cols.load(Ordering::Relaxed) as u16;
                        let rows = capture_settings.screen_rows.load(Ordering::Relaxed) as u16;
                        if cols > 0 && rows > 0 {
                            last_reclaim = std::time::Instant::now();
                            let name = capture_tmux.clone();
                            let who = capture_owner.clone();
                            #[cfg(unix)]
                            let reclaim_vt = capture_vt.clone();
                            let claimed = tokio::task::spawn_blocking(move || {
                                let session = crate::tmux::Session::from_name(&name);
                                if !session.claim_size_owner(&who, SIZE_OWNER_TTL) {
                                    return false;
                                }
                                #[cfg(unix)]
                                let owned = resize_and_reseed(
                                    &session,
                                    &who,
                                    reclaim_vt.as_deref(),
                                    cols,
                                    rows,
                                );
                                #[cfg(not(unix))]
                                let owned = resize_and_reseed(&session, &who, cols, rows);
                                owned
                            })
                            .await
                            .unwrap_or(false);
                            // This resize moves the pane like any other the
                            // owner drives, so it owes the same settle window.
                            capture_settings.record_owner_resize(claimed);
                            #[cfg(unix)]
                            {
                                dirty = true;
                            }
                            if claimed {
                                capture_settings.is_owner.store(true, Ordering::Relaxed);
                                #[cfg(unix)]
                                if rearm_eligible && capture_vt.is_none() {
                                    capture_settings.request_grid_rearm();
                                }
                                last_heartbeat = std::time::Instant::now();
                                send_size_owner(
                                    &capture_tx,
                                    &capture_settings,
                                    &capture_tmux,
                                    true,
                                    &capture_owner,
                                )
                                .await;
                            }
                        }
                    }
                    if !read_only
                        && !capture_settings.is_owner.load(Ordering::Relaxed)
                        && last_holder_check.elapsed() >= SIZE_OWNER_HEARTBEAT
                    {
                        last_holder_check = std::time::Instant::now();
                        refresh_size_holder(
                            &capture_tx,
                            &capture_settings,
                            &capture_tmux,
                            &capture_owner,
                        )
                        .await;
                    }
                    // Only the owner drives the window size.
                    if !read_only && capture_settings.is_owner.load(Ordering::Relaxed) {
                        if let Some(c) = cursor.as_ref() {
                            let want_cols =
                                capture_settings.screen_cols.load(Ordering::Relaxed) as u16;
                            let want_rows =
                                capture_settings.screen_rows.load(Ordering::Relaxed) as u16;
                            let drifted = want_cols > 0
                                && want_rows > 0
                                && c.pane_width > 0
                                && (c.pane_width != want_cols || c.pane_height != want_rows);
                            let geom = DriftGeometry {
                                want_cols,
                                want_rows,
                                pane_cols: c.pane_width,
                                pane_rows: c.pane_height,
                            };
                            // Re-assert only for a genuine, not-yet-proven-stuck drift.
                            if drifted
                                && last_reassert.elapsed() >= REASSERT_MIN_INTERVAL
                                && reassert_guard.should_reassert(geom, std::time::Instant::now())
                            {
                                last_reassert = std::time::Instant::now();
                                warn!(
                                    target: "terminal.ws",
                                    tmux = %capture_tmux,
                                    kind = "live",
                                    pane_cols = c.pane_width,
                                    pane_rows = c.pane_height,
                                    want_cols,
                                    want_rows,
                                    "pane drifted from live owner's grid; re-asserting"
                                );
                                // Verified resize.
                                let name = capture_tmux.clone();
                                let who = capture_owner.clone();
                                #[cfg(unix)]
                                let reassert_vt = capture_vt.clone();
                                let still_owner = tokio::task::spawn_blocking(move || {
                                    let session = crate::tmux::Session::from_name(&name);
                                    #[cfg(unix)]
                                    let owned = resize_and_reseed(
                                        &session,
                                        &who,
                                        reassert_vt.as_deref(),
                                        want_cols,
                                        want_rows,
                                    );
                                    #[cfg(not(unix))]
                                    let owned =
                                        resize_and_reseed(&session, &who, want_cols, want_rows);
                                    owned
                                })
                                .await
                                .unwrap_or(false);
                                capture_settings.record_owner_resize(still_owner);
                                #[cfg(unix)]
                                {
                                    dirty = true;
                                }
                                if !still_owner {
                                    capture_settings.is_owner.store(false, Ordering::Relaxed);
                                    send_size_owner(
                                        &capture_tx,
                                        &capture_settings,
                                        &capture_tmux,
                                        false,
                                        &capture_owner,
                                    )
                                    .await;
                                }
                            }
                            if !drifted {
                                // Pane matches the grid; drop any stuck target so
                                // the next genuine drift re-asserts immediately.
                                reassert_guard.reset();
                            }
                        }
                    }
                    #[cfg(unix)]
                    {
                        let clipboard = match (capture_osc52.as_ref(), capture_vt.as_ref()) {
                            (Some(source), _) => {
                                if source.is_alive() {
                                    source.refresh_owner_heartbeat();
                                }
                                source.clipboard_after(&mut osc52_seen)
                            }
                            (None, Some(ch)) => ch.clipboard_after(&mut vt_clipboard_seen),
                            (None, None) => None,
                        };
                        if clipboard_forward && capture_settings.is_owner.load(Ordering::Relaxed) {
                            if let Some(text) = clipboard {
                                if capture_tx
                                    .send(Message::Text(clipboard_json(&text).into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    // Post-resize settle.
                    let settle_until = capture_settings
                        .resize_settle_until_ms
                        .load(Ordering::Relaxed);
                    if settle_until != 0 {
                        let want = (
                            capture_settings.screen_cols.load(Ordering::Relaxed) as u16,
                            capture_settings.screen_rows.load(Ordering::Relaxed) as u16,
                        );
                        let have = cursor
                            .as_ref()
                            .map_or(want, |c| (c.pane_width, c.pane_height));
                        if resize_settle_holds(live_now_ms(), settle_until, want, have) {
                            stats.settle_held += 1;
                            wait_for_next(
                                &capture_settings,
                                &capture_nudge,
                                #[cfg(unix)]
                                vt_rx.as_mut(),
                                sample_started,
                                #[cfg(unix)]
                                grid_frame,
                            )
                            .await;
                            continue;
                        }
                        capture_settings
                            .resize_settle_until_ms
                            .store(0, Ordering::Relaxed);
                    }
                    // Mid-bracket grid (the app is inside a synchronized-output repaint, or
                    // a reseed just copied tmux's half-drawn cells).
                    #[cfg(unix)]
                    if grid_frame
                        && capture_vt
                            .as_ref()
                            .is_some_and(|ch| ch.grid_resync_pending())
                    {
                        stats.settle_held += 1;
                        wait_for_next(
                            &capture_settings,
                            &capture_nudge,
                            vt_rx.as_mut(),
                            sample_started,
                            grid_frame,
                        )
                        .await;
                        continue;
                    }
                    #[cfg(unix)]
                    if grid_frame
                        && (grid_incomplete
                            || capture_vt.as_ref().is_some_and(|ch| ch.sync_hold_active()))
                    {
                        stats.sync_held += 1;
                        wait_for_next(
                            &capture_settings,
                            &capture_nudge,
                            vt_rx.as_mut(),
                            sample_started,
                            grid_frame,
                        )
                        .await;
                        continue;
                    }
                    // First publish from a freshly seeded grid.
                    #[cfg(unix)]
                    if grid_frame && last_published.is_none() {
                        let fresh = capture_vt
                            .as_ref()
                            .is_some_and(|ch| ch.seed_age() < FRESH_SEED_MAX_AGE);
                        if fresh {
                            let started =
                                *first_publish_wait_started.get_or_insert_with(Instant::now);
                            let settled = capture_vt.as_ref().is_some_and(|ch| {
                                !ch.sync_hold_active()
                                    && ch.chunk_timing().is_some_and(|(since_last, _)| {
                                        since_last >= FIRST_PUBLISH_QUIET_MS
                                    })
                            });
                            if !settled
                                && started.elapsed()
                                    < Duration::from_millis(FIRST_PUBLISH_MAX_WAIT_MS)
                            {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                continue;
                            }
                        }
                    }
                    #[cfg(unix)]
                    let announce = (
                        grid_frame,
                        transport_reason(grid_frame, vt_pipe_owned, pane_count.0, lines),
                    );
                    if announced_transport != Some(announce) {
                        announced_transport = Some(announce);
                        // The two transports serialize the same screen from different
                        // sources, and carry their own scrollback depth with it.
                        last_sent = None;
                        if capture_tx
                            .send(Message::Text(transport_json(announce.0, announce.1).into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    let frame = (content, cursor, wrapped);
                    // A resync republishes even when the frame is unchanged.
                    let force_full = capture_settings.force_full.swap(false, Ordering::Relaxed);
                    if force_full || last_published.as_ref() != Some(&frame) {
                        seq += 1;
                        let lines = frame_lines(&frame.0);
                        let history = frame.1.as_ref().map_or(0, |c| c.history_size);
                        let alt = frame.1.as_ref().is_some_and(|c| c.alternate_on);
                        let patch = if capture_settings.patch.load(Ordering::Relaxed) && !force_full
                        {
                            last_sent.as_ref().and_then(|(prev, prev_history)| {
                                let shift = if alt {
                                    0
                                } else {
                                    history.saturating_sub(*prev_history) as usize
                                };
                                plan_patch(prev, &lines, shift).map(|changed| (changed, shift))
                            })
                        } else {
                            None
                        };
                        let json = match patch {
                            Some((changed, shift)) => {
                                stats.patches += 1;
                                patch_json(&changed, shift, seq, frame.1.as_ref(), &frame.2)
                            }
                            None => frame_json(&frame.0, frame.1.as_ref(), seq, &frame.2),
                        };
                        last_sent = Some((lines.iter().map(|l| l.to_string()).collect(), history));
                        stats.publishes += 1;
                        stats.bytes += json.len() as u64;
                        if deflater.is_none() && capture_settings.deflate.load(Ordering::Relaxed) {
                            deflater = Some(FrameDeflater::new());
                        }
                        let msg = match deflater.as_mut() {
                            Some(d) => match d.frame(&json) {
                                Some(bytes) => Message::Binary(bytes.into()),
                                None => {
                                    // Corrupt compressor state (not expected).
                                    deflater = None;
                                    capture_settings.deflate.store(false, Ordering::Relaxed);
                                    Message::Text(json.into())
                                }
                            },
                            None => Message::Text(json.into()),
                        };
                        if capture_tx.send(msg).await.is_err() {
                            break; // socket gone
                        }
                        last_published = Some(frame);
                    }
                }
                CaptureOutcome::Dead => {
                    // Pane looks gone, or capture-pane returned an empty frame.
                    // Require a few consecutive misses before declaring death so
                    // a transient tmux hiccup doesn't kill the connection.
                    dead_probes += 1;
                    if dead_probes >= 3 {
                        let _ = capture_tx
                            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: CLOSE_CODE_PTY_DEAD,
                                reason: "pty_dead".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }

            #[cfg(unix)]
            {
                let observed = pane_observed(output_rx.is_some(), pane_count.0);
                let idle_rx = output_rx.as_mut().filter(|_| observed && !dirty);
                wake = tokio::select! {
                    biased;
                    _ = capture_cancelled.cancelled() => break,
                    w = async {
                        match idle_rx {
                            Some(rx) => wait_for_activity(&capture_settings, &capture_nudge, rx, sample_started).await,
                            None => {
                                wait_for_next(
                                    &capture_settings,
                                    &capture_nudge,
                                    vt_rx.as_mut(),
                                    sample_started,
                                    grid_frame,
                                )
                                .await;
                                Wake::Timeout
                            }
                        }
                    } => w,
                };
            }
            #[cfg(not(unix))]
            tokio::select! {
                biased;
                _ = capture_cancelled.cancelled() => break,
                _ = wait_for_next(&capture_settings, &capture_nudge, sample_started) => {}
            }
        }
        debug!(
            target: "terminal.ws",
            tmux = %capture_tmux,
            kind = "live",
            publishes = stats.publishes,
            patches = stats.patches,
            bytes = stats.bytes,
            samples = stats.samples,
            avg_sample_us = stats.sample_micros / stats.samples.max(1),
            settle_held = stats.settle_held,
            sync_held = stats.sync_held,
            "live capture loop ended"
        );
    });

    // Sender task: sole socket writer; also emits keepalive pings.
    let send_stop = capture_stop.clone();
    let send_shutdown = shutdown.clone();
    let send_task = tokio::spawn(async move {
        let interrupted = tokio::select! {
            biased;
            _ = send_stop.cancelled() => true,
            _ = async {
                let mut ping = tokio::time::interval(PING_INTERVAL);
                ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let message = tokio::select! {
                        message = out_rx.recv() => match message {
                            Some(message) => message,
                            None => break,
                        },
                        _ = ping.tick() => Message::Ping(vec![].into()),
                    };
                    let closing = matches!(message, Message::Close(_));
                    if ws_sender.send(message).await.is_err() || closing {
                        break;
                    }
                }
            } => false,
        };
        if interrupted {
            let frame = axum::extract::ws::CloseFrame {
                code: if send_shutdown.is_cancelled() {
                    CLOSE_CODE_GOING_AWAY
                } else {
                    1000
                },
                reason: "connection closed".into(),
            };
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                ws_sender.send(Message::Close(Some(frame))),
            )
            .await;
        }
        send_stop.cancel();
    });

    // Recv loop: input bytes + control messages, until close/shutdown.
    loop {
        tokio::select! {
            biased;
            _ = capture_stop.cancelled() => break,
            msg = ws_receiver.next() => {
                match msg {
                    Some(Ok(Message::Binary(data))) => {
                        // Only the size owner may type; a non-owner is a
                        // read-only viewer until it explicitly takes over.
                        if data.is_empty()
                            || !input_allowed(read_only, settings.is_owner.load(Ordering::Relaxed))
                        {
                            continue;
                        }
                        let session = Arc::clone(&input);
                        let result = tokio::task::spawn_blocking(move || {
                            let bytes = pane_input_bytes(&session, &data);
                            session.send_live_raw_bytes(&bytes)
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.into()));
                        if let Err(error) = result {
                            reject_live_input(&out_tx, &capture_stop, &tmux_name, error).await;
                            break;
                        }
                        if let Some(wake) = &wake {
                            wake.request();
                        }
                        // Capture the echo promptly rather than waiting out
                        // the current sleep.
                        nudge.notify_one();
                    }
                    Some(Ok(Message::Text(text))) => {
                        let Ok(control) = serde_json::from_str::<LiveClientMessage>(&text) else {
                            continue;
                        };
                        match control {
                            LiveClientMessage::Resize { cols, rows } => {
                                if cols == 0 || rows == 0 {
                                    continue;
                                }
                                settings.screen_rows.store(rows as u64, Ordering::Relaxed);
                                settings.screen_cols.store(cols as u64, Ordering::Relaxed);
                                // Never let the capture window clip the screen.
                                let floor = rows as usize;
                                if settings.window_lines.load(Ordering::Relaxed) < floor {
                                    settings.window_lines.store(floor, Ordering::Relaxed);
                                }
                                if read_only {
                                    nudge.notify_one();
                                    continue;
                                }
                                // Claim the cross-process size-owner lock; only
                                // the owner resizes the shared window. A
                                // non-owner renders at the owner's grid until
                                // it sends `claim`.
                                let name = tmux_name.clone();
                                let who = owner_id.clone();
                                #[cfg(unix)]
                                let resize_vt = vt_slot.lock().unwrap().clone();
                                let owned = tokio::task::spawn_blocking(move || {
                                    let session = crate::tmux::Session::from_name(&name);
                                    if !session.claim_size_owner(&who, SIZE_OWNER_TTL) {
                                        return false;
                                    }
                                    #[cfg(unix)]
                                    let owned = resize_and_reseed(
                                        &session,
                                        &who,
                                        resize_vt.as_deref(),
                                        cols,
                                        rows,
                                    );
                                    #[cfg(not(unix))]
                                    let owned = resize_and_reseed(&session, &who, cols, rows);
                                    owned
                                })
                                .await
                                .unwrap_or(false);
                                settings.record_owner_resize(owned);
                                settings.is_owner.store(owned, Ordering::Relaxed);
                                #[cfg(unix)]
                                if owned && vt_pipe_owned {
                                    settings.request_grid_rearm();
                                }
                                send_size_owner(&out_tx, &settings, &tmux_name, owned, &owner_id).await;
                                nudge.notify_one();
                            }
                            LiveClientMessage::Window { lines } => {
                                let floor = (settings.screen_rows.load(Ordering::Relaxed) as usize)
                                    .max(DEFAULT_WINDOW_LINES);
                                let clamped = lines.clamp(floor, MAX_WINDOW_LINES);
                                settings.window_lines.store(clamped, Ordering::Relaxed);
                                nudge.notify_one();
                            }
                            LiveClientMessage::Cadence { fast } => {
                                settings.fast.store(fast, Ordering::Relaxed);
                                if fast {
                                    nudge.notify_one();
                                }
                            }
                            LiveClientMessage::ClaimIfVacant => {
                                if read_only {
                                    send_size_owner(&out_tx, &settings, &tmux_name, false, &owner_id).await;
                                    continue;
                                }
                                // A keyboard-open mobile pane intentionally postpones its
                                // first resize so it never sends keyboard-shrunk rows to
                                // tmux.
                                let name = tmux_name.clone();
                                let who = owner_id.clone();
                                let owned = tokio::task::spawn_blocking(move || {
                                    crate::tmux::Session::from_name(&name)
                                        .claim_size_owner(&who, SIZE_OWNER_TTL)
                                })
                                .await
                                .unwrap_or(false);
                                settings.is_owner.store(owned, Ordering::Relaxed);
                                #[cfg(unix)]
                                if owned && vt_pipe_owned {
                                    settings.request_grid_rearm();
                                }
                                send_size_owner(&out_tx, &settings, &tmux_name, owned, &owner_id).await;
                                nudge.notify_one();
                            }
                            LiveClientMessage::Claim => {
                                if read_only {
                                    send_size_owner(&out_tx, &settings, &tmux_name, false, &owner_id).await;
                                    continue;
                                }
                                // Explicit take-over.
                                let name = tmux_name.clone();
                                let who = owner_id.clone();
                                let cols = settings.screen_cols.load(Ordering::Relaxed) as u16;
                                let rows = settings.screen_rows.load(Ordering::Relaxed) as u16;
                                #[cfg(unix)]
                                let claim_vt = vt_slot.lock().unwrap().clone();
                                let (owned, resized) = tokio::task::spawn_blocking(move || {
                                    let session = crate::tmux::Session::from_name(&name);
                                    if !session.steal_size_owner(&who) {
                                        return (false, false);
                                    }
                                    if cols == 0 || rows == 0 {
                                        return (true, false);
                                    }
                                    #[cfg(unix)]
                                    let owned = resize_and_reseed(
                                        &session,
                                        &who,
                                        claim_vt.as_deref(),
                                        cols,
                                        rows,
                                    );
                                    #[cfg(not(unix))]
                                    let owned = resize_and_reseed(&session, &who, cols, rows);
                                    (owned, owned)
                                })
                                .await
                                .unwrap_or((false, false));
                                settings.record_owner_resize(resized);
                                settings.is_owner.store(owned, Ordering::Relaxed);
                                #[cfg(unix)]
                                if owned && vt_pipe_owned {
                                    settings.request_grid_rearm();
                                }
                                send_size_owner(&out_tx, &settings, &tmux_name, owned, &owner_id).await;
                                nudge.notify_one();
                            }
                            LiveClientMessage::Caps { deflate, patch } => {
                                // Set-once.
                                if deflate {
                                    settings.deflate.store(true, Ordering::Relaxed);
                                }
                                if patch {
                                    settings.patch.store(true, Ordering::Relaxed);
                                }
                            }
                            LiveClientMessage::Paste { text, submit } => {
                                if !input_allowed(read_only, settings.is_owner.load(Ordering::Relaxed)) {
                                    continue;
                                }
                                let text = paste_payload(text, submit);
                                if text.is_empty() {
                                    continue;
                                }
                                let session = Arc::clone(&input);
                                let requests = wake.as_ref().map(|wake| wake.requests.clone());
                                // Awaited like binary input, so it lands after earlier keystrokes.
                                let result = tokio::task::spawn_blocking(move || {
                                    deliver_paste(&session, &text, submit, enter_delay_ms, || {
                                        if let Some(requests) = requests {
                                            let _ = requests.try_send(());
                                        }
                                    })
                                })
                                .await
                                .unwrap_or_else(|error| Err(error.into()));
                                if let Err(error) = result {
                                    reject_live_input(&out_tx, &capture_stop, &tmux_name, error).await;
                                    break;
                                }
                                nudge.notify_one();
                            }
                            LiveClientMessage::Resync => {
                                settings.force_full.store(true, Ordering::Relaxed);
                                nudge.notify_one();
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {} // Ping/Pong handled by axum
                    Some(Err(e)) => {
                        debug!(target: "terminal.ws", tmux = %tmux_name, kind = "live", "ws recv error: {}", e);
                        break;
                    }
                }
            }
        }
    }

    capture_stop.cancel();
    let _ = capture_task.await;
    drop(out_tx);
    let _ = send_task.await;
    if let Some(wake) = wake {
        wake.stop().await;
    }

    // Release only this viewer's size lease. The last owner restores
    // window-size latest; another viewer's lease remains untouched.
    if !observing {
        let name = tmux_name.clone();
        let who = owner_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::tmux::Session::from_name(&name).release_size_owner(&who);
        })
        .await;
    }
    debug!(target: "terminal.ws", tmux = %tmux_name, kind = "live", "live ws closed");
}

/// Serialize one snapshot frame. `rows` (pane height) and `history`
/// (scrollback line count) ride at the top level: the client sizes its
/// virtual scroll spacer off `history` and slices the live screen off
/// the content's last `rows` lines, independent of cursor visibility.
/// Per-connection counters, logged when the capture loop ends.
#[derive(Default)]
struct LiveStats {
    /// Every message that carried content, full frames and patches alike.
    publishes: u64,
    patches: u64,
    bytes: u64,
    samples: u64,
    sample_micros: u64,
    settle_held: u64,
    sync_held: u64,
}

/// Number of panes in the session's first window, or `None` if tmux could
/// not answer.
#[cfg(unix)]
fn window_pane_probe(tmux_name: &str) -> Option<PaneProbe> {
    let target = format!("={tmux_name}:^");
    let mut command = crate::tmux::tmux_command();
    command.args([
        "list-panes",
        "-t",
        &target,
        "-F",
        "#{pane_index} #{pane_id} #{pane_width} #{pane_height} #{history_size}",
    ]);
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    let out = deadline.run(&mut command).ok()?;
    if !out.status.success() {
        return None;
    }
    parse_pane_probe(&String::from_utf8_lossy(&out.stdout))
}

/// The session's first window: its pane count, the id of its lowest pane and
/// that pane's (width, height) and scrollback line count. A resize or a
/// `clear-history` changes a capture with no pane output, so both are probed.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct PaneProbe {
    count: u16,
    pane0: String,
    size: (u16, u16),
    history: u32,
}

/// A value differing from a previously probed one means the pane changed.
#[cfg(unix)]
fn changed<T: PartialEq>(previous: Option<T>, now: T) -> bool {
    previous.is_some_and(|p| p != now)
}

#[cfg(unix)]
fn parse_pane_probe(stdout: &str) -> Option<PaneProbe> {
    let panes: Vec<(u32, &str, (u16, u16), u32)> = stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?.parse().ok()?;
            let id = fields.next().filter(|id| id.starts_with('%'))?;
            let size = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
            let history = fields.next()?.parse().ok()?;
            Some((index, id, size, history))
        })
        .collect();
    let (_, pane0, size, history) = panes.iter().min_by_key(|(index, ..)| *index)?;
    Some(PaneProbe {
        count: u16::try_from(panes.len()).ok()?,
        pane0: (*pane0).to_string(),
        size: *size,
        history: *history,
    })
}

/// Why an idle wait ended.
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wake {
    Timeout,
    Nudge,
    Output,
}

/// Whether a cycle must capture. A cycle woken only by the maintenance
/// ceiling on an observed pane skips it.
#[cfg(unix)]
fn capture_due(observed: bool, dirty: bool, wake: Wake) -> bool {
    !observed || dirty || wake != Wake::Timeout
}

/// Whether a missing observer is due another arming attempt. Only snapshot
/// viewers retry; a Grid viewer must not claim a lease the TUI just released.
#[cfg(unix)]
fn observer_retry_due(snapshot: bool, missing: bool, since_last: Duration) -> bool {
    snapshot && missing && since_last >= OBSERVER_RETRY
}

/// The observer pipes pane 0 only, so only a single-pane window is skippable.
#[cfg(unix)]
fn pane_observed(has_observer: bool, pane_count: Option<u16>) -> bool {
    has_observer && pane_count == Some(1)
}

/// Capture interval for a viewer: the grid ceiling, the fast cadence for a
/// screen-sized window, or the idle cadence.
fn capture_interval_ms(fast: bool, small_window: bool, grid_driven: bool) -> u64 {
    if grid_driven && fast {
        GRID_CEILING_MS
    } else if fast && small_window {
        CAPTURE_INTERVAL_FAST_MS
    } else {
        CAPTURE_INTERVAL_IDLE_MS
    }
}

/// Idle wait for an observed pane: no capture is due, so wake on pane output,
/// an input nudge, or the maintenance ceiling. Output wakes honor the viewer's
/// capture cadence; a nudge still wakes immediately.
#[cfg(unix)]
async fn wait_for_activity(
    settings: &LiveSettings,
    nudge: &tokio::sync::Notify,
    output: &mut tokio::sync::watch::Receiver<u64>,
    sample_started: Instant,
) -> Wake {
    let screen = (settings.screen_rows.load(Ordering::Relaxed) as usize).max(DEFAULT_WINDOW_LINES);
    let small_window = settings.window_lines.load(Ordering::Relaxed) <= screen * 4;
    let fast = settings.fast.load(Ordering::Relaxed);
    let floor = Duration::from_millis(
        capture_interval_ms(fast, small_window, false).max(FRAME_MIN_INTERVAL_MS),
    );
    let remaining = floor.saturating_sub(sample_started.elapsed());
    tokio::select! {
        _ = tokio::time::sleep(SIZE_OWNER_HEARTBEAT) => Wake::Timeout,
        _ = nudge.notified() => Wake::Nudge,
        _ = async {
            tokio::time::sleep(remaining).await;
            output.changed().await
        } => Wake::Output,
    }
}

/// Sleep until the next reason to sample: the cadence ceiling (death
/// detection, size-owner heartbeat), an input nudge, or, when a grid drives a
/// screen-sized window, the grid's own change signal. A wide window means a
/// client reading scrollback, so it keeps the big-frame throttle even on the
/// grid path; and no cycle runs faster than FRAME_MIN_INTERVAL_MS so a spewing
/// pane cannot push more than ~60 frames a second.
async fn wait_for_next(
    settings: &LiveSettings,
    nudge: &tokio::sync::Notify,
    #[cfg(unix)] vt_rx: Option<&mut tokio::sync::watch::Receiver<()>>,
    sample_started: Instant,
    #[cfg(unix)] grid_driven: bool,
) {
    let screen = (settings.screen_rows.load(Ordering::Relaxed) as usize).max(DEFAULT_WINDOW_LINES);
    let small_window = settings.window_lines.load(Ordering::Relaxed) <= screen * 4;
    #[cfg(not(unix))]
    let grid_driven = false;
    // A backgrounded tab or an inactive terminal asks for the idle cadence.
    // The grid path has to honor that too: left armed, its change signal would
    // wake this loop on every repaint and re-render the window for a viewer
    // nobody is looking at, which on a phone is battery and data. The input
    // nudge is unaffected, so typed echo still wakes immediately.
    let fast = settings.fast.load(Ordering::Relaxed);
    let ms = capture_interval_ms(fast, small_window, grid_driven);
    let since = sample_started.elapsed();
    let floor = Duration::from_millis(FRAME_MIN_INTERVAL_MS);
    if since < floor {
        tokio::time::sleep(floor - since).await;
    }
    #[cfg(unix)]
    {
        let grid_arm = grid_driven && small_window && fast;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
            _ = nudge.notified() => {}
            _ = async {
                match vt_rx {
                    Some(rx) => {
                        if rx.changed().await.is_err() {
                            std::future::pending::<()>().await
                        }
                    }
                    None => std::future::pending::<()>().await,
                }
            }, if grid_arm => {}
        }
    }
    #[cfg(not(unix))]
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
        _ = nudge.notified() => {}
    }
}

fn live_json(message: &LiveServerMessage) -> String {
    serde_json::to_string(message).expect("live wire messages serialize")
}

/// The geometry, cursor and mode fields every frame and patch carries.
fn frame_meta(cursor: Option<&crate::tmux::PaneCursor>, wrapped: &[u32]) -> LivePaneMeta {
    // The cursor is pane relative while composited content uses the window grid.
    let pane0 = cursor.and_then(|c| c.composite_pane0);
    let (origin_x, origin_y) = pane0.map_or((0, 0), |p| (p.left, p.top));
    LivePaneMeta {
        rows: cursor.map_or(0, |c| c.pane_height),
        history: cursor.map_or(0, |c| c.history_size),
        cursor: cursor.filter(|c| c.visible).map(|c| LiveCursor {
            x: c.x.saturating_add(origin_x),
            y: c.y.saturating_add(origin_y),
        }),
        // Full-screen (alternate-screen) mouse apps have no capturable scrollback; the client
        // forwards the wheel to the app instead of widening the capture window.
        alt_screen: cursor.is_some_and(|c| c.alternate_on),
        mouse: cursor.is_some_and(|c| c.mouse_tracking),
        mouse_sgr: cursor.is_some_and(|c| c.mouse_sgr),
        pane0: pane0.map(|p| LivePane0 {
            cols: p.width,
            rows: p.height,
            left: p.left,
            top: p.top,
        }),
        wrapped: wrapped.to_vec(),
    }
}

/// Serialize a row patch (see the module doc).
fn patch_json(
    changed: &[(usize, &str)],
    shift: usize,
    seq: u64,
    cursor: Option<&crate::tmux::PaneCursor>,
    wrapped: &[u32],
) -> String {
    live_json(&LiveServerMessage::Patch {
        seq,
        base: seq - 1,
        shift,
        lines: changed.iter().map(|(i, row)| (*i, (*row).into())).collect(),
        meta: frame_meta(cursor, wrapped),
    })
}

fn frame_json(
    content: &str,
    cursor: Option<&crate::tmux::PaneCursor>,
    seq: u64,
    wrapped: &[u32],
) -> String {
    live_json(&LiveServerMessage::Frame {
        seq,
        content: content.into(),
        meta: frame_meta(cursor, wrapped),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct NativeLiveInputFixture {
        storage: crate::session::Storage,
        instance: crate::session::Instance,
        pane: crate::tmux::test_helpers::TmuxTestSession,
        record: std::path::PathBuf,
        _directory: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl NativeLiveInputFixture {
        fn new(profile: &str, tool: bool) -> anyhow::Result<Self> {
            let storage = crate::session::Storage::new_unwatched(profile)?;
            let mut instance = crate::session::Instance::new("live raw input", "/tmp");
            instance.source_profile = profile.into();
            instance.lifecycle_generation = 7;
            instance.view = crate::session::View::Structured;
            instance.status = crate::session::Status::Stopped;
            instance.archived_at = Some(crate::time::Timestamp::now());
            storage.update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })?;
            let directory = tempfile::tempdir()?;
            let record = directory.path().join("input");
            let command = format!(
                "stty raw -echo; exec cat > {}",
                crate::session::environment::shell_escape_script_word(&record.to_string_lossy())
            );
            let pane = if tool {
                let terminal =
                    crate::tmux::ToolSession::new(&instance.id, &instance.title, "live-probe");
                let pane =
                    crate::tmux::test_helpers::TmuxTestSession::from_name(terminal.session_name());
                terminal.create_with_size(
                    "/tmp",
                    &command,
                    Some((80, 24)),
                    profile,
                    &instance.id,
                    "live-probe",
                )?;
                pane
            } else {
                let terminal = crate::tmux::TerminalSession::new(&instance.id, &instance.title)?;
                let pane = crate::tmux::test_helpers::TmuxTestSession::from_name(terminal.name());
                terminal.create_with_size("/tmp", Some(&command), Some((80, 24)), profile)?;
                pane
            };
            let target = crate::tmux::test_helpers::only_pane_id(pane.name());
            crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
            Ok(Self {
                storage,
                instance,
                pane,
                record,
                _directory: directory,
            })
        }

        fn wait_for_bytes(&self, expected: &[u8]) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let actual = std::fs::read(&self.record).expect("read native input record");
                if actual.len() >= expected.len() {
                    assert_eq!(actual, expected);
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "native input did not arrive: {actual:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pane_observed_table() {
        let cases = [
            (true, None, false),
            (true, Some(1), true),
            (true, Some(2), false),
            (false, Some(1), false),
        ];
        for (observer, count, expected) in cases {
            assert_eq!(
                pane_observed(observer, count),
                expected,
                "{observer} {count:?}"
            );
        }
    }

    #[test]
    fn capture_interval_ms_table() {
        // (fast, small_window, grid_driven, expected)
        let cases = [
            (true, true, true, GRID_CEILING_MS),
            (true, false, true, GRID_CEILING_MS),
            (true, true, false, CAPTURE_INTERVAL_FAST_MS),
            (true, false, false, CAPTURE_INTERVAL_IDLE_MS),
            (false, true, true, CAPTURE_INTERVAL_IDLE_MS),
            (false, true, false, CAPTURE_INTERVAL_IDLE_MS),
            (false, false, false, CAPTURE_INTERVAL_IDLE_MS),
        ];
        for (fast, small, grid, want) in cases {
            assert_eq!(
                capture_interval_ms(fast, small, grid),
                want,
                "{fast} {small} {grid}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn capture_is_skipped_only_for_an_idle_observed_pane() {
        let cases = [
            (false, false, Wake::Timeout, true),
            (true, false, Wake::Timeout, false),
            (true, true, Wake::Timeout, true),
            (true, false, Wake::Nudge, true),
            (true, false, Wake::Output, true),
        ];
        for (observed, dirty, wake, due) in cases {
            assert_eq!(
                capture_due(observed, dirty, wake),
                due,
                "{observed} {dirty} {wake:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn observer_retry_waits_out_its_interval_and_stops_once_armed() {
        let cases = [
            (true, true, OBSERVER_RETRY, true),
            (true, true, OBSERVER_RETRY - Duration::from_millis(1), false),
            (true, false, OBSERVER_RETRY * 2, false),
            (false, true, OBSERVER_RETRY * 2, false),
        ];
        for (snapshot, missing, since_last, due) in cases {
            assert_eq!(
                observer_retry_due(snapshot, missing, since_last),
                due,
                "{snapshot} {missing} {since_last:?}"
            );
        }
    }

    #[test]
    fn input_needs_a_writable_owner() {
        for (read_only, is_owner, allowed) in [
            (false, true, true),
            (false, false, false),
            (true, true, false),
            (true, false, false),
        ] {
            assert_eq!(
                input_allowed(read_only, is_owner),
                allowed,
                "{read_only} {is_owner}"
            );
        }
    }

    #[test]
    fn paste_message_parses_and_sanitizes_its_payload() {
        let cases: &[(&str, &str, bool, &str)] = &[
            (r#"{"type":"paste","text":"a\nb"}"#, "a\nb", false, "a\nb"),
            (
                r#"{"type":"paste","text":"x\u001b[201~y\n","submit":true}"#,
                "x\x1b[201~y\n",
                true,
                "xy",
            ),
            (
                r#"{"type":"paste","text":"text\n\u001b[201~","submit":true}"#,
                "text\n\x1b[201~",
                true,
                "text",
            ),
            (
                r#"{"type":"paste","text":"\u001b[200~pasted\u001b[201~","submit":false}"#,
                "\x1b[200~pasted\x1b[201~",
                false,
                "pasted",
            ),
            (
                r#"{"type":"paste","text":"line\r\n\n","submit":false}"#,
                "line\r\n\n",
                false,
                "line\r\n\n",
            ),
            (
                r#"{"type":"paste","text":"\n","submit":true}"#,
                "\n",
                true,
                "",
            ),
        ];
        for (json, want_text, want_submit, want_payload) in cases {
            let Ok(LiveClientMessage::Paste { text, submit }) =
                serde_json::from_str::<LiveClientMessage>(json)
            else {
                panic!("{json} did not parse as paste");
            };
            assert_eq!(&text, want_text, "{json}");
            assert_eq!(submit, *want_submit, "{json}");
            assert_eq!(paste_payload(text, submit), *want_payload, "{json}");
        }
        assert!(serde_json::from_str::<LiveClientMessage>(r#"{"type":"paste"}"#).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_forward_skips_read_only_viewers_and_the_disabled_mode() {
        use crate::session::config::TmuxSettingMode;

        assert!(clipboard_forward_enabled(TmuxSettingMode::Auto, false));
        assert!(clipboard_forward_enabled(TmuxSettingMode::Enabled, false));
        assert!(!clipboard_forward_enabled(TmuxSettingMode::Disabled, false));
        // A read-only viewer performed no action; its clipboard stays its own.
        assert!(!clipboard_forward_enabled(TmuxSettingMode::Auto, true));
        assert!(!clipboard_forward_enabled(TmuxSettingMode::Enabled, true));
    }

    fn geom(want: (u16, u16), pane: (u16, u16)) -> DriftGeometry {
        DriftGeometry {
            want_cols: want.0,
            want_rows: want.1,
            pane_cols: pane.0,
            pane_rows: pane.1,
        }
    }

    #[test]
    fn reassert_guard_suppresses_identical_stuck_target() {
        // #2766: an unreachable target (pane stuck one row short) must not
        // re-assert on a loop. First sight fires; the identical tuple is then
        // suppressed within the retry window.
        let mut g = ReassertGuard::new(STUCK_REASSERT_RETRY);
        let stuck = geom((115, 67), (115, 66));
        let t0 = Instant::now();
        assert!(g.should_reassert(stuck, t0), "first drift re-asserts");
        assert!(
            !g.should_reassert(stuck, t0 + Duration::from_secs(2)),
            "identical stuck target is suppressed"
        );
        assert!(
            !g.should_reassert(stuck, t0 + Duration::from_secs(20)),
            "still suppressed within the retry window"
        );
    }

    #[test]
    fn reassert_guard_allows_genuine_geometry_change() {
        let mut g = ReassertGuard::new(STUCK_REASSERT_RETRY);
        let t0 = Instant::now();
        assert!(g.should_reassert(geom((115, 67), (115, 66)), t0));
        // A real resize (new grid) is a different tuple: re-assert at once.
        assert!(
            g.should_reassert(geom((120, 70), (115, 66)), t0 + Duration::from_secs(1)),
            "changed target re-asserts immediately"
        );
    }

    #[test]
    fn reassert_guard_retries_after_window_and_after_reset() {
        let mut g = ReassertGuard::new(STUCK_REASSERT_RETRY);
        let stuck = geom((115, 67), (115, 66));
        let t0 = Instant::now();
        assert!(g.should_reassert(stuck, t0));
        assert!(!g.should_reassert(stuck, t0 + Duration::from_secs(10)));
        // Transient recovery: the same target is retried once past the window.
        assert!(
            g.should_reassert(stuck, t0 + STUCK_REASSERT_RETRY + Duration::from_secs(1)),
            "stuck target retries after the window"
        );
        // Without the reset, t0+35s sits inside the window opened by that retry.
        g.reset();
        // Without reset, t0+35s is 4s after the t0+31s re-assert (inside the
        // 30s window) and would be suppressed; reset clears it so it fires.
        assert!(g.should_reassert(stuck, t0 + Duration::from_secs(35)));
    }

    #[test]
    fn frame_json_includes_geometry_and_cursor() {
        let cases = [
            // Unsplit: `pane0` is null and the cursor needs no offset.
            (None, (3, 7), serde_json::Value::Null),
            // Composited with pane 0 at the corner (a borderless split).
            (
                Some(crate::tmux::PaneGeom {
                    left: 0,
                    top: 0,
                    width: 37,
                    height: 46,
                }),
                (3, 7),
                serde_json::json!({
                    "cols": 37,
                    "rows": 46,
                    "left": 0,
                    "top": 0,
                }),
            ),
            // Composited with pane-border-status top: the pane-relative cursor is
            // shifted onto the window grid the content is composited into.
            (
                Some(crate::tmux::PaneGeom {
                    left: 2,
                    top: 1,
                    width: 37,
                    height: 46,
                }),
                (5, 8),
                serde_json::json!({
                    "cols": 37,
                    "rows": 46,
                    "left": 2,
                    "top": 1,
                }),
            ),
        ];
        for (pane0, want_cursor, want_pane0) in cases {
            let cursor = crate::tmux::PaneCursor {
                x: 3,
                y: 7,
                visible: true,
                pane_height: 46,
                history_size: 1200,
                pane_width: 74,
                alternate_on: false,
                mouse_tracking: false,
                mouse_sgr: false,
                mouse_all: false,
                position_reliable: true,
                composite_pane0: pane0,
            };
            let json = frame_json("hello\nworld", Some(&cursor), 1, &[]);
            let v: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(v["type"], "frame");
            assert_eq!(v["content"], "hello\nworld");
            assert_eq!(v["rows"], 46);
            assert_eq!(v["history"], 1200);
            assert_eq!(v["cursor"]["x"], want_cursor.0, "{pane0:?}");
            assert_eq!(v["cursor"]["y"], want_cursor.1, "{pane0:?}");
            assert_eq!(v["altScreen"], false);
            assert_eq!(v["mouse"], false);
            assert_eq!(v["mouseSgr"], false);
            assert_eq!(v["pane0"], want_pane0, "{pane0:?}");
        }
    }

    #[test]
    fn frame_json_reports_alt_screen_mouse_flags() {
        let cursor = crate::tmux::PaneCursor {
            x: 0,
            y: 0,
            visible: true,
            pane_height: 40,
            history_size: 0,
            pane_width: 80,
            alternate_on: true,
            mouse_tracking: true,
            mouse_sgr: false,
            mouse_all: false,
            position_reliable: true,
            composite_pane0: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&frame_json("x", Some(&cursor), 1, &[])).unwrap();
        assert_eq!(v["altScreen"], true);
        assert_eq!(v["mouse"], true);
        assert_eq!(v["mouseSgr"], false);
    }

    #[test]
    fn frame_json_hides_cursor_when_dectcem_off() {
        let cursor = crate::tmux::PaneCursor {
            x: 3,
            y: 7,
            visible: false,
            pane_height: 46,
            history_size: 0,
            pane_width: 74,
            alternate_on: false,
            mouse_tracking: false,
            mouse_sgr: false,
            mouse_all: false,
            position_reliable: true,
            composite_pane0: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&frame_json("x", Some(&cursor), 1, &[])).unwrap();
        assert!(v["cursor"].is_null());
        assert_eq!(v["rows"], 46);
    }

    #[test]
    fn frame_json_null_cursor() {
        let v: serde_json::Value = serde_json::from_str(&frame_json("x", None, 1, &[])).unwrap();
        assert!(v["cursor"].is_null());
        assert_eq!(v["rows"], 0);
    }

    #[test]
    fn patch_json_carries_rows_shift_sequence_and_frame_meta() {
        let cursor = crate::tmux::PaneCursor {
            x: 2,
            y: 3,
            visible: true,
            pane_height: 4,
            history_size: 9,
            pane_width: 40,
            alternate_on: true,
            mouse_tracking: true,
            mouse_sgr: true,
            mouse_all: false,
            position_reliable: true,
            composite_pane0: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&patch_json(&[(1, "B"), (3, "e")], 1, 7, Some(&cursor), &[]))
                .unwrap();
        assert_eq!(v["type"], "patch");
        assert_eq!(v["seq"], 7);
        assert_eq!(v["base"], 6);
        assert_eq!(v["shift"], 1);
        assert_eq!(v["lines"], serde_json::json!([[1, "B"], [3, "e"]]));
        assert_eq!(v["rows"], 4);
        assert_eq!(v["history"], 9);
        assert_eq!(v["cursor"], serde_json::json!({"x": 2, "y": 3}));
        assert_eq!(v["altScreen"], true);
    }

    /// Feed the deflater's binary payloads through one raw-inflate stream
    /// (what the browser's `DecompressionStream("deflate-raw")` does) and
    /// re-split the plaintext on the u32-LE length prefixes.
    fn inflate_records(chunks: &[&[u8]]) -> Vec<String> {
        let mut stream = flate2::Decompress::new(false);
        let mut plain: Vec<u8> = Vec::new();
        for chunk in chunks {
            let mut consumed = 0usize;
            loop {
                plain.reserve(4096);
                let before = stream.total_in();
                stream
                    .decompress_vec(
                        &chunk[consumed..],
                        &mut plain,
                        flate2::FlushDecompress::Sync,
                    )
                    .unwrap();
                consumed += (stream.total_in() - before) as usize;
                if consumed == chunk.len() && plain.len() < plain.capacity() {
                    break;
                }
            }
        }
        let mut records = Vec::new();
        let mut pos = 0usize;
        while plain.len() - pos >= 4 {
            let len = u32::from_le_bytes(plain[pos..pos + 4].try_into().unwrap()) as usize;
            assert!(plain.len() - pos - 4 >= len, "truncated record");
            records.push(String::from_utf8(plain[pos + 4..pos + 4 + len].to_vec()).unwrap());
            pos += 4 + len;
        }
        assert_eq!(pos, plain.len(), "trailing garbage after last record");
        records
    }

    #[test]
    fn frame_deflater_roundtrips_and_shares_dictionary_across_frames() {
        let screen: String = (0..50)
            .map(|i| format!("\x1b[38;5;208mline {i} with some agent output text\x1b[0m\n"))
            .collect();
        let frame1 = frame_json(&screen, None, 1, &[]);
        // Frame 2.
        let scrolled = format!(
            "{}\x1b[38;5;208mline 50 with some agent output text\x1b[0m\n",
            screen.split_once('\n').unwrap().1
        );
        let frame2 = frame_json(&scrolled, None, 2, &[]);

        let mut d = FrameDeflater::new();
        let c1 = d.frame(&frame1).unwrap();
        let c2 = d.frame(&frame2).unwrap();

        let records = inflate_records(&[&c1, &c2]);
        assert_eq!(records, vec![frame1.clone(), frame2.clone()]);
        // The cross-frame dictionary is the point.
        assert!(
            c2.len() < frame2.len() / 10,
            "no dictionary gain: {} vs {}",
            c2.len(),
            frame2.len()
        );
    }

    fn owned(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|r| r.to_string()).collect()
    }

    #[test]
    fn plan_patch_lists_changed_rows_after_shift_and_falls_back_to_full_frames() {
        // (prev, next, shift, expected)
        type Case<'a> = (
            &'a [&'a str],
            &'a [&'a str],
            usize,
            Option<Vec<(usize, &'a str)>>,
        );
        let cases: &[Case] = &[
            // Identical windows: an empty patch (cursor/flags still ride).
            (
                &["a", "b", "c", "d"],
                &["a", "b", "c", "d"],
                0,
                Some(vec![]),
            ),
            // One row changed in place (a spinner tick).
            (
                &["a", "b", "c", "d"],
                &["a", "B", "c", "d"],
                0,
                Some(vec![(1, "B")]),
            ),
            // History grew by one.
            (
                &["a", "b", "c", "d"],
                &["b", "c", "d", "e"],
                1,
                Some(vec![(3, "e")]),
            ),
            // Too many rows changed: a full frame is smaller.
            (&["a", "b", "c", "d"], &["w", "x", "y", "d"], 0, None),
            // Window height changed (resize / wider capture): full frame.
            (&["a", "b", "c"], &["a", "b", "c", "d"], 0, None),
            // Shift past the whole window: everything is new.
            (&["a", "b"], &["y", "z"], 5, None),
            // Empty windows never patch.
            (&[], &[], 0, None),
        ];
        for (prev, next, shift, expected) in cases {
            assert_eq!(
                &plan_patch(&owned(prev), next, *shift),
                expected,
                "{prev:?} -> {next:?} shift {shift}"
            );
        }

        assert_eq!(frame_lines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(frame_lines("a\n\n"), vec!["a", ""]);
        assert_eq!(frame_lines("a"), vec!["a"]);
        assert_eq!(frame_lines(""), vec![""]);
    }

    #[cfg(unix)]
    #[test]
    fn pane_input_bytes_translates_cursor_keys_for_an_output_only_live_grid() {
        // tmux < 3.8 arms output-only channels, so input takes `send-keys -H`, which is as
        // literal as the socket.
        let name = format!("aoe_test_ws_cursor_{}", std::process::id());
        let dir = tempfile::tempdir().expect("tempdir");
        let _channel = crate::tmux::vt::register_live_for_test(&name, dir.path(), false, true);
        let session = crate::tmux::Session::from_name(&name).capture_input_channel();
        assert_eq!(&*pane_input_bytes(&session, b"\x1b[A"), b"\x1bOA");
        crate::tmux::vt::unregister_for_test(&name);
        let absent = crate::tmux::Session::from_name(&name).capture_input_channel();
        assert_eq!(&*pane_input_bytes(&absent, b"\x1b[A"), b"\x1b[A");
        let replacement_dir = tempfile::tempdir().expect("replacement tempdir");
        let _replacement =
            crate::tmux::vt::register_live_for_test(&name, replacement_dir.path(), false, false);
        assert_eq!(&*pane_input_bytes(&session, b"\x1b[A"), b"\x1bOA");
        assert_eq!(&*pane_input_bytes(&absent, b"\x1b[A"), b"\x1b[A");
        let fresh = crate::tmux::Session::from_name(&name).capture_input_channel();
        assert_eq!(&*pane_input_bytes(&fresh, b"\x1b[A"), b"\x1b[A");
        crate::tmux::vt::unregister_for_test(&name);

        let normal = b"\x1b[A\x1b[D";
        assert_eq!(&*translate_cursor_keys(normal, false), normal);
        assert_eq!(&*translate_cursor_keys(normal, true), b"\x1bOA\x1bOD");
        // Home/End follow; modified arrows and other CSI stay verbatim.
        assert_eq!(
            &*translate_cursor_keys(b"x\x1b[H\x1b[1;5A\x1b[3~\x1b[F", true),
            b"x\x1bOH\x1b[1;5A\x1b[3~\x1bOF"
        );
        // A trailing partial sequence is passed through untouched.
        assert_eq!(&*translate_cursor_keys(b"\x1b[", true), b"\x1b[");
    }

    #[cfg(unix)]
    #[test]
    fn vt_pipe_bridge_child() {
        use std::io::Write;
        let Ok(socket) = std::env::var("AOE_VT_BRIDGE_TEST_SOCKET") else {
            return;
        };
        // Harness output belongs to the private launcher log, never the pane.
        std::io::stdout().flush().unwrap();
        assert_eq!(
            unsafe { libc::dup2(3, libc::STDOUT_FILENO) },
            libc::STDOUT_FILENO
        );
        assert_eq!(unsafe { libc::close(3) }, 0);
        let result = crate::tmux::vt::run_pipe(&socket);
        if let Err(error) = &result {
            eprintln!("native VT bridge failed: {error}");
        }
        // Do not run the libtest footer after handing stdout to the actual bridge.
        unsafe { libc::_exit(i32::from(result.is_err())) }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn live_raw_host_and_tool_preserve_their_original_transport_without_agent_readiness(
    ) -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        if !crate::tmux::test_helpers::tmux_available() {
            eprintln!("Skipping test: tmux unavailable");
            return Ok(());
        }
        use std::os::unix::fs::PermissionsExt;
        let executable = std::env::current_exe()?;
        let child = concat!(module_path!(), "::vt_pipe_bridge_child");
        let child = child.split_once("::").unwrap().1;
        let launcher = home.path().join("vt-bridge-launcher");
        let log = home.path().join("vt-bridge-harness.log");
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\n[ \"$1\" = __vt-pipe ] || exit 64\n\
             export AOE_VT_BRIDGE_TEST_SOCKET=\"$2\"\nexec 3>&1\n\
             exec {} --exact {} --nocapture >> {} 2>&1\n",
                crate::session::environment::shell_escape_script_word(
                    &executable.to_string_lossy()
                ),
                crate::session::environment::shell_escape_script_word(child),
                crate::session::environment::shell_escape_script_word(&log.to_string_lossy()),
            ),
        )?;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700))?;
        let _bridge = crate::process::test_support::NativeLaunchExecutable::install(launcher);
        for tool in [false, true] {
            let profile = if tool {
                "live-raw-tool"
            } else {
                "live-raw-host"
            };
            let mut fixture = NativeLiveInputFixture::new(profile, tool)?;
            let fallback = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
                .capture_input_channel();
            assert!(fallback.live_input_mode().is_none());
            let channel = crate::tmux::vt::VtChannel::acquire(fixture.pane.name())
                .expect("the real production VT bridge must connect");
            assert_eq!(
                channel.input_mode().is_some(),
                crate::tmux::vt::pipe_input_supported_for_test(),
                "supported raw transport must not silently fall back",
            );
            let input = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
                .capture_input_channel();
            assert_eq!(input.live_input_mode(), channel.input_mode());

            let mut expected = b"FALLBACK\0\x1b[A".to_vec();
            fallback.send_live_raw_bytes(&expected)?;
            fixture.wait_for_bytes(&expected);
            input.send_live_raw_bytes(b"LIVE\0\x1b[D")?;
            expected.extend_from_slice(b"LIVE\0\x1b[D");
            fixture.wait_for_bytes(&expected);
            deliver_paste(&input, "line\nnext", false, 0, || {})?;
            expected.extend_from_slice(b"line\rnext");
            fixture.wait_for_bytes(&expected);
            deliver_paste(&input, "/go", true, 0, || {})?;
            expected.extend_from_slice(b"/go \r");
            fixture.wait_for_bytes(&expected);

            fixture.storage.update(|rows, _| {
                rows[0].lifecycle_generation += 1;
                Ok(())
            })?;
            fixture.instance.lifecycle_generation += 1;
            assert!(input.send_live_raw_bytes(b"STALE-RAW").is_err());
            assert!(deliver_paste(&input, "STALE-PASTE", true, 0, || panic!(
                "stale paste delivered"
            ))
            .is_err());
            let fresh = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
                .capture_input_channel();
            fresh.send_live_raw_bytes(b"FRESH-BARRIER")?;
            expected.extend_from_slice(b"FRESH-BARRIER");
            fixture.wait_for_bytes(&expected);
            assert_eq!(
                fixture.storage.load_instances_complete()?[0].status,
                crate::session::Status::Stopped
            );

            crate::tmux::vt::unregister_for_test(fixture.pane.name());
            let retired = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
                .capture_input_channel();
            assert!(retired.live_input_mode().is_none());
            let killed = crate::tmux::tmux_command()
                .args(["kill-session", "-t", fixture.pane.name()])
                .output()?;
            assert!(killed.status.success());
            let command = format!(
                "stty raw -echo; exec cat > {}",
                crate::session::environment::shell_escape_script_word(
                    &fixture.record.to_string_lossy()
                )
            );
            crate::tmux::Session::from_name(fixture.pane.name()).create_with_size(
                "/tmp",
                Some(&command),
                Some((80, 24)),
                profile,
            )?;
            let target = crate::tmux::test_helpers::only_pane_id(fixture.pane.name());
            crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
            assert!(retired.send_live_raw_bytes(b"RETIRED-RAW").is_err());
            assert!(deliver_paste(&retired, "RETIRED-PASTE", true, 0, || panic!(
                "retired paste delivered"
            ))
            .is_err());
            let replacement = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
                .capture_input_channel();
            replacement.send_live_raw_bytes(b"REPLACEMENT-BARRIER")?;
            fixture.wait_for_bytes(b"REPLACEMENT-BARRIER");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn captured_channel_and_delayed_enter_never_adopt_a_replacement_or_replay_a_failed_write(
    ) -> anyhow::Result<()> {
        use std::io::Read;

        let home = crate::session::test_support::isolate_app_dir();
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        if !crate::tmux::test_helpers::tmux_available() {
            eprintln!("Skipping test: tmux unavailable");
            return Ok(());
        }
        let mut fixture = NativeLiveInputFixture::new("live-paste-scope", false)?;
        let physical = Arc::new(
            crate::tmux::utils::observe_pane(
                fixture.pane.name(),
                &crate::tmux::TmuxCommandDeadline::new(),
            )?
            .expect("original physical pane")
            .0,
        );
        let original_dir = tempfile::tempdir()?;
        let (_original, mut original_peer) = crate::tmux::vt::register_live_with_physical_for_test(
            fixture.pane.name(),
            original_dir.path(),
            physical.clone(),
            true,
        );
        original_peer.set_read_timeout(Some(Duration::from_secs(5)))?;
        let input = capture_live_input(
            &fixture.instance,
            fixture.pane.name(),
            Some(physical.clone()),
        )?
        .capture_input_channel();
        let replacement_dir = tempfile::tempdir()?;
        let (_replacement, mut replacement_peer) =
            crate::tmux::vt::register_live_with_physical_for_test(
                fixture.pane.name(),
                replacement_dir.path(),
                physical.clone(),
                false,
            );
        replacement_peer.set_read_timeout(Some(Duration::from_secs(5)))?;
        let cursor = pane_input_bytes(&input, b"\x1b[A");
        assert_eq!(&*cursor, b"\x1bOA");
        input.send_live_raw_bytes(&cursor)?;
        let mut got_cursor = [0; 3];
        original_peer.read_exact(&mut got_cursor)?;
        assert_eq!(&got_cursor, b"\x1bOA");

        let delivered = std::cell::Cell::new(false);
        let delayed = deliver_paste_via_channel(
            &input,
            "BODY",
            true,
            || delivered.set(true),
            || {
                assert!(
                    delivered.get(),
                    "accepted body must trigger wake before Enter"
                );
                let mut body = [0; 4];
                original_peer
                    .read_exact(&mut body)
                    .expect("paste body before delay");
                assert_eq!(&body, b"BODY");
                fixture
                    .storage
                    .update(|rows, _| {
                        rows[0].lifecycle_generation += 1;
                        Ok(())
                    })
                    .expect("generation changes during paste delay");
            },
        );
        assert!(delayed.is_err(), "Enter must revalidate native generation");
        fixture.instance.lifecycle_generation += 1;
        assert!(input.send_live_raw_bytes(b"STALE-RAW").is_err());
        assert!(deliver_paste(&input, "STALE-PASTE", true, 0, || panic!(
            "stale paste delivered"
        ))
        .is_err());
        original_peer.set_nonblocking(true)?;
        let mut unexpected = [0; 1];
        assert_eq!(
            original_peer.read(&mut unexpected).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the original writer must not receive the delayed Enter"
        );

        let fresh = capture_live_input(&fixture.instance, fixture.pane.name(), Some(physical))?
            .capture_input_channel();
        assert_eq!(&*pane_input_bytes(&fresh, b"\x1b[A"), b"\x1b[A");
        fresh.send_live_raw_bytes(b"FRESH-BARRIER")?;
        let mut barrier = [0; 13];
        replacement_peer.read_exact(&mut barrier)?;
        assert_eq!(&barrier, b"FRESH-BARRIER");

        drop(replacement_peer);
        assert!(deliver_paste(&fresh, "NO-REPLAY", false, 0, || panic!(
            "stale paste replayed"
        ))
        .is_err());
        crate::tmux::vt::unregister_for_test(fixture.pane.name());
        let fallback = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
            .capture_input_channel();
        fallback.send_live_raw_bytes(b"NATIVE-BARRIER")?;
        fixture.wait_for_bytes(b"NATIVE-BARRIER");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_observer_reads_error_without_writes_and_revokes_generation(
    ) -> anyhow::Result<()> {
        use tokio_tungstenite::tungstenite::Message as ClientMessage;
        let home = crate::session::test_support::isolate_app_dir();
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        if !crate::tmux::test_helpers::tmux_available() {
            return Ok(());
        }
        let mut fixture = NativeLiveInputFixture::new("observe-error", false)?;
        fixture.instance.view = crate::session::View::Terminal;
        fixture.instance.status = crate::session::Status::Error;
        fixture.instance.last_error.set("RETAINED_DIAGNOSTIC");
        fixture.storage.update(|rows, _| {
            rows[0] = fixture.instance.clone();
            Ok(())
        })?;
        let original_row = serde_json::to_value(fixture.storage.load_instances_complete()?)?;
        let target = crate::tmux::test_helpers::only_pane_id(fixture.pane.name());
        let command = format!(
            "printf 'EXACT_OBSERVER_OUTPUT'; stty raw -echo; exec cat > {}",
            crate::session::environment::shell_escape_script_word(
                &fixture.record.to_string_lossy()
            )
        );
        let output = crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &target, &command])
            .output()?;
        anyhow::ensure!(output.status.success(), "respawn private fixture");
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        let physical = Arc::new(
            crate::tmux::utils::observe_pane(
                fixture.pane.name(),
                &crate::tmux::TmuxCommandDeadline::new(),
            )?
            .expect("private pane observed")
            .0,
        );
        let expected =
            crate::session::projection::recovery_selection(&fixture.instance, &fixture.storage)?;
        let observation = Arc::new(TerminalObservation {
            fence: crate::session::NativeInputFence::capture_route(
                &fixture.instance.source_profile,
                &fixture.instance.id,
                fixture.instance.created_at,
                fixture.instance.lifecycle_generation,
                true,
                None,
            )?,
            observe_expected: crate::session::projection::recovery_observation_selection(
                &expected, &physical,
            )?,
            physical,
            expected,
        });
        assert!(fixture.instance.native_input_fence(true).is_err());
        fixture.instance.agent_pane.physical = Some(Arc::clone(&observation.physical));
        let state =
            crate::server::test_support::build_test_app_state(vec![fixture.instance.clone()]);
        let shutdown = state.shutdown.clone();
        let router = axum::Router::new()
            .route(
                "/sessions/{id}/live-ws",
                axum::routing::get(live_terminal_ws),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await
        });
        let base = format!("ws://{address}/sessions/{}/live-ws", fixture.instance.id);
        for (query, status) in [
            ("?observe=true".to_owned(), 400),
            (
                format!(
                    "?observe=true&expected={}&observe_expected=stale",
                    observation.expected
                ),
                409,
            ),
        ] {
            let error = tokio_tungstenite::connect_async(format!("{base}{query}"))
                .await
                .expect_err("unqualified observer must fail before upgrade");
            let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
                anyhow::bail!("unexpected observation refusal: {error}");
            };
            assert_eq!(response.status().as_u16(), status);
        }
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "{base}?observe=true&expected={}&observe_expected={}",
            observation.expected, observation.observe_expected,
        ))
        .await?;
        let bound = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
        tokio::time::timeout(bound, async {
            while let Some(message) = client.next().await {
                if let ClientMessage::Text(text) = message? {
                    if text.contains("EXACT_OBSERVER_OUTPUT") {
                        return anyhow::Ok(());
                    }
                }
            }
            anyhow::bail!("observer closed before actual output")
        })
        .await??;
        client
            .send(ClientMessage::Binary(b"NO_INPUT".to_vec().into()))
            .await?;
        for control in [
            serde_json::json!({"type":"paste","text":"NO_PASTE","submit":true}),
            serde_json::json!({"type":"resize","cols":21,"rows":5}),
            serde_json::json!({"type":"claim"}),
            serde_json::json!({"type":"claim_if_vacant"}),
            serde_json::json!({"type":"resync"}),
        ] {
            client
                .send(ClientMessage::Text(control.to_string().into()))
                .await?;
        }
        client
            .send(ClientMessage::Ping(
                b"observer-write-barrier".to_vec().into(),
            ))
            .await?;
        tokio::time::timeout(bound, async {
            while let Some(message) = client.next().await {
                if let ClientMessage::Pong(bytes) = message? {
                    if bytes.as_ref() == b"observer-write-barrier" {
                        return anyhow::Ok(());
                    }
                }
            }
            anyhow::bail!("observer closed before capture barrier")
        })
        .await??;
        assert!(std::fs::read(&fixture.record)?.is_empty());
        let retained = fixture.storage.load_instances_complete()?;
        assert_eq!(retained[0].status, crate::session::Status::Error);
        assert_eq!(serde_json::to_value(&retained)?, original_row);
        fixture.storage.update(|rows, _| {
            rows[0].lifecycle_generation += 1;
            Ok(())
        })?;
        client
            .send(ClientMessage::Text(
                serde_json::json!({"type":"resync"}).to_string().into(),
            ))
            .await?;
        tokio::time::timeout(bound, async {
            while let Some(message) = client.next().await {
                if let ClientMessage::Close(close) = message? {
                    assert_eq!(
                        close.expect("explicit close").reason,
                        "observation_unavailable"
                    );
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("observer ended without explicit revocation")
        })
        .await??;
        assert!(observation.sample(10).is_err());
        shutdown.cancel();
        server.await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn websocket_raw_and_paste_refusals_close_without_marking_a_live_pane_dead(
    ) -> anyhow::Result<()> {
        use tokio_tungstenite::tungstenite::Message as ClientMessage;

        let home = crate::session::test_support::isolate_app_dir();
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        if !crate::tmux::test_helpers::tmux_available() {
            eprintln!("Skipping test: tmux unavailable");
            return Ok(());
        }
        let mut fixture = NativeLiveInputFixture::new("live-ws-refusal", false)?;
        let inputs = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            capture_live_input(&fixture.instance, fixture.pane.name(), None)?,
            capture_live_input(&fixture.instance, fixture.pane.name(), None)?,
        ])));
        let name = fixture.pane.name().to_owned();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let route_shutdown = shutdown.clone();
        let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
        let router = axum::Router::new().route(
            "/live",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let input = inputs
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("admitted input scope");
                let name = name.clone();
                let shutdown = route_shutdown.clone();
                let closed_tx = closed_tx.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        handle_live_ws(
                            socket,
                            name,
                            Ok(input),
                            LiveInput {
                                read_only: false,
                                wake: None,
                            },
                            shutdown,
                            LiveTransport::Snapshot,
                            0,
                        )
                        .await;
                        let _ = closed_tx.send(());
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await
        });
        let progress_timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
        let messages = [
            ClientMessage::Binary(b"REFUSED-RAW".to_vec().into()),
            ClientMessage::Text(
                serde_json::json!({"type": "paste", "text": "REFUSED-PASTE", "submit": true})
                    .to_string()
                    .into(),
            ),
        ];
        for (index, message) in messages.into_iter().enumerate() {
            let (mut client, _) =
                tokio_tungstenite::connect_async(format!("ws://{address}/live")).await?;
            client
                .send(ClientMessage::Text(r#"{"type":"claim_if_vacant"}"#.into()))
                .await?;
            tokio::time::timeout(progress_timeout, async {
                loop {
                    let message = client.next().await.expect("open websocket")?;
                    if let ClientMessage::Text(text) = message {
                        let value: serde_json::Value = serde_json::from_str(&text)?;
                        if value["type"] == "size_owner" && value["is_owner"] == true {
                            return anyhow::Ok(());
                        }
                    }
                }
            })
            .await??;
            if index == 0 {
                fixture.storage.update(|rows, _| {
                    rows[0].lifecycle_generation += 1;
                    Ok(())
                })?;
                fixture.instance.lifecycle_generation += 1;
            }
            client.send(message).await?;
            let close = tokio::time::timeout(progress_timeout, async {
                loop {
                    let message = client.next().await.expect("close frame before EOF")?;
                    if let ClientMessage::Close(close) = message {
                        return anyhow::Ok(close.expect("explicit refusal close"));
                    }
                }
            })
            .await??;
            assert_eq!(u16::from(close.code), CLOSE_CODE_TRY_AGAIN_LATER);
            assert_eq!(close.reason, "input_unavailable");
            tokio::time::timeout(progress_timeout, closed_rx.recv())
                .await?
                .expect("upgraded handler exits");
        }
        shutdown.cancel();
        server.await??;
        let fresh = capture_live_input(&fixture.instance, fixture.pane.name(), None)?
            .capture_input_channel();
        fresh.send_live_raw_bytes(b"LIVE-PANE-BARRIER")?;
        fixture.wait_for_bytes(b"LIVE-PANE-BARRIER");
        assert_eq!(
            fixture.storage.load_instances_complete()?[0].status,
            crate::session::Status::Stopped
        );
        Ok(())
    }

    #[test]
    fn resize_settle_holds_only_mismatched_geometry_inside_an_owned_window() {
        assert!(resize_settle_holds(100, 400, (80, 24), (120, 40)));
        assert!(!resize_settle_holds(100, 400, (80, 24), (80, 24)));
        assert!(!resize_settle_holds(500, 400, (80, 24), (120, 40)));

        assert_eq!(resize_follow_up(true, 100), Some(100 + RESIZE_SETTLE_MS));
        assert_eq!(resize_follow_up(false, 100), None);
        let settings = LiveSettings::new();
        settings.record_owner_resize(true);
        let settle_until = settings.resize_settle_until_ms.load(Ordering::Relaxed);
        assert!(settle_until > 0);
        settings.record_owner_resize(false);
        assert_eq!(
            settings.resize_settle_until_ms.load(Ordering::Relaxed),
            settle_until
        );
    }

    #[cfg(unix)]
    #[test]
    fn parse_pane_probe_picks_the_lowest_pane_index() {
        assert_eq!(
            parse_pane_probe("2 %9 40 12 0\n0 %4 80 24 7\n1 %7 40 12 0\n"),
            Some(PaneProbe {
                count: 3,
                pane0: "%4".into(),
                size: (80, 24),
                history: 7,
            })
        );
        assert_eq!(parse_pane_probe(""), None);
        // A line without a full geometry or history size is skipped.
        assert_eq!(parse_pane_probe("0 %4 80\n"), None);
        assert_eq!(parse_pane_probe("0 %4 80 24\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn changed_needs_a_previous_probe_and_a_different_value() {
        for (previous, now, want) in [
            (None, (80, 24), false),
            (Some((80, 24)), (80, 24), false),
            (Some((80, 24)), (100, 24), true),
            (Some((80, 24)), (80, 30), true),
        ] {
            assert_eq!(changed(previous, now), want, "{previous:?} {now:?}");
        }
        for (previous, now, want) in [(None, 0, false), (Some(5), 5, false), (Some(5), 0, true)] {
            assert_eq!(changed(previous, now), want, "{previous:?} {now:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn probe_reports_a_new_pane0_when_the_first_pane_moves_but_stays_capturable() {
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let session = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_moved");
        let name = session.name().to_string();
        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "80",
            "-y",
            "24",
            "exec sleep 30",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("new-session")
            .status
            .success());
        let run = |args: &[&str]| {
            let out = crate::tmux::tmux_command().args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let first_probe = window_pane_probe(&name).expect("probe");
        let first = first_probe.pane0;
        assert_eq!(first_probe.size, (80, 24));
        run(&[
            "resize-window",
            "-t",
            &format!("={name}:^"),
            "-x",
            "100",
            "-y",
            "30",
        ]);
        assert_eq!(window_pane_probe(&name).expect("probe").size, (100, 30));
        run(&["split-window", "-d", "-t", &first, "exec sleep 30"]);
        let other = run(&[
            "new-window",
            "-d",
            "-t",
            &format!("={name}:"),
            "-P",
            "-F",
            "#{pane_id}",
            "exec sleep 30",
        ]);
        assert_eq!(window_pane_probe(&name).expect("probe").count, 2);

        run(&["join-pane", "-d", "-s", &first, "-t", &other]);

        let probe = window_pane_probe(&name).expect("probe after move");
        assert_ne!(probe.pane0, first);
        assert_eq!(probe.count, 1);
        // The old pane still answers, which is why the cache alone cannot notice.
        run(&["capture-pane", "-p", "-t", &first]);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn probe_sees_clear_history_on_an_idle_pane() {
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let session = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_history");
        let name = session.name().to_string();
        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "80",
            "-y",
            "24",
            "i=0; while [ $i -lt 100 ]; do echo $i; i=$((i+1)); done; exec sleep 30",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("new-session")
            .status
            .success());
        let deadline = Instant::now() + Duration::from_secs(10);
        let filled = loop {
            let probe = window_pane_probe(&name).expect("probe");
            if probe.history > 0 {
                break probe;
            }
            assert!(Instant::now() < deadline, "no history accumulated");
            std::thread::sleep(Duration::from_millis(20));
        };
        let out = crate::tmux::tmux_command()
            .args(["clear-history", "-t", &filled.pane0])
            .output()
            .expect("clear-history");
        assert!(out.status.success());

        let cleared = window_pane_probe(&name).expect("probe after clear");
        assert_eq!(cleared.history, 0);
        assert!(changed(Some(filled.history), cleared.history));
        assert_eq!(cleared.size, filled.size);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_failed_probe_cannot_leave_a_pane_cached_outside_its_session() {
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let session = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_vanished");
        let name = session.name().to_string();
        let keeper = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_keeper");
        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "80",
            "-y",
            "24",
            "exec sleep 30",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        let run = |args: &[&str]| {
            let out = crate::tmux::tmux_command().args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(&args);
        run(&[
            "new-session",
            "-d",
            "-s",
            keeper.name(),
            "-x",
            "80",
            "-y",
            "24",
            "exec sleep 30",
        ]);
        let first = window_pane_probe(&name).expect("probe").pane0;
        // Moving the only pane out of the session removes the session.
        run(&[
            "break-pane",
            "-d",
            "-s",
            &first,
            "-t",
            &format!("={}:", keeper.name()),
        ]);

        assert!(window_pane_probe(&name).is_none());
        // The moved pane is still capturable by id, so only the probe can reveal it.
        run(&["capture-pane", "-p", "-t", &first]);
        // With the cache cleared, the session-scoped lookup fails.
        let mut cached = None;
        assert!(crate::tmux::Session::from_name(&name)
            .capture_window_with_wraps_cached(24, &mut cached)
            .is_err());
        assert!(cached.is_none());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_resize_whose_reseed_missed_withholds_frames_until_it_lands() {
        use futures_util::FutureExt;

        // Unit tests already get a per-process tmux socket; a per-test override would be
        // cached by the first tmux call and outlive this test's home.
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let pane = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_busy");
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                pane.name(),
                "-x",
                "40",
                "-y",
                "6",
                "printf 'RESYNC-LANDED'; exec cat",
            ])
            .output()
            .expect("create resized pane");
        assert!(output.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        let native_dir = tempfile::tempdir().unwrap();
        let channel =
            crate::tmux::vt::register_live_for_test(pane.name(), native_dir.path(), false, false);
        let mut held = channel.hold_drain_for_test();
        let result =
            channel.set_grid_size_with_deadline(40, 6, &crate::tmux::TmuxCommandDeadline::new());
        assert_eq!(result, crate::tmux::vt::VtRefreshResult::Busy);
        assert!(
            held.observed_probe(),
            "native drain exercised while ACK withheld"
        );
        assert!(channel.grid_resync_pending());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // One capture cycle may use three native command budgets.
            let progress_timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
            let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
            let shutdown = tokio_util::sync::CancellationToken::new();
            let route_shutdown = shutdown.clone();
            let name = pane.name().to_string();
            let router = axum::Router::new().route(
                "/live",
                axum::routing::get(move |ws: WebSocketUpgrade| {
                    let name = name.clone();
                    let shutdown = route_shutdown.clone();
                    let closed_tx = closed_tx.clone();
                    async move {
                        let input = crate::tmux::Session::from_name(&name);
                        ws.on_upgrade(move |socket| async move {
                            handle_live_ws_inner(
                                socket,
                                name,
                                Ok(input),
                                LiveInput {
                                    read_only: true,
                                    wake: None,
                                },
                                shutdown,
                                LiveCaptureOptions {
                                    transport: LiveTransport::Grid,
                                    observation: None,
                                    test_hooks: TestHooks {
                                        witness_cycles: true,
                                        ..TestHooks::default()
                                    },
                                },
                                0,
                            )
                            .await;
                            let _ = closed_tx.send(());
                        })
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server_shutdown = shutdown.clone();
            let server = tokio::spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(server_shutdown.cancelled_owned())
                    .await
                    .unwrap();
            });
            let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/live"))
                .await
                .unwrap();
            let checked = std::panic::AssertUnwindSafe(async {
                let withheld = tokio::time::timeout(progress_timeout, async {
                    loop {
                        let message = client
                            .next()
                            .await
                            .expect("open websocket")
                            .expect("websocket message");
                        if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                            assert_ne!(
                                value["type"], "frame",
                                "stale grid escaped before its native resync"
                            );
                            assert_ne!(value["type"], "patch");
                            if value["type"] == "test_cycle" {
                                assert_eq!(
                                    value["grid"], true,
                                    "must exercise the grid publication path"
                                );
                                if value["settled_seed"] == true {
                                    break;
                                }
                            }
                        }
                    }
                })
                .await;
                withheld.expect("completed withheld grid cycles");
                assert!(channel.grid_resync_pending());
                held.acknowledge_next();
                let landed = tokio::time::timeout(progress_timeout, async {
                    loop {
                        let message = client
                            .next()
                            .await
                            .expect("open websocket")
                            .expect("websocket message");
                        if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                            if value["type"] == "frame" {
                                assert!(value["content"]
                                    .as_str()
                                    .unwrap()
                                    .contains("RESYNC-LANDED"));
                                assert_eq!(value["rows"], 6);
                                break;
                            }
                        }
                    }
                })
                .await;
                landed.expect("frame publishes after native ACK and real pane reseed");
                assert!(!channel.grid_resync_pending());
            })
            .catch_unwind()
            .await;
            let close = tokio::time::timeout(progress_timeout, client.close(None)).await;
            shutdown.cancel();
            let closed = tokio::time::timeout(progress_timeout, closed_rx.recv()).await;
            let served = server.await;
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            close
                .expect("websocket close completes")
                .expect("close websocket");
            closed
                .expect("upgraded handler exits")
                .expect("handler completion witness");
            served.expect("HTTP server exits");
        });
        drop(held);
        crate::tmux::vt::unregister_for_test(pane.name());
    }

    #[test]
    fn a_non_owner_learns_the_holders_kind_from_its_lock_id() {
        let own = "live-7";
        // (is_owner, holder, expected owner field)
        let cases = [
            (false, Some("tui-4812-2"), Some("tui")),
            (false, Some("live-3"), Some("web")),
            (false, Some("pty-1"), None),
            (false, None, None),
            (false, Some(own), None),
            (true, Some("tui-4812-2"), None),
        ];
        for (is_owner, holder, owner) in cases {
            let json: serde_json::Value =
                serde_json::from_str(&size_owner_json(is_owner, holder, own)).unwrap();
            assert_eq!(json["is_owner"], is_owner, "{holder:?}");
            assert_eq!(
                json.get("owner").and_then(|v| v.as_str()),
                owner,
                "{is_owner} {holder:?}"
            );
        }
    }

    #[test]
    fn a_non_owner_hears_again_only_when_the_holders_kind_changes() {
        use LiveOwnerKind::{Tui, Web};
        let own = "live-7";
        // (kind last sent, holder now, owner field sent (outer None: nothing sent), kind after)
        let cases = [
            (None, Some("tui-1"), None, None),
            (Some(Some(Web)), Some("live-3"), None, Some(Some(Web))),
            (
                Some(Some(Web)),
                Some("tui-1"),
                Some(Some("tui")),
                Some(Some(Tui)),
            ),
            (Some(Some(Tui)), None, Some(None), Some(None)),
            (Some(None), Some(own), None, Some(None)),
            (Some(None), Some("pty-1"), None, Some(None)),
            (
                Some(None),
                Some("live-3"),
                Some(Some("web")),
                Some(Some(Web)),
            ),
        ];
        for (before, holder, sent, after) in cases {
            let mut state = before;
            let json = holder_update(&mut state, holder, own)
                .map(|j| serde_json::from_str::<serde_json::Value>(&j).unwrap());
            if let Some(json) = &json {
                assert_eq!(json["is_owner"], false);
            }
            let owner = json
                .as_ref()
                .map(|j| j.get("owner").and_then(|v| v.as_str()));
            assert_eq!(owner, sent, "{before:?} {holder:?}");
            assert_eq!(state, after, "{before:?} {holder:?}");
        }
    }

    #[cfg(unix)]
    struct LiveServer {
        address: std::net::SocketAddr,
        shutdown: tokio_util::sync::CancellationToken,
        closed_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
        server: tokio::task::JoinHandle<()>,
    }

    /// Serves `handle_live_ws_inner` for `name`; `closed_rx` gets one message per handler exit.
    #[cfg(unix)]
    async fn spawn_live_server(name: &str) -> LiveServer {
        spawn_live_server_with_hook(name, None).await
    }

    #[cfg(unix)]
    async fn spawn_live_server_with_hook(name: &str, rearm_hook: Option<RearmHook>) -> LiveServer {
        spawn_live_server_as(name, rearm_hook, false).await
    }

    #[cfg(unix)]
    async fn spawn_live_server_as(
        name: &str,
        rearm_hook: Option<RearmHook>,
        read_only: bool,
    ) -> LiveServer {
        let (closed_tx, closed_rx) = tokio::sync::mpsc::unbounded_channel();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let route_shutdown = shutdown.clone();
        let name = name.to_string();
        let router = axum::Router::new().route(
            "/live",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let name = name.clone();
                let shutdown = route_shutdown.clone();
                let closed_tx = closed_tx.clone();
                let rearm_hook = rearm_hook.clone();
                async move {
                    let input = crate::tmux::Session::from_name(&name);
                    ws.on_upgrade(move |socket| async move {
                        handle_live_ws_inner(
                            socket,
                            name,
                            Ok(input),
                            LiveInput {
                                read_only,
                                wake: None,
                            },
                            shutdown,
                            LiveCaptureOptions {
                                transport: LiveTransport::Grid,
                                observation: None,
                                test_hooks: TestHooks {
                                    rearm: rearm_hook,
                                    ..TestHooks::default()
                                },
                            },
                            0,
                        )
                        .await;
                        let _ = closed_tx.send(());
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        LiveServer {
            address,
            shutdown,
            closed_rx,
            server,
        }
    }

    /// Reads text frames until `done` accepts one, within `timeout`.
    #[cfg(unix)]
    async fn until<S>(
        client: &mut S,
        timeout: Duration,
        what: &str,
        mut done: impl FnMut(&serde_json::Value) -> bool,
    ) -> serde_json::Value
    where
        S: futures_util::Stream<
                Item = Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            > + Unpin,
    {
        tokio::time::timeout(timeout, async {
            loop {
                let message = client
                    .next()
                    .await
                    .expect("open websocket")
                    .expect("websocket message");
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if done(&value) {
                        return value;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    #[cfg(unix)]
    type TestClient = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A pane whose stdin lands in a file, so tests observe what input actually reached it.
    #[cfg(unix)]
    fn sink_pane(
        prefix: &str,
        sink: &std::path::Path,
    ) -> crate::tmux::test_helpers::TmuxTestSession {
        let pane = crate::tmux::test_helpers::TmuxTestSession::new(prefix);
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                pane.name(),
                "-x",
                "40",
                "-y",
                "6",
                &format!("exec cat > '{}'", sink.display()),
            ])
            .output()
            .expect("create pane");
        assert!(output.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        pane
    }

    #[cfg(unix)]
    async fn ws_send(client: &mut TestClient, message: tokio_tungstenite::tungstenite::Message) {
        client.send(message).await.unwrap();
    }

    /// Sends `resize` and returns the `is_owner` of the reply.
    #[cfg(unix)]
    async fn resize_owner(client: &mut TestClient, timeout: Duration) -> bool {
        use tokio_tungstenite::tungstenite::Message as Ws;
        ws_send(
            client,
            Ws::Text(r#"{"type":"resize","cols":40,"rows":6}"#.into()),
        )
        .await;
        until(client, timeout, "resize size_owner", |v| {
            v["type"] == "size_owner"
        })
        .await["is_owner"]
            == true
    }

    /// The viewer's input frames, then `barriers` control messages that each reply
    /// `size_owner{is_owner:false}`. The handler reads frames in order, so the replies show the
    /// input frames were already dropped. The owner then types a marker that must land.
    #[cfg(unix)]
    async fn assert_viewer_input_dropped(
        viewer: &mut TestClient,
        owner: &mut TestClient,
        sink: &std::path::Path,
        barriers: &[&str],
        timeout: Duration,
    ) {
        use tokio_tungstenite::tungstenite::Message as Ws;
        ws_send(viewer, Ws::Binary(b"VIEWER-KEY\r".to_vec().into())).await;
        ws_send(
            viewer,
            Ws::Text(r#"{"type":"paste","text":"VIEWER-PASTE","submit":true}"#.into()),
        )
        .await;
        for barrier in barriers {
            ws_send(viewer, Ws::Text((*barrier).into())).await;
        }
        for _ in barriers {
            let reply = until(viewer, timeout, "barrier size_owner", |v| {
                v["type"] == "size_owner"
            })
            .await;
            assert_eq!(reply["is_owner"], false, "{reply}");
        }

        // Negative control: the owner's input takes the same paths and lands.
        ws_send(owner, Ws::Binary(b"OWNER-KEY\r".to_vec().into())).await;
        ws_send(
            owner,
            Ws::Text(r#"{"type":"paste","text":"OWNER-PASTE","submit":true}"#.into()),
        )
        .await;
        let deadline = tokio::time::Instant::now() + timeout;
        let landed = loop {
            let text = std::fs::read_to_string(sink).unwrap_or_default();
            if text.contains("OWNER-KEY") && text.contains("OWNER-PASTE") {
                break text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "owner input never reached the pane: {text:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            !landed.contains("VIEWER"),
            "viewer input reached the pane: {landed:?}"
        );
    }

    /// Runs `body` against two sockets, then tears the servers down.
    #[cfg(unix)]
    async fn with_two_sockets(
        pane: &str,
        first_read_only: bool,
        second_read_only: bool,
        body: impl AsyncFnOnce(&mut TestClient, &mut TestClient),
    ) {
        use futures_util::FutureExt;
        let timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
        let mut servers = Vec::new();
        let mut clients = Vec::new();
        for read_only in [first_read_only, second_read_only] {
            let server = spawn_live_server_as(pane, None, read_only).await;
            let (client, _) =
                tokio_tungstenite::connect_async(format!("ws://{}/live", server.address))
                    .await
                    .unwrap();
            servers.push(server);
            clients.push(client);
        }
        let mut second = clients.pop().unwrap();
        let mut first = clients.pop().unwrap();
        let checked = std::panic::AssertUnwindSafe(body(&mut first, &mut second))
            .catch_unwind()
            .await;
        let _ = tokio::time::timeout(timeout, first.close(None)).await;
        let _ = tokio::time::timeout(timeout, second.close(None)).await;
        for mut server in servers {
            server.shutdown.cancel();
            let _ = tokio::time::timeout(timeout, server.closed_rx.recv()).await;
            server.server.await.expect("HTTP server exits");
        }
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }

    /// Guards the `read_only` arms of the claim and claim_if_vacant handlers. The binary and
    /// paste terms are pinned by the unit test `input_needs_a_writable_owner`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn read_only_socket_cannot_type_paste_or_claim() {
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("Skipping test: tmux unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sink = dir.path().join("sink");
        let pane = sink_pane("aoe_test_ws_ro_gate", &sink);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(with_two_sockets(
            pane.name(),
            false,
            true,
            async |owner, viewer| {
                use tokio_tungstenite::tungstenite::Message as Ws;
                let timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
                // The lock is vacant: only the read_only arm stops this claim.
                ws_send(viewer, Ws::Text(r#"{"type":"claim_if_vacant"}"#.into())).await;
                let vacant = until(viewer, timeout, "vacant claim size_owner", |v| {
                    v["type"] == "size_owner"
                })
                .await;
                assert_eq!(vacant["is_owner"], false, "{vacant}");
                assert!(resize_owner(owner, timeout).await);
                assert_viewer_input_dropped(
                    viewer,
                    owner,
                    &sink,
                    &[r#"{"type":"claim_if_vacant"}"#, r#"{"type":"claim"}"#],
                    timeout,
                )
                .await;
            },
        ));
    }

    /// Guards the `!is_owner` arms of the binary and paste handlers.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn non_owner_socket_cannot_type_or_paste() {
        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("Skipping test: tmux unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sink = dir.path().join("sink");
        let pane = sink_pane("aoe_test_ws_owner_gate", &sink);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(with_two_sockets(
            pane.name(),
            false,
            false,
            async |owner, viewer| {
                let timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
                assert!(resize_owner(owner, timeout).await);
                assert!(!resize_owner(viewer, timeout).await);
                assert_viewer_input_dropped(
                    viewer,
                    owner,
                    &sink,
                    &[r#"{"type":"claim_if_vacant"}"#],
                    timeout,
                )
                .await;
            },
        ));
    }

    /// A tab that opened while the TUI was in live mode is on the capture fallback. Taking
    /// control must bring it onto the grid on the same socket: reconnecting would release the
    /// lock it just took. The TUI's VT lease here is a stand-in that is never refreshed;
    /// `test_web_claim_moves_the_socket_onto_the_tuis_released_pipe` in tests/e2e covers the
    /// real TUI's release.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_take_over_from_the_tui_moves_the_same_socket_onto_the_grid() {
        use futures_util::FutureExt;
        use tokio_tungstenite::tungstenite::Message as Ws;

        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let pane = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_takeover");
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                pane.name(),
                "-x",
                "40",
                "-y",
                "6",
                "printf 'TAKEOVER'; exec cat",
            ])
            .output()
            .expect("create pane");
        assert!(output.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        // The TUI in live mode: it holds the size lock and the pane's pipe.
        let session = crate::tmux::Session::from_name(pane.name());
        let (tui_size, tui_vt) = ("tui-test-1", "tui-test-vt");
        assert!(session.claim_size_owner(tui_size, SIZE_OWNER_TTL));
        assert!(session.claim_vt_owner(tui_vt, crate::tmux::VT_OWNER_TTL));
        let grid_dir = tempfile::tempdir().unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let progress_timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
            let LiveServer {
                address,
                shutdown,
                mut closed_rx,
                server,
            } = spawn_live_server(pane.name()).await;
            let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/live"))
                .await
                .unwrap();
            let checked = std::panic::AssertUnwindSafe(async {
                client
                    .send(Ws::Text(r#"{"type":"resize","cols":40,"rows":6}"#.into()))
                    .await
                    .unwrap();
                // The capture loop announces the transport on its own task, so it may arrive before
                // or after the resize's size_owner reply.
                let (mut refused, mut fallback) = (None, None);
                until(
                    &mut client,
                    progress_timeout,
                    "size_owner and transport",
                    |v| {
                        match v["type"].as_str() {
                            Some("size_owner") if refused.is_none() => refused = Some(v.clone()),
                            Some("transport") if fallback.is_none() => fallback = Some(v.clone()),
                            _ => {}
                        }
                        refused.is_some() && fallback.is_some()
                    },
                )
                .await;
                let (refused, fallback) = (refused.unwrap(), fallback.unwrap());
                assert_eq!(refused["is_owner"], false, "{refused}");
                assert_eq!(refused["owner"], "tui", "{refused}");
                assert_eq!(fallback["grid"], false, "{fallback}");
                assert_eq!(fallback["reason"], "pipe_owned", "{fallback}");

                // Keep the TUI's pipe lease fresh, so an arming attempt fails on it rather than
                // fork a real pipe helper: the pipe helper is the `aoe` binary.
                assert!(session.claim_vt_owner(tui_vt, crate::tmux::VT_OWNER_TTL));
                client
                    .send(Ws::Text(r#"{"type":"claim"}"#.into()))
                    .await
                    .unwrap();
                let claimed = until(&mut client, progress_timeout, "claimed size_owner", |v| {
                    v["type"] == "size_owner" && v["is_owner"] == true
                })
                .await;
                assert!(claimed.get("owner").is_none(), "{claimed}");

                // Two frames captured after the claim: the loop pass that captured the second
                // began after the claim, so it already made an arming attempt, which failed
                // with no grid to adopt.
                for marker in ["FIRST", "SECOND"] {
                    let typed = crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &target, "-l", marker])
                        .output()
                        .expect("type into pane");
                    assert!(typed.status.success());
                    until(&mut client, progress_timeout, marker, |v| {
                        v["type"] == "frame"
                            && v["content"].as_str().is_some_and(|c| c.contains(marker))
                    })
                    .await;
                }

                // The grid a later attempt adopts, sized to the pane as an armed channel
                // seeds. Unit tests cannot arm a real one.
                let grid = crate::tmux::vt::register_live_for_test(
                    pane.name(),
                    grid_dir.path(),
                    false,
                    false,
                );
                let mut drain = grid.hold_drain_for_test();
                drain.acknowledge_next();
                assert_eq!(
                    grid.set_grid_size_with_deadline(
                        40,
                        6,
                        &crate::tmux::TmuxCommandDeadline::new()
                    ),
                    crate::tmux::vt::VtRefreshResult::Refreshed
                );
                let grid = until(&mut client, progress_timeout, "grid transport", |v| {
                    v["type"] == "transport"
                })
                .await;
                assert_eq!(grid["grid"], true, "{grid}");
                assert!(grid.get("reason").is_none(), "{grid}");
                assert!(closed_rx.try_recv().is_err(), "the socket was not reopened");
                drop(drain);
            })
            .catch_unwind()
            .await;
            let close = tokio::time::timeout(progress_timeout, client.close(None)).await;
            shutdown.cancel();
            let closed = tokio::time::timeout(progress_timeout, closed_rx.recv()).await;
            let served = server.await;
            crate::tmux::vt::unregister_for_test(pane.name());
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            close
                .expect("websocket close completes")
                .expect("close websocket");
            closed
                .expect("upgraded handler exits")
                .expect("handler completion witness");
            served.expect("HTTP server exits");
        });
        session.release_size_owner(tui_size);
    }

    /// Every path that makes a fallback socket the size owner moves it onto the grid, and a
    /// socket that loses the lock gives the grid back while other viewers keep theirs.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_fallback_socket_arms_the_grid_only_while_it_holds_the_size_lock() {
        use futures_util::FutureExt;
        use tokio_tungstenite::tungstenite::Message as Ws;

        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let pane = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_rearm");
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                pane.name(),
                "-x",
                "40",
                "-y",
                "6",
                "printf 'REARM'; exec cat",
            ])
            .output()
            .expect("create pane");
        assert!(output.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        let session = crate::tmux::Session::from_name(pane.name());
        let (tui_size, tui_vt) = ("tui-test-1", "tui-test-vt");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let progress_timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
            let LiveServer {
                address,
                shutdown,
                mut closed_rx,
                server,
            } = spawn_live_server(pane.name()).await;
            let checked = std::panic::AssertUnwindSafe(async {
                for case in [
                    "auto_reclaim",
                    "claim_if_vacant",
                    "resize",
                    "lock_lost_in_window",
                    "lock_lost_after_adoption",
                    "claim_refused_after_adoption",
                ] {
                    // The TUI in live mode holds the size lock and a fresh pipe lease, so an
                    // arming attempt fails on the lease instead of forking a pipe helper.
                    assert!(session.steal_size_owner(tui_size), "{case}");
                    assert!(
                        session.claim_vt_owner(tui_vt, crate::tmux::VT_OWNER_TTL),
                        "{case}"
                    );
                    let (mut client, _) =
                        tokio_tungstenite::connect_async(format!("ws://{address}/live"))
                            .await
                            .unwrap();
                    let own = |v: &serde_json::Value, owner: bool| {
                        v["type"] == "size_owner" && v["is_owner"] == owner
                    };
                    // Auto-reclaim is on by default; these triggers must not lean on it.
                    let fast_off = matches!(case, "claim_if_vacant" | "resize");
                    if fast_off {
                        client
                            .send(Ws::Text(r#"{"type":"cadence","fast":false}"#.into()))
                            .await
                            .unwrap();
                    }
                    client
                        .send(Ws::Text(r#"{"type":"resize","cols":40,"rows":6}"#.into()))
                        .await
                        .unwrap();
                    // The refused resize's reply shows the reader has also applied the cadence.
                    let (mut refused, mut fallback) = (false, None);
                    until(&mut client, progress_timeout, case, |v| {
                        refused |= own(v, false);
                        if v["type"] == "transport" {
                            fallback = Some(v.clone());
                        }
                        refused && fallback.is_some()
                    })
                    .await;
                    let fallback = fallback.unwrap();
                    assert_eq!(fallback["reason"], "pipe_owned", "{case}: {fallback}");

                    let grid_dir = tempfile::tempdir().unwrap();
                    match case {
                        "auto_reclaim" => {
                            client
                                .send(Ws::Text(r#"{"type":"cadence","fast":true}"#.into()))
                                .await
                                .unwrap();
                            session.release_size_owner(tui_size);
                            until(&mut client, progress_timeout, case, |v| own(v, true)).await;
                        }
                        _ => {
                            session.release_size_owner(tui_size);
                            let trigger = if case == "resize" {
                                r#"{"type":"resize","cols":40,"rows":6}"#
                            } else {
                                r#"{"type":"claim_if_vacant"}"#
                            };
                            client.send(Ws::Text(trigger.into())).await.unwrap();
                            until(&mut client, progress_timeout, case, |v| own(v, true)).await;
                        }
                    }
                    if case == "lock_lost_in_window" {
                        // Stolen before any grid exists: the next arming attempt must see it.
                        assert!(session.steal_size_owner(tui_size));
                        until(&mut client, progress_timeout, case, |v| own(v, false)).await;
                    }

                    // The grid an attempt adopts, sized to the pane as an armed channel seeds.
                    let registered = Instant::now();
                    let grid = crate::tmux::vt::register_live_for_test(
                        pane.name(),
                        grid_dir.path(),
                        false,
                        false,
                    );
                    let mut drain = grid.hold_drain_for_test();
                    drain.acknowledge_next();
                    assert_eq!(
                        grid.set_grid_size_with_deadline(
                            40,
                            6,
                            &crate::tmux::TmuxCommandDeadline::new()
                        ),
                        crate::tmux::vt::VtRefreshResult::Refreshed
                    );
                    let viewer = Arc::clone(&grid);

                    if case == "lock_lost_in_window" {
                        // Keep watching until a retry was due, and at least two frames: the
                        // second began after the first, so any attempt this socket would
                        // make has run.
                        let mut frames = 0;
                        while frames < 2 || registered.elapsed() < GRID_REARM_RETRY {
                            let marker = format!("MARK{frames}");
                            frames += 1;
                            let typed = crate::tmux::tmux_command()
                                .args(["send-keys", "-t", &target, "-l", &marker])
                                .output()
                                .expect("type into pane");
                            assert!(typed.status.success());
                            until(&mut client, progress_timeout, &marker, |v| {
                                assert!(
                                    !(v["type"] == "transport" && v["grid"] == true),
                                    "a socket without the lock adopted the grid: {v}"
                                );
                                v["type"] == "frame"
                                    && v["content"]
                                        .as_str()
                                        .is_some_and(|c| c.contains(marker.as_str()))
                            })
                            .await;
                        }
                    } else {
                        let armed = until(&mut client, progress_timeout, case, |v| {
                            v["type"] == "transport" && v["grid"] == true
                        })
                        .await;
                        assert!(armed.get("reason").is_none(), "{case}: {armed}");
                    }
                    let mut after_demotion = None;
                    if case.ends_with("_after_adoption") {
                        assert!(session.steal_size_owner(tui_size));
                        if case == "claim_refused_after_adoption" {
                            // The reader task demotes the socket; the capture loop must notice.
                            client
                                .send(Ws::Text(r#"{"type":"claim_if_vacant"}"#.into()))
                                .await
                                .unwrap();
                        }
                        until(&mut client, progress_timeout, case, |v| {
                            v["type"] == "transport" && v["grid"] == false
                        })
                        .await;
                        after_demotion = Some(Arc::strong_count(&grid));
                        assert!(viewer.is_alive());

                        // Demotion must not end re-arming: the same socket regains the lock.
                        session.release_size_owner(tui_size);
                        client
                            .send(Ws::Text(r#"{"type":"claim_if_vacant"}"#.into()))
                            .await
                            .unwrap();
                        until(&mut client, progress_timeout, case, |v| own(v, true)).await;
                        let rearmed = until(&mut client, progress_timeout, case, |v| {
                            v["type"] == "transport" && v["grid"] == true
                        })
                        .await;
                        assert!(rearmed.get("reason").is_none(), "{case}: {rearmed}");
                    }
                    let close = tokio::time::timeout(progress_timeout, client.close(None)).await;
                    tokio::time::timeout(progress_timeout, closed_rx.recv())
                        .await
                        .expect("upgraded handler exits");
                    // Once the handler is gone no socket handle is left, so a demotion that
                    // already released the grid leaves the same count behind.
                    if let Some(count) = after_demotion {
                        assert_eq!(Arc::strong_count(&grid), count, "demotion kept the grid");
                    }
                    drop(viewer);
                    drop(drain);
                    crate::tmux::vt::unregister_for_test(pane.name());
                    close
                        .expect("websocket close completes")
                        .expect("close websocket");
                }
            })
            .catch_unwind()
            .await;
            shutdown.cancel();
            let served = server.await;
            crate::tmux::vt::unregister_for_test(pane.name());
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            served.expect("HTTP server exits");
        });
        session.release_size_owner(tui_size);
    }

    /// A lock stolen after the channel is acquired but before it is adopted must leave the
    /// socket on capture and release the channel.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_lock_lost_between_acquire_and_adoption_leaves_the_grid_unadopted() {
        use tokio_tungstenite::tungstenite::Message as Ws;

        let _home = crate::session::test_support::isolate_app_dir();
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let pane = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_ws_rearm_gap");
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                pane.name(),
                "-x",
                "40",
                "-y",
                "6",
                "exec cat",
            ])
            .output()
            .expect("create pane");
        assert!(output.status.success());
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        let session = crate::tmux::Session::from_name(pane.name());
        let (tui_size, tui_vt) = ("tui-test-gap", "tui-test-gap-vt");
        assert!(session.steal_size_owner(tui_size));
        assert!(session.claim_vt_owner(tui_vt, crate::tmux::VT_OWNER_TTL));

        let (reached_tx, mut reached_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let hook: RearmHook = Arc::new(move || {
            let _ = reached_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            use futures_util::FutureExt;

            let progress_timeout = crate::tmux::TMUX_COMMAND_TIMEOUT * 3;
            let LiveServer {
                address,
                shutdown,
                mut closed_rx,
                server,
            } = spawn_live_server_with_hook(pane.name(), Some(hook)).await;
            let grid_dir = tempfile::tempdir().unwrap();
            let checked = std::panic::AssertUnwindSafe(async {
                let (mut client, _) =
                    tokio_tungstenite::connect_async(format!("ws://{address}/live"))
                        .await
                        .unwrap();
                let own = |v: &serde_json::Value, owner: bool| {
                    v["type"] == "size_owner" && v["is_owner"] == owner
                };
                client
                    .send(Ws::Text(r#"{"type":"resize","cols":40,"rows":6}"#.into()))
                    .await
                    .unwrap();
                until(&mut client, progress_timeout, "fallback", |v| {
                    v["type"] == "transport"
                })
                .await;
                session.release_size_owner(tui_size);
                client
                    .send(Ws::Text(r#"{"type":"claim_if_vacant"}"#.into()))
                    .await
                    .unwrap();
                until(&mut client, progress_timeout, "claim", |v| own(v, true)).await;

                let grid = crate::tmux::vt::register_live_for_test(
                    pane.name(),
                    grid_dir.path(),
                    false,
                    false,
                );
                let mut drain = grid.hold_drain_for_test();
                drain.acknowledge_next();
                assert_eq!(
                    grid.set_grid_size_with_deadline(
                        40,
                        6,
                        &crate::tmux::TmuxCommandDeadline::new()
                    ),
                    crate::tmux::vt::VtRefreshResult::Refreshed
                );

                // The attempt holds the channel and still passed its first lock check.
                tokio::time::timeout(progress_timeout, reached_rx.recv())
                    .await
                    .expect("re-arm acquired the channel")
                    .expect("hook alive");
                assert!(session.steal_size_owner(tui_size));
                release_tx.send(()).unwrap();

                until(&mut client, progress_timeout, "lock lost", |v| {
                    assert!(
                        !(v["type"] == "transport" && v["grid"] == true),
                        "a socket that lost the lock adopted the grid: {v}"
                    );
                    own(v, false)
                })
                .await;
                // Two frames captured after the demotion. The socket never left the
                // fallback, so the transport it announced stays unchanged.
                for marker in ["FIRST", "SECOND"] {
                    let typed = crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &target, "-l", marker])
                        .output()
                        .expect("type into pane");
                    assert!(typed.status.success());
                    until(&mut client, progress_timeout, marker, |v| {
                        assert!(
                            v["type"] != "transport",
                            "a socket that lost the lock changed transport: {v}"
                        );
                        v["type"] == "frame"
                            && v["content"].as_str().is_some_and(|c| c.contains(marker))
                    })
                    .await;
                }
                let released = Arc::strong_count(&grid);

                let close = tokio::time::timeout(progress_timeout, client.close(None)).await;
                tokio::time::timeout(progress_timeout, closed_rx.recv())
                    .await
                    .expect("upgraded handler exits");
                assert_eq!(
                    Arc::strong_count(&grid),
                    released,
                    "the unadopted channel was kept"
                );
                drop(drain);
                crate::tmux::vt::unregister_for_test(pane.name());
                close
                    .expect("websocket close completes")
                    .expect("close websocket");
            })
            .catch_unwind()
            .await;
            drop(release_tx);
            shutdown.cancel();
            let served = server.await;
            crate::tmux::vt::unregister_for_test(pane.name());
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            served.expect("HTTP server exits");
        });
        session.release_size_owner(tui_size);
    }

    #[test]
    fn pipe_contention_is_named_only_when_it_is_why_the_grid_is_unused() {
        let within = crate::tmux::vt::SCROLLBACK_LINES;
        let cases = [
            (
                false,
                true,
                Some(1),
                within,
                Some(LiveTransportReason::PipeOwned),
            ),
            (true, true, Some(1), within, None),
            (false, false, Some(1), within, None),
            (false, true, Some(2), within, None),
            (false, true, None, within, None),
            (false, true, Some(1), within + 1, None),
        ];
        for (grid, owned, panes, lines, want) in cases {
            assert_eq!(
                transport_reason(grid, owned, panes, lines),
                want,
                "grid={grid} owned={owned} panes={panes:?} lines={lines}"
            );
        }
    }

    /// Closing the tab right after the pane accepts input must not drop the wake that
    /// clears a peer's Ignore. The worker is only polled when the test awaits, so a queued
    /// request that survives `stop` is one this test can see land.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_accepted_input_wake_survives_disconnect() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut managed = crate::session::Instance::new("typed", "/tmp/aoe-typed");
        managed.id = "typed".into();
        managed.source_profile = "default".into();
        managed.parent_session_id = Some("manager".into());
        managed.ignore();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![managed.clone()],
        );
        let storage = crate::session::Storage::open_reference("default").unwrap();
        let expected = crate::daemon::NativePreparationIdentity::from_instance(
            &managed,
            storage.bound_profile_identity().unwrap(),
        );
        let state = crate::server::test_support::build_test_app_state(vec![managed]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let wake = InputWake::spawn((Arc::clone(&state), "typed".into(), expected));
        wake.request();
        wake.stop().await;

        assert!(
            !state
                .session_service
                .is_ignored_on_disk("typed")
                .await
                .unwrap(),
            "accepted input must clear the canonical marker even if the tab closed"
        );
    }

    #[test]
    fn grid_transport_needs_a_single_pane_within_the_grids_scrollback() {
        assert!(grid_transport_eligible(Some(1), 50));
        // Unprobed or split windows are composited from capture-pane.
        assert!(!grid_transport_eligible(None, 50));
        assert!(!grid_transport_eligible(Some(2), 50));
        // A window deeper than the grid keeps that history.
        assert!(!grid_transport_eligible(
            Some(1),
            crate::tmux::vt::SCROLLBACK_LINES + 1
        ));
    }
}
