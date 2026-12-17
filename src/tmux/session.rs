//! tmux session management

use anyhow::{bail, Context, Result};
use std::io::{Seek, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{
    composite::{CapturedPane, PaneGeom, WindowLayout},
    probe_session_existence, refresh_session_cache,
    utils::{append_session_setup_args, is_pane_dead, is_pane_running_shell, PANE_ENV_FILE_PREFIX},
    SessionExistence, SESSION_PREFIX,
};
use crate::cli::truncate_id;
use crate::daemon::AgentPaneIdentity;
use crate::process;
use crate::session::environment::shell_escape_script_word;
use crate::session::Status;
use crate::util::now_ms;

pub struct Session {
    name: String,
}
#[derive(Debug, thiserror::Error)]
#[error("aoe-input-refused: terminal input target changed")]
pub(crate) struct InputTargetChanged;

/// How [`Session::wait_until_ready_in_unless`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyIn {
    /// A ready marker, or two stable captures with no marker, said the pane is ready.
    Ready,
    /// The screen showed a dialog the caller passed.
    Blocked,
    /// The pane was gone or dead.
    PaneGone,
    /// The budget ran out with neither.
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEnvMutation {
    Set { key: String, value: String },
    Unset { key: String },
}

impl PaneEnvMutation {
    pub fn set(key: String, value: String) -> Self {
        Self::Set { key, value }
    }

    pub fn unset(key: String) -> Self {
        Self::Unset { key }
    }

    fn key(&self) -> &str {
        match self {
            Self::Set { key, .. } | Self::Unset { key } => key,
        }
    }
}

/// tmux user options holding the cross-process size-owner lock (see
/// [`Session::claim_size_owner`]). User options ride on the session itself, so
/// the web daemon and the native TUI read and write the same state.
const SIZE_OWNER_OPT: &str = "@aoe_size_owner";
const SIZE_OWNER_HB_OPT: &str = "@aoe_size_owner_hb";

enum SizeRestore<'a> {
    None,
    Current,
    Windows(&'a [u32]),
}

struct AgentResize<'a> {
    window: u32,
    pane: &'a AgentPaneIdentity,
    resized_windows: &'a mut Vec<u32>,
}

/// Outcome of claiming a tmux owner lease. `Held` means a live owner exists;
/// `Error` means tmux could not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerClaim {
    Claimed,
    Held,
    Error,
}

/// tmux user options holding the cross-process VT-pipe owner lock. `tmux
/// pipe-pane` is exclusive per pane: a second process arming it silently
/// kills the first process's forwarder, so two aoe processes previewing the
/// same pane (a second TUI, the serve daemon's web live view) used to fight
/// over the pipe on their re-arm throttles, each flipping the other back to
/// the capture fallback every few seconds. The lock makes arming cooperative:
/// only the holder pipes; everyone else stays on `capture-pane`, which every
/// consumer already falls back to.
const VT_OWNER_OPT: &str = "@aoe_vt_owner";
const VT_OWNER_HB_OPT: &str = "@aoe_vt_owner_hb";
const VT_PIPE_OWNER_OPT: &str = "@aoe_vt_pipe_owner";
const VT_PIPE_PID_OPT: &str = "@aoe_vt_pipe_pid";

/// How long a VT-pipe owner lock survives without a heartbeat before another
/// process may arm over it. The holder refreshes from its sample loop (every
/// viewer samples at least at idle cadence), so a live holder keeps the pipe
/// and a crashed one frees it within this window.
pub const VT_OWNER_TTL: Duration = Duration::from_secs(4);

/// How long a size-owner lock survives without a heartbeat before another
/// client may steal it. Shared by every surface that drives window size (the
/// web PTY relay, the mobile live view, the native TUI) so they age the lock
/// the same and a connected owner is never stolen from mid-use.
pub const SIZE_OWNER_TTL: Duration = Duration::from_secs(4);
/// How often a connected size owner refreshes its heartbeat. Well under
/// [`SIZE_OWNER_TTL`] so a live-but-idle owner keeps the lock while connected;
/// the lock only frees on disconnect/crash (TTL expiry) or explicit take-over.
pub const SIZE_OWNER_HEARTBEAT: Duration = Duration::from_millis(1500);

static OWNER_HEARTBEAT_CLOCK: AtomicU64 = AtomicU64::new(0);

fn next_owner_heartbeat(after: u64) -> u64 {
    let mut current = OWNER_HEARTBEAT_CLOCK.load(Ordering::Relaxed);
    loop {
        let next = now_ms()
            .max(after.saturating_add(1))
            .max(current.saturating_add(1));
        match OWNER_HEARTBEAT_CLOCK.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(observed) => current = observed,
        }
    }
}

/// The active pane's cursor, queried alongside a `capture-pane` so the
/// live-send preview can paint a real cursor (`capture-pane` returns cell
/// text only; tmux's own client draws the cursor from these pane fields).
/// `pane_height` rides along so the renderer can map `y` (counted from the
/// top of the visible screen) onto the bottom-anchored preview output rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneCursor {
    pub x: u16,
    pub y: u16,
    /// `#{cursor_flag}`: 0 when the application hid the cursor (DECTCEM),
    /// e.g. an agent that parks it while "working". Don't paint when false.
    pub visible: bool,
    pub pane_height: u16,
    /// `#{history_size}`: lines currently in the pane's scrollback. The
    /// web live view sizes its virtual scroll spacer off this; absent in
    /// older format strings, in which case it parses as 0.
    pub history_size: u32,
    /// `#{pane_width}`: the live web view compares this against the
    /// viewer's requested grid to detect another writer (e.g. the TUI's
    /// preview sync) resizing the window out from under it. Optional in
    /// the format line; parses as 0 when absent.
    pub pane_width: u16,
    /// `#{alternate_on}`: the pane is on the alternate screen (a
    /// full-screen / TUI app). The alternate screen has no scrollback, so
    /// the live preview's capture-window scroll can't reach the app's own
    /// history; the TUI forwards the wheel to the app instead. Optional in
    /// the format line; parses as `false` when absent.
    pub alternate_on: bool,
    /// `#{mouse_any_flag}`: the foreground app has requested some mouse
    /// tracking mode (it wants mouse events at all). Optional; parses as
    /// `false`.
    pub mouse_tracking: bool,
    /// `#{mouse_sgr_flag}`: the app is in SGR (1006) mouse encoding, so it
    /// will parse the `\e[<..M` wheel bytes the TUI forwards as a mouse
    /// event rather than garbage keystrokes. The wheel is only forwarded
    /// when BOTH this and `mouse_tracking` are set: `mouse_tracking` alone
    /// can mean the legacy X10 encoding, which our SGR bytes would corrupt.
    /// Optional; parses as `false`.
    pub mouse_sgr: bool,
    /// `#{mouse_all_flag}`: the app is in any-event tracking (DEC 1003), so
    /// it wants bare mouse-motion reports even with no button held (hover).
    /// Gates the live preview's motion forwarding: a 1000/1002 app never
    /// expects bare-motion bytes. Optional; parses as `false`.
    pub mouse_all: bool,
    /// Whether `x`/`y` can be trusted to index the captured content. The
    /// terminal-mode flags above (`alternate_on`, `mouse_tracking`,
    /// `mouse_sgr`) are always valid, but `capture_pane_with_cursor` probes
    /// the cursor twice and, if the pane scrolled mid-capture, the row no
    /// longer maps onto the captured rows. It then publishes the cursor with
    /// this `false` so the render skips painting it (avoiding the row-drift
    /// bug), while the wheel forward, which reads only the mode flags, still
    /// works while an agent streams. `parse` sets it `true`; only the
    /// cross-probe check downgrades it.
    pub position_reliable: bool,
    /// Pane 0's rectangle within a composited preview window, or `None` when
    /// the preview shows a single pane.
    ///
    /// Composite content uses the window grid while the cursor and input stay
    /// pane relative. Window chrome can give pane 0 a non-zero origin (#3515),
    /// so full-window consumers add it to cursor coordinates and subtract it
    /// from pointer coordinates. A cropped preview must also account for rows
    /// removed before mapping. Input remains pinned to pane 0 (#435, #488).
    pub composite_pane0: Option<PaneGeom>,
}

/// tmux format line every cursor probe requests, parsed by
/// [`PaneCursor::parse`]. Shared so the plain capture and the composited one
/// cannot drift into asking for different fields.
const CURSOR_FMT: &str = "#{cursor_x} #{cursor_y} #{cursor_flag} #{pane_height} #{history_size} #{pane_width} #{alternate_on} #{mouse_any_flag} #{mouse_sgr_flag} #{mouse_all_flag}";

impl PaneCursor {
    /// Parse the single space-separated line emitted by the
    /// `#{cursor_x} #{cursor_y} #{cursor_flag} #{pane_height}
    /// #{history_size} #{pane_width} #{alternate_on} #{mouse_any_flag}
    /// #{mouse_sgr_flag} #{mouse_all_flag}` format. The trailing fields are
    /// optional so an older four-field line still parses (numeric fields as
    /// 0, flag fields as `false`).
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_whitespace();
        let x = fields.next()?.parse().ok()?;
        let y = fields.next()?.parse().ok()?;
        let flag: u8 = fields.next()?.parse().ok()?;
        let pane_height = fields.next()?.parse().ok()?;
        let history_size = fields.next().and_then(|f| f.parse().ok()).unwrap_or(0);
        let pane_width = fields.next().and_then(|f| f.parse().ok()).unwrap_or(0);
        let alternate_on = fields.next().map(|f| f != "0").unwrap_or(false);
        let mouse_tracking = fields.next().map(|f| f != "0").unwrap_or(false);
        let mouse_sgr = fields.next().map(|f| f != "0").unwrap_or(false);
        let mouse_all = fields.next().map(|f| f != "0").unwrap_or(false);
        Some(Self {
            x,
            y,
            visible: flag != 0,
            pane_height,
            history_size,
            pane_width,
            alternate_on,
            mouse_tracking,
            mouse_sgr,
            mouse_all,
            // A single probe's own position is self-consistent; the
            // cross-probe check in `capture_pane_with_cursor` is the only
            // thing that downgrades this.
            position_reliable: true,
            // A probe describes one pane. The composited paths overwrite this
            // once they know the window really is split.
            composite_pane0: None,
        })
    }
}

/// Reconcile the two cursor probes `capture_pane_with_cursor` takes around the
/// capture. Only the VERTICAL-mapping inputs must be stable across the
/// capture: if `history_size` or `pane_height` changed, the screen scrolled or
/// resized mid-capture and the cursor's row no longer indexes the captured
/// content (the row-drift bug). A blinking cursor or horizontal jitter from an
/// animated TUI (claude's spinner) changes `visible`/`x` every frame but never
/// moves the row, so comparing the whole struct would suppress the cursor on
/// every frame of an actively repainting agent. Keep the post-capture cursor
/// (closest to the freshest content); when the mapping moved, flag the
/// POSITION as unreliable rather than dropping the whole cursor, so the wheel
/// forward (which reads only the always-valid mode flags) still works while an
/// agent streams, while the render skips painting on the drifted row. A probe
/// that didn't parse (pane gone / malformed) carries no trustworthy mode flags
/// either, so the result is `None`.
fn merge_cursor_probes(
    before: Option<PaneCursor>,
    after: Option<PaneCursor>,
) -> Option<PaneCursor> {
    match (before, after) {
        (Some(b), Some(a)) => {
            let position_reliable =
                b.history_size == a.history_size && b.pane_height == a.pane_height;
            Some(PaneCursor {
                position_reliable,
                ..a
            })
        }
        _ => None,
    }
}

/// Split the chained multi-pane capture into one [`CapturedPane`] per pane.
///
/// The output is a flat byte stream of `<sentinel + geometry>` lines each
/// followed by that pane's `capture-pane` rows, so the sentinel is the only
/// frame marker. A pane whose geometry line does not parse is dropped rather
/// than shifting every later pane's content onto the wrong rectangle.
fn parse_pane_segments(raw: &str, sentinel: &str) -> Vec<CapturedPane> {
    let mut panes: Vec<CapturedPane> = Vec::new();
    let mut current: Option<(String, PaneGeom, Vec<&str>)> = None;

    let flush = |panes: &mut Vec<CapturedPane>, entry: Option<(String, PaneGeom, Vec<&str>)>| {
        if let Some((id, geom, lines)) = entry {
            let body = lines.join("\n");
            panes.push(CapturedPane {
                id,
                rows: crate::tmux::vt::capture_rows_padded(
                    body.as_bytes(),
                    geom.width,
                    geom.height,
                ),
                geom,
            });
        }
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix(sentinel) {
            flush(&mut panes, current.take());
            current = rest
                .trim_start()
                .split_once(' ')
                .and_then(|(id, geometry)| {
                    if !id.starts_with('%') {
                        return None;
                    }
                    PaneGeom::parse(geometry).map(|geom| (id.to_string(), geom, Vec::new()))
                });
        } else if let Some((_, _, lines)) = current.as_mut() {
            lines.push(line);
        }
    }
    flush(&mut panes, current.take());
    panes
}

/// Keep mode flags from a lone cursor probe while preventing the renderer from
/// trusting its row. This is the degraded path when tmux omits the post-capture
/// sentinel but still returns the pane capture successfully.
fn unreliable_position(cursor: Option<PaneCursor>) -> Option<PaneCursor> {
    cursor.map(|c| PaneCursor {
        position_reliable: false,
        ..c
    })
}

/// A delta beyond this many rows between a window and its pane is a multi-pane
/// split (the missing rows are other panes), not window chrome.
const MAX_CHROME_ROWS: u16 = 5;

/// Rows of vertical window chrome (the tmux status bar) that sit outside the
/// pane, so a window sized to `H` yields a pane of `H - chrome`. Derived live
/// from `window_height - pane_height` rather than assumed, because whether a
/// detached window's pane reserves the status row varies by tmux version and
/// status setting (off, one line, or multi-line). A delta larger than
/// [`MAX_CHROME_ROWS`] is a split layout, not chrome, and resolves to 0 so a
/// caller never balloons the window chasing a pane height `resize-window`
/// cannot deliver.
fn chrome_rows(window_height: u16, pane_height: u16) -> u16 {
    let delta = window_height.saturating_sub(pane_height);
    if delta <= MAX_CHROME_ROWS {
        delta
    } else {
        0
    }
}

/// One live-view capture of a session's window.
#[derive(Debug, Default)]
pub(crate) struct WindowCapture {
    pub(crate) content: String,
    pub(crate) cursor: Option<PaneCursor>,
    /// Rows of `content` that soft-wrap onto the next row, ascending.
    pub(crate) wrapped: Vec<u32>,
}

/// A `capture-pane` result: its output, or `None` when tmux reported failure.
fn capture_output(success: bool, stdout: &[u8]) -> Option<String> {
    success.then(|| String::from_utf8_lossy(stdout).into_owned())
}

/// `capture-pane` of `target`'s last `lines` rows with escapes on `command`, a tmux invocation.
fn capture_target_command(
    mut command: std::process::Command,
    target: &str,
    lines: usize,
) -> std::process::Command {
    command.args([
        "capture-pane",
        "-t",
        target,
        "-p",
        "-e",
        "-S",
        &format!("-{lines}"),
    ]);
    command
}

/// Capture `pane_id` only while `session_name` still lists it. Membership comes from the
/// session's own pane list, not the bare id, which resolves through whichever session sharing a
/// linked window was active last. One tmux call frames its markers with a per-call nonce that
/// pane output cannot contain, so screen text never reads as a membership result.
fn capture_pane_in_session(
    pane_id: &str,
    session_name: &str,
    lines: usize,
) -> std::io::Result<Option<String>> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let mut command = crate::tmux::tmux_command();
    command.args([
        "list-panes",
        "-s",
        "-t",
        &format!("={session_name}:"),
        "-F",
        &format!("{nonce}:#{{pane_id}}"),
        ";",
        "display-message",
        "-p",
        &format!("{nonce}:capture"),
        ";",
        "capture-pane",
        "-t",
        pane_id,
        "-p",
        "-e",
        "-S",
        &format!("-{lines}"),
    ]);
    let output = match crate::tmux::TmuxCommandDeadline::new().run(&mut command) {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(text) = capture_output(output.status.success(), &output.stdout) else {
        return Ok(None);
    };
    // One line per pane per window link. Matched here, not with `list-panes -f`, which needs
    // tmux 3.2.
    let (listing, capture) = text
        .split_once(&format!("{nonce}:capture\n"))
        .unwrap_or_default();
    let owned = listing
        .lines()
        .any(|line| line.strip_prefix(&nonce).and_then(|l| l.strip_prefix(':')) == Some(pane_id));
    Ok(owned.then(|| capture.to_owned()))
}

impl Session {
    pub fn new(id: &str, title: &str) -> Result<Self> {
        Ok(Self {
            name: Self::resolve_name(id, title),
        })
    }

    /// Construct a Session from a pre-computed tmux session name.
    pub fn from_name(name: &str) -> Self {
        Self {
            name: name.to_string(),
        }
    }

    /// The name of the tmux session to ACT on for this session id: the
    /// title-derived name normally, or the live session carrying this id's
    /// `_<id8>` tail when the stored title has moved out from under it (a
    /// smart rename, or a manual rename whose tmux rename failed). See
    /// `crate::tmux::live_session_name` (crate-private); every lifecycle operation
    /// resolves through here so trash/archive/attach/status target the pane
    /// that is actually running and `create` adopts it instead of spawning a
    /// second agent beside it.
    ///
    /// Use [`Self::generate_name`] instead only to compute the name a session
    /// should be renamed TO.
    pub fn resolve_name(id: &str, title: &str) -> String {
        crate::tmux::live_agent_session_name(id, &Self::generate_name(id, title))
    }

    /// [`Self::resolve_name`] for **render paths**: answered from the shared
    /// snapshot only, never refreshing. A stale snapshot yields the derived
    /// name until the background snapshot poller refreshes it; paint must
    /// never wait on tmux.
    pub(crate) fn resolve_name_for_display(id: &str, title: &str) -> String {
        crate::tmux::agent_session_name_for_display(id, &Self::generate_name(id, title))
    }

    /// Purely derive the tmux session name from a session id and title, with no
    /// reference to what is live. Callers that want the session's CURRENT name
    /// want [`Self::resolve_name`].
    pub fn generate_name(id: &str, title: &str) -> String {
        let safe_title = sanitize_session_name(title);
        format!("{}{}_{}", SESSION_PREFIX, safe_title, truncate_id(id, 8))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn exists(&self) -> bool {
        crate::tmux::session_exists(&self.name)
    }

    pub(crate) fn exists_live(&self) -> bool {
        crate::tmux::session_exists_live(&self.name)
    }
    pub(crate) fn exists_with_deadline(&self, deadline: &crate::tmux::TmuxCommandDeadline) -> bool {
        let mut command = crate::tmux::tmux_command();
        command
            .args(["has-session", "-t"])
            .arg(format!("={}", self.name));
        deadline
            .run(&mut command)
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// Tri-state existence probe that distinguishes "the tmux server
    /// confirmed this session is gone" from "the tmux server was
    /// unreachable, so we don't actually know". See [`SessionExistence`].
    /// Callers that would otherwise latch a destructive or error state on a
    /// plain `false` from [`Self::exists`] should use this instead.
    pub fn existence(&self) -> SessionExistence {
        probe_session_existence(&self.name)
    }

    pub fn create(&self, working_dir: &str, command: Option<&str>, profile: &str) -> Result<()> {
        self.create_with_size(working_dir, command, None, profile)
    }

    /// `profile` selects which config layer governs the `[tmux]` options this
    /// applies (see `crate::tmux::tmux_option_config`); pass the session's own
    /// profile so its overrides win over the global config.
    pub fn create_with_size(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
    ) -> Result<()> {
        self.create_with_size_env(working_dir, command, size, profile, &[])
    }

    /// Like [`Self::create_with_size`], but also applies `extra_env` mutations
    /// in the pane process through a protected, one-shot file.
    ///
    /// Environment values and the launch command never enter tmux client argv,
    /// pane start-command metadata, or tmux's persistent session environment.
    /// The short pane command runs the file as a POSIX script; that script
    /// applies shell-escaped exports and explicit unsets, then unlinks itself
    /// before executing the requested command.
    /// The non-secret OMP launch ID remains a tmux `-e` value so capture can
    /// query it. Desktop/session values retain the existing tmux environment
    /// behavior used by later panes.
    pub fn create_with_size_env(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
        extra_env: &[PaneEnvMutation],
    ) -> Result<()> {
        self.create_with_size_env_inner(working_dir, command, size, profile, extra_env, &[], None)
            .map(|_| ())
    }

    /// Create a pane whose container runtime reads target environment values
    /// from an inherited env-file descriptor. The target keys never enter the
    /// host pane environment.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_with_size_env_and_container_env(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
        extra_env: &[PaneEnvMutation],
        container_env: &[(String, String)],
        scope: Option<&crate::process::systemd::ScopePrefix>,
    ) -> Result<Option<crate::session::LegacyToolObservation>> {
        self.create_with_size_env_inner(
            working_dir,
            command,
            size,
            profile,
            extra_env,
            container_env,
            scope,
        )
    }

    /// The scope is frozen and durably recorded by the caller before physical pane birth.
    #[allow(clippy::too_many_arguments)]
    fn create_with_size_env_inner(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
        extra_env: &[PaneEnvMutation],
        container_env: &[(String, String)],
        scope: Option<&crate::process::systemd::ScopePrefix>,
    ) -> Result<Option<crate::session::LegacyToolObservation>> {
        if self.exists_live() {
            return Ok(None);
        }

        // tmux silently falls back to $HOME for a missing `-c` directory.
        let working_dir_path = std::path::Path::new(working_dir);
        if !working_dir_path.is_dir() {
            bail!(
                "Cannot create tmux session '{}': working directory '{}' does not exist \
                 or is not a directory (tmux would otherwise silently fall back to $HOME)",
                self.name,
                working_dir
            );
        }

        // Diagnostic for #3265 ("fresh/restarted panes spawn with the wrong
        // cwd"): log the exact `-c` value this spawn resolved to, plus its
        // canonicalized form, so a future recurrence (if the guard above
        // doesn't catch it, e.g. a permissions issue rather than a missing
        // path) leaves direct evidence of what `working_dir` actually was at
        // the moment of the `tmux new-session` call, instead of requiring a
        // fresh repro under instrumentation.
        tracing::debug!(target: "tmux.command",
            session = %self.name,
            working_dir,
            working_dir_canonical = %working_dir_path
                .canonicalize()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|e| format!("<canonicalize failed: {e}>")),
            "resolved working directory for tmux new-session"
        );

        let config = super::tmux_option_config(profile);

        // Forward the host desktop env so agents and browsers they open reach it.
        let mut protected_env =
            launch_script_env(crate::session::environment::inherited_host_env(profile));
        let mut tmux_env: Vec<(&str, &str)> = Vec::new();
        for mutation in extra_env {
            let key = mutation.key();
            if !crate::session::environment::is_valid_env_key(key) {
                tracing::warn!(target: "session.create", "invalid pane environment key '{}'; skipping", key);
                continue;
            }
            match mutation {
                PaneEnvMutation::Set { key, value }
                    if matches!(
                        key.as_str(),
                        crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY
                            | crate::tmux::env::AOE_TERMINAL_HANDOFF_ID_KEY
                            | crate::tmux::env::AOE_TERMINAL_HANDOFF_GENERATION_KEY
                    ) =>
                {
                    tmux_env.push((key.as_str(), value.as_str()));
                }
                _ => protected_env.push(mutation.clone()),
            }
        }

        let mut env_file = EphemeralEnvFile::create(&protected_env, container_env)?;
        let wrapped_command = env_file.wrap_command(command, scope)?;
        let mut args = build_create_args(
            &self.name,
            working_dir,
            &tmux_env,
            Some(&wrapped_command),
            size,
        );
        args.splice(
            1..1,
            [
                "-P".to_owned(),
                "-F".to_owned(),
                "#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{socket_path}".to_owned(),
            ],
        );
        let target = format!("={}:", self.name);
        append_session_setup_args(&mut args, &target, &config, None);
        crate::tmux::append_session_kind_args(&mut args, &target, crate::tmux::SessionKind::Agent);
        if let Some(source) = extra_env.iter().find_map(|mutation| match mutation {
            PaneEnvMutation::Set { key, value } if key == crate::hooks::SESSION_SOURCE_ENV => {
                uuid::Uuid::parse_str(value).ok().map(|_| value)
            }
            _ => None,
        }) {
            args.extend([
                ";".into(),
                "set-option".into(),
                "-pF".into(),
                "-t".into(),
                target,
                "@aoe-hook-launch".into(),
                format!("#{{pane_pid}}:{source}"),
            ]);
        }

        let output = crate::tmux::tmux_command().arg("-u").args(&args).output()?;

        // Never log argv: the pane command can contain legacy credentials.
        tracing::debug!(
            target: "tmux.command",
            session = %self.name,
            arg_count = args.len(),
            "tmux new-session completed"
        );

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Failed to create tmux session: {}", stderr);
        }

        // The pane unlinking the file acknowledges it; tmux `-d` can return first.
        if !env_file.wait_until_consumed(Duration::from_secs(5)) {
            refresh_session_cache();
            let _ = self.kill();
            bail!("Pane did not consume its protected launch script");
        }
        env_file.disarm();
        super::refresh_session_cache();

        Ok(
            match super::utils::created_pane_observation(&output.stdout) {
                Ok(pane) => Some(pane),
                Err(error) => {
                    tracing::warn!(target: "tmux.command", session = %self.name, error = %format_args!("{error:#}"), "created pane identity is unproven");
                    None
                }
            },
        )
    }

    pub fn is_pane_dead(&self) -> bool {
        is_pane_dead(&self.name)
    }

    pub fn is_pane_running_shell(&self) -> bool {
        is_pane_running_shell(&self.name)
    }

    /// Revive a dead pane in place via `tmux respawn-pane -k` without
    /// tearing down the surrounding tmux session.
    ///
    /// When `remain-on-exit on` is set, a pane whose process has exited
    /// stays around as a dead pane and the tmux session remains. The
    /// normal restart flow (kill-session + new-session) is correct for
    /// that case, but kill-session can race against the session cache:
    /// process-tree kill of a defunct pid stalls on macOS, and the
    /// subsequent kill can run while exists() still sees the cached
    /// entry, leaving the dead pane in place. Respawning first puts the
    /// pane back into a live state so the kill path proceeds cleanly.
    ///
    /// Returns `Ok(true)` if the first window's pane was dead and was
    /// respawned with `command` (using `working_dir` as the cwd). Returns
    /// `Ok(false)` if the pane is alive (no action taken) or the session
    /// does not exist. Returns `Err` if tmux respawn-pane fails.
    pub fn respawn_dead_pane(&self, working_dir: &str, command: Option<&str>) -> Result<bool> {
        if !self.exists() {
            return Ok(false);
        }
        if !self.is_pane_dead() {
            return Ok(false);
        }

        // `^` is the window's active pane; `.0` would be base-index
        // sensitive. See #435, #488. The `-k` flag forces respawn past the
        // remembered exit status; without it tmux refuses to respawn.
        let target = format!("={}:^", self.name);
        let mut args: Vec<String> = vec![
            "respawn-pane".to_string(),
            "-k".to_string(),
            "-t".to_string(),
            target,
            "-c".to_string(),
            working_dir.to_string(),
        ];
        if let Some(cmd) = command {
            args.push(cmd.to_string());
        }

        let output = crate::tmux::tmux_command().args(&args).output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Failed to respawn dead pane: {}", stderr);
        }

        super::refresh_session_cache();
        Ok(true)
    }

    pub fn kill(&self) -> Result<()> {
        // Retain the exact agent pane until kill-session removes it. Otherwise process-tree
        // teardown can delete the last pane/server before the kill command reaches tmux.
        if let Some(pane) = super::first_pane_id(&self.name) {
            let output = crate::tmux::tmux_query_command()
                .args(["set-option", "-p", "-t", &pane, "remain-on-exit", "on"])
                .output()?;
            if !output.status.success() {
                bail!(
                    "Failed to retain tmux pane for teardown: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        // Descendants may survive the SIGHUP sent by tmux.
        if let Some(pane_pid) = self.get_pane_pid() {
            process::kill_process_tree(pane_pid);
        }

        super::utils::kill_session_if_present(&self.name)?;

        refresh_session_cache();

        Ok(())
    }

    pub fn rename(&self, new_name: &str) -> Result<()> {
        if !self.exists() {
            return Ok(());
        }

        let mut command = crate::tmux::tmux_command();
        command.args([
            "rename-session",
            "-t",
            &format!("={}:", self.name),
            new_name,
        ]);
        let output = crate::tmux::run_tmux_command_with_timeout(&mut command)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Failed to rename tmux session: {}", stderr);
        }

        Ok(())
    }

    pub fn attach(&self) -> Result<()> {
        if !self.exists() {
            bail!("Session does not exist: {}", self.name);
        }
        let target = format!("={}:", self.name);

        let switch_existing = if crate::tmux::utils::inside_tmux() {
            match crate::tmux::current_session_for_current_pane()? {
                Some(current) => Session::from_name(&current.name)
                    .is_attached()
                    .ok_or_else(|| anyhow::anyhow!("Caller tmux client state is unavailable"))?,
                None => false,
            }
        } else {
            false
        };
        let mut command = crate::tmux::tmux_command();
        if switch_existing {
            command.args(["switch-client", "-t", &target]);
        } else {
            // An inherited TMUX without a caller client must not block a fresh client.
            command
                .args(["attach-session", "-t", &target])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE");
        }
        let status = command.status()?;
        if !status.success() {
            let diag = self.diagnose_attach_failure();
            bail!(
                "Failed to attach to tmux session '{}' (exit {}): {}",
                self.name,
                status.code().unwrap_or(-1),
                diag
            );
        }

        Ok(())
    }

    /// Collect diagnostic info after a failed attach attempt.
    fn diagnose_attach_failure(&self) -> String {
        let mut info = Vec::new();
        info.push(format!("exists={}", self.exists()));
        info.push(format!("pane_dead={}", self.is_pane_dead()));

        if let Ok(output) = crate::tmux::tmux_command()
            .args([
                "display-message",
                "-t",
                &format!("={}:", self.name),
                "-p",
                "#{session_attached} #{pane_pid} #{pane_dead}",
            ])
            .output()
        {
            let msg = String::from_utf8_lossy(&output.stdout);
            info.push(format!("tmux_info={}", msg.trim()));
        }

        if let Ok(pane) = self.capture_pane(5) {
            let trimmed = pane.trim();
            if !trimmed.is_empty() {
                info.push(format!("pane_content={}", trimmed));
            }
        }

        info.join(", ")
    }

    /// Return a conservative Unix epoch millisecond watermark for the tmux
    /// session creation time.
    ///
    /// `#{session_created}` has one-second precision, so migration rounds it
    /// to the end of that second. A legacy breadcrumb from the same second is
    /// deliberately not proof that OMP rewrote it after launch.
    pub fn created_at_ms(&self) -> Result<u64> {
        let output = crate::tmux::tmux_command()
            .args([
                "display-message",
                "-t",
                &format!("={}:", self.name),
                "-p",
                "#{session_created}",
            ])
            .output()?;
        if !output.status.success() {
            bail!(
                "Failed to read creation time for tmux session '{}'",
                self.name
            );
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let seconds = raw.trim().parse::<u64>().map_err(|_| {
            anyhow::anyhow!(
                "tmux session '{}' reported an invalid creation time",
                self.name
            )
        })?;
        seconds
            .checked_mul(1000)
            .and_then(|millis| millis.checked_add(999))
            .ok_or_else(|| anyhow::anyhow!("tmux session '{}' creation time overflowed", self.name))
    }

    /// Return the TTY device for the agent pane.
    ///
    /// OMP uses this device to key its terminal-session breadcrumb. Target the
    /// first window's first pane for the same reason as [`Self::capture_pane`].
    pub fn pane_tty(&self) -> Result<String> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let target = self.live_pane_target_with_deadline(&deadline)?;
        let output = deadline.run(crate::tmux::tmux_command().args([
            "display-message",
            "-t",
            &target,
            "-p",
            "#{pane_tty}",
        ]))?;
        if !output.status.success() {
            bail!("Failed to read pane TTY for tmux session '{}'", self.name);
        }
        let tty = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if tty.is_empty() {
            bail!("tmux session '{}' reported an empty pane TTY", self.name);
        }
        Ok(tty)
    }

    /// The pane's last `lines` of history, or `""` when the session is gone or tmux could not
    /// capture it. Use [`Self::try_capture_pane`] where that failure must not read as a blank pane.
    pub fn capture_pane(&self, lines: usize) -> Result<String> {
        Ok(self.capture(lines)?.unwrap_or_default())
    }

    /// Like [`Self::capture_pane`], but a missing session or a failed `capture-pane` is an error.
    pub fn try_capture_pane(&self, lines: usize) -> Result<String> {
        self.capture(lines)?
            .ok_or_else(|| anyhow::anyhow!("could not capture tmux session '{}'", self.name))
    }

    /// [`Self::try_capture_pane`] of exactly `pane`, a `#{pane_id}`, never a re-resolved one.
    pub fn try_capture_pane_in(&self, pane: &str, lines: usize) -> Result<String> {
        self.try_capture_pane_in_with(pane, lines, &crate::tmux::TmuxCommandDeadline::new())
    }

    /// [`Self::try_capture_pane_in`] within `deadline`; a capture it cuts off is an error.
    pub(crate) fn try_capture_pane_in_with(
        &self,
        pane: &str,
        lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<String> {
        self.capture_target(pane, lines, deadline)?
            .ok_or_else(|| anyhow::anyhow!("could not capture tmux pane '{pane}'"))
    }

    /// `None` when the session is gone or `capture-pane` failed; `Err` when tmux could not run.
    fn capture(&self, lines: usize) -> Result<Option<String>> {
        self.capture_with(lines, &crate::tmux::TmuxCommandDeadline::new())
    }

    fn capture_with(
        &self,
        lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Option<String>> {
        if crate::tmux::session_exists_from_cache(&self.name) != Some(true)
            && !self.exists_with_deadline(deadline)
        {
            return Ok(None);
        }
        let target = self.live_pane_target_with_deadline(deadline)?;
        self.capture_target(&target, lines, deadline)
    }

    /// `None` when the capture failed or `deadline` cut it off, as a wedged server would.
    fn capture_target(
        &self,
        target: &str,
        lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Option<String>> {
        let mut command = capture_target_command(crate::tmux::tmux_command(), target, lines);
        match deadline.run(&mut command) {
            Ok(output) => Ok(capture_output(output.status.success(), &output.stdout)),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Capture a pane the caller already resolved, skipping the existence and pane-id probes.
    /// `None` when the capture failed or the pane no longer belongs to this session, so a stale
    /// or moved id never reads as a blank pane.
    pub(crate) fn capture_pane_at(&self, pane_id: &str, lines: usize) -> Option<String> {
        capture_pane_in_session(pane_id, &self.name, lines)
            .ok()
            .flatten()
    }

    /// Capture this session's first agent pane, ignoring any VT channel. For callers whose channel
    /// pane was just rejected, so the same pane is never re-selected.
    pub(crate) fn capture_first_pane(&self, lines: usize) -> Option<String> {
        let pane_id = super::utils::first_pane_id_with_deadline(
            &self.name,
            &crate::tmux::TmuxCommandDeadline::new(),
        )?;
        self.capture_pane_at(&pane_id, lines)
    }

    /// Wait for any known marker, or for two stable captures when no marker exists.
    /// Each capture is cut off at the budget, so a wedged tmux server can't hold the wait past it.
    /// Returns false when the budget ran out first.
    pub fn wait_until_ready(
        &self,
        max_wait: std::time::Duration,
        ready_markers: &[impl AsRef<str>],
    ) -> bool {
        self.wait_until_ready_unless(max_wait, ready_markers, |_| None::<()>)
            .unwrap_or(false)
    }

    /// [`Self::wait_until_ready`] that also stops at once with `Err` when
    /// `blocked` recognizes the plain-text screen as a dialog.
    pub fn wait_until_ready_unless<B>(
        &self,
        max_wait: std::time::Duration,
        ready_markers: &[impl AsRef<str>],
        blocked: impl Fn(&str) -> Option<B>,
    ) -> Result<bool, B> {
        let deadline = std::time::Instant::now() + max_wait;
        Self::poll_until_ready(deadline, ready_markers, blocked, |deadline| {
            Ok(self.capture_with(0, deadline).ok().flatten())
        })
    }

    /// [`Self::wait_until_ready`] reading only `pane`, a `#{pane_id}`, and stopping at once
    /// when `blocked` recognizes the plain-text screen as a dialog, which can replace the ready
    /// caption a marker wait looks for. A pane that is gone or dead is reported rather than
    /// waited out.
    pub fn wait_until_ready_in_unless(
        &self,
        pane: &str,
        max_wait: std::time::Duration,
        ready_markers: &[impl AsRef<str>],
        blocked: impl Fn(&str) -> bool,
    ) -> ReadyIn {
        let waited = Self::poll_until_ready(
            std::time::Instant::now() + max_wait,
            ready_markers,
            |screen| blocked(screen).then_some(ReadyIn::Blocked),
            |deadline| {
                let mut probe = crate::tmux::tmux_command();
                probe.args(["display-message", "-p", "-t", pane, "#{pane_dead}"]);
                let live = match deadline.run(&mut probe) {
                    Ok(live) => live,
                    // A probe the budget cut off says nothing about the pane yet.
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Ok(None),
                    Err(_) => return Err(ReadyIn::PaneGone),
                };
                if !live.status.success() || String::from_utf8_lossy(&live.stdout).trim() != "0" {
                    return Err(ReadyIn::PaneGone);
                }
                // An unreadable capture is "nothing to see yet", like a pane that has not
                // drawn its caption.
                Ok(self.capture_target(pane, 0, deadline).ok().flatten())
            },
        );
        match waited {
            Ok(true) => ReadyIn::Ready,
            Ok(false) => ReadyIn::TimedOut,
            Err(outcome) => outcome,
        }
    }

    fn poll_until_ready<B>(
        deadline: std::time::Instant,
        ready_markers: &[impl AsRef<str>],
        blocked: impl Fn(&str) -> Option<B>,
        capture: impl Fn(&crate::tmux::TmuxCommandDeadline) -> Result<Option<String>, B>,
    ) -> Result<bool, B> {
        let poll_interval = std::time::Duration::from_millis(200);
        let ready_markers: Vec<String> = ready_markers
            .iter()
            .map(|marker| marker.as_ref().to_lowercase())
            .collect();
        let mut last: Option<String> = None;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(poll_interval);
            let Some(now) = capture(&crate::tmux::TmuxCommandDeadline::until(deadline))? else {
                continue;
            };
            #[cfg(test)]
            tests::observe_ready_capture(&now);
            let screen = crate::tmux::utils::strip_ansi(&now);
            if let Some(blocker) = blocked(&screen) {
                return Err(blocker);
            }
            if !ready_markers.is_empty() {
                let screen = screen.to_lowercase();
                if ready_markers.iter().any(|m| screen.contains(m)) {
                    return Ok(true);
                }
                continue;
            }
            if now.trim().len() > 20 {
                if last.as_deref() == Some(now.as_str()) {
                    return Ok(true);
                }
                last = Some(now);
            }
        }
        Ok(false)
    }

    /// Capture the whole first window, panes composited, for the passive
    /// preview.
    ///
    /// [`capture_pane`](Self::capture_pane) shows `^` and nothing else, so a
    /// user who splits the window watches aoe go blind to everything but the
    /// agent's own pane. This reads every pane and lays them back out on the
    /// window grid. Input is untouched and still pinned to `^` (#435, #488):
    /// compositing is read-only, so the mis-targeted-keystroke class of bug
    /// that the pin exists to prevent cannot arise here.
    ///
    /// The single-pane case, which is almost every session, costs the same one
    /// fork as before: the pane count rides along as a header on the capture
    /// that was already being taken, and its bytes are returned verbatim
    /// (scrollback and all). Only a genuinely split window pays a second fork,
    /// and that one is chained so it stays a single `tmux` invocation no matter
    /// how many panes there are.
    ///
    /// A zoomed pane (`C-b z`) is treated as unsplit and takes the same
    /// single-pane path, because tmux reports zoomed panes at overlapping
    /// rectangles that the compositor cannot tile.
    ///
    /// Splits lose scrollback: panes have independent histories, so there is no
    /// coherent way to stack them, and the composite covers the visible window
    /// only. The preview's scroll offset clamps itself to the shorter capture,
    /// so this reads as "a split window doesn't scroll back" rather than
    /// misbehaving.
    /// Composite window capture plus pane 0's cursor, for the live preview.
    ///
    /// The probe targets `^`, the pane that receives input, rather than the
    /// window whose format fields resolve against whichever pane is selected.
    /// On a composite, `pane_height`/`pane_width` are rebased to the window and
    /// [`PaneCursor::composite_pane0`] retains pane 0's coordinate frame.
    pub fn capture_window_composited_with_cursor(
        &self,
        lines: usize,
    ) -> Result<(String, Option<PaneCursor>)> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.capture_window_composited_with_cursor_with_deadline(lines, &deadline)
    }

    pub(crate) fn capture_window_composited_with_cursor_with_deadline(
        &self,
        lines: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<(String, Option<PaneCursor>)> {
        self.capture_window(lines, false, None, None, deadline)
            .map(|capture| (capture.content, capture.cursor))
    }

    /// [`Self::capture_window_composited_with_cursor`] plus which rows
    /// soft-wrap, for the Web dashboard. A composited window reports none.
    /// Reuses `pane0` across calls so a steady poll skips the `list-panes`
    /// fork; a failed or empty capture clears it, so a blank pane re-lists
    /// panes on every call. A pane moved to another session is
    /// followed until the live loop's 1 s pane probe drops the cache, since a
    /// membership check per capture would cost the fork this avoids.
    pub(crate) fn capture_window_with_wraps_cached(
        &self,
        lines: usize,
        pane0: &mut Option<String>,
    ) -> Result<WindowCapture> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        if pane0.is_none() {
            *pane0 = super::utils::first_pane_id_with_deadline(&self.name, &deadline);
        }
        let mut capture = self.capture_window(lines, true, pane0.as_deref(), None, &deadline);
        if capture.is_err() && pane0.is_some() {
            // The cached pane may have exited; retry once with a fresh pane 0.
            *pane0 = super::utils::first_pane_id_with_deadline(&self.name, &deadline);
            capture = self.capture_window(lines, true, pane0.as_deref(), None, &deadline);
        }
        if !matches!(&capture, Ok(c) if !c.content.is_empty()) {
            *pane0 = None;
        }
        capture
    }

    pub(crate) fn capture_bound_window_with_wraps(
        &self,
        lines: usize,
        receipt: &crate::session::LegacyToolObservation,
    ) -> Result<WindowCapture> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let pane = &receipt.identity.pane_id;
        let capture = self.capture_window(lines, true, Some(pane), Some(receipt), &deadline)?;
        anyhow::ensure!(
            super::utils::observe_input_pane(&self.name, pane, &deadline)? == *receipt,
            InputTargetChanged
        );
        Ok(capture)
    }

    fn capture_window(
        &self,
        lines: usize,
        with_wraps: bool,
        known_pane0: Option<&str>,
        bound: Option<&crate::session::LegacyToolObservation>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<WindowCapture> {
        /// Gates the window-dimensions line. A chained `display-message` can
        /// silently produce nothing while the invocation still exits 0 (the
        /// same hazard `is_probe_line` guards in the vt seed path), and without
        /// a sentinel the capture's first row would be mistaken for the header
        /// and dropped from the fallback content.
        const WINDOW_SENTINEL: &str = "@@aoe-win@@";
        /// Gates the cursor line, for the same reason.
        const CURSOR_SENTINEL: &str = "@@aoe-cur@@";
        /// Gates the post-capture cursor probe. Comparing it with the first
        /// probe proves that the pane row still indexes the captured bytes.
        const AFTER_CURSOR_SENTINEL: &str = "@@aoe-after-cur@@";

        let pane0 = match known_pane0 {
            Some(pane) => pane.to_string(),
            None => super::utils::first_pane_id_with_deadline(&self.name, deadline)
                .ok_or_else(|| anyhow::anyhow!("No agent pane in session {}", self.name))?,
        };
        let scoped;
        let window = match bound {
            Some(receipt) => {
                scoped = format!("{}:.{pane0}", receipt.identity.session_id);
                scoped.as_str()
            }
            None => pane0.as_str(),
        };
        let start = format!("-{}", lines);
        let joined_mark = with_wraps.then(crate::tmux::wraps::sentinel);
        let mut command = bound.map_or_else(crate::tmux::tmux_command, |receipt| {
            crate::tmux::tmux_query_command_for_socket(&receipt.server.socket)
        });
        command.args([
            "display-message",
            "-p",
            "-t",
            window,
            "-F",
            &format!(
                "{WINDOW_SENTINEL} #{{window_panes}} #{{window_width}} #{{window_height}} #{{window_zoomed_flag}}"
            ),
            ";",
            "display-message",
            "-p",
            "-t",
            window,
            "-F",
            &format!("{CURSOR_SENTINEL} {CURSOR_FMT}"),
            ";",
            "capture-pane",
            "-t",
            window,
            "-p",
            "-e",
            // Keep trailing bg fills, matching the VT path.
            "-N",
            "-S",
            &start,
            ";",
        ]);
        // The same window with wrapped rows joined, for the wrap flags.
        if let Some(mark) = &joined_mark {
            command.args([
                "display-message",
                "-p",
                "-t",
                window,
                mark,
                ";",
                "capture-pane",
                "-t",
                window,
                "-p",
                "-J",
                "-S",
                &start,
                ";",
            ]);
        }
        command.args([
            "display-message",
            "-p",
            "-t",
            window,
            "-F",
            &format!("{AFTER_CURSOR_SENTINEL} {CURSOR_FMT}"),
        ]);
        let output = deadline.run(&mut command)?;

        if !output.status.success() {
            return Ok(WindowCapture::default());
        }

        // The first line carrying neither sentinel starts the capture.
        let raw = String::from_utf8_lossy(&output.stdout);
        let mut rest: &str = &raw;
        let mut dims: Option<(u16, u16, u16)> = None;
        let mut zoomed = false;
        let mut cursor_before: Option<PaneCursor> = None;
        while let Some((line, tail)) = rest.split_once('\n') {
            if let Some(fields) = line.strip_prefix(WINDOW_SENTINEL) {
                let mut f = fields.split_whitespace();
                dims = match (f.next(), f.next(), f.next()) {
                    (Some(c), Some(w), Some(h)) => {
                        match (c.parse().ok(), w.parse().ok(), h.parse().ok()) {
                            (Some(c), Some(w), Some(h)) => Some((c, w, h)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                // Absent (older tmux, or a truncated line) reads as not zoomed,
                // which keeps the composite path rather than disabling it.
                zoomed = f.next().is_some_and(|z| z != "0");
            } else if let Some(fields) = line.strip_prefix(CURSOR_SENTINEL) {
                cursor_before = PaneCursor::parse(fields.trim());
            } else {
                break;
            }
            rest = tail;
        }
        // The final sentinel follows the capture bytes. Keep the newline that
        // terminated the pane capture, matching `capture_pane_with_cursor`,
        // while removing only the post-capture probe.
        let trimmed = rest.strip_suffix('\n').unwrap_or(rest);
        let (pane0_content, cursor_after) = match trimmed.rsplit_once('\n') {
            Some((content, line)) => match line.strip_prefix(AFTER_CURSOR_SENTINEL) {
                Some(fields) => (format!("{content}\n"), PaneCursor::parse(fields.trim())),
                None => (rest.to_string(), None),
            },
            None => match trimmed.strip_prefix(AFTER_CURSOR_SENTINEL) {
                Some(fields) => (String::new(), PaneCursor::parse(fields.trim())),
                None => (rest.to_string(), None),
            },
        };
        let cursor = if cursor_after.is_some() {
            merge_cursor_probes(cursor_before, cursor_after)
        } else {
            unreliable_position(cursor_before)
        };
        let (pane0_content, wrapped) = match &joined_mark {
            Some(mark) => {
                match crate::tmux::wraps::split_at_sentinel(pane0_content.as_bytes(), mark) {
                    Some((rows, joined)) => {
                        let wrapped = crate::tmux::wraps::soft_wraps(
                            &String::from_utf8_lossy(rows),
                            &String::from_utf8_lossy(joined),
                        );
                        let mut rows = rows.to_vec();
                        if let Some(cursor) = &cursor {
                            crate::tmux::wraps::relink_continuations(
                                window,
                                &mut rows,
                                &wrapped,
                                cursor.pane_height,
                                deadline,
                            );
                        }
                        (String::from_utf8_lossy(&rows).into_owned(), wrapped)
                    }
                    // The joined half went missing; its bytes must not render.
                    None => return Ok(WindowCapture::default()),
                }
            }
            None => (pane0_content, Vec::new()),
        };
        let single = |content: String, cursor: Option<PaneCursor>| WindowCapture {
            content,
            cursor,
            wrapped,
        };

        let Some((count, window_width, window_height)) = dims else {
            return Ok(single(pane0_content, cursor));
        };
        if count <= 1 || window_width == 0 || window_height == 0 {
            return Ok(single(pane0_content, cursor));
        }
        // Zoom changes geometry, not the agent pane's capture or input identity.
        if zoomed {
            return Ok(single(pane0_content, cursor));
        }

        // Any failure in the split path (fork error, unparseable layout) falls
        // back to the pane-0 bytes already in hand, so a composite that cannot
        // be built is never worse than the old single-pane preview.
        let Some(layout) = self.capture_window_layout_with_deadline(count, deadline) else {
            return Ok(single(pane0_content, cursor));
        };
        if layout.first_pane_id() != Some(pane0.as_str()) {
            if bound.is_some() && !layout.panes.iter().any(|pane| pane.id == pane0) {
                return Ok(single(pane0_content, cursor));
            }
            return Ok(WindowCapture {
                content: layout.composite(),
                ..WindowCapture::default()
            });
        }
        // Reuse the pane-0 bytes bracketed by the cursor probes above. The
        // layout capture happens in a second tmux invocation, so using its
        // pane-0 copy could otherwise pair the cursor with a later screen and
        // paint it one row high or low while the agent scrolls.
        let pane0_rows = layout.first_pane().map(|first| {
            crate::tmux::vt::capture_rows_padded(
                pane0_content.as_bytes(),
                first.width,
                first.height,
            )
        });
        let cursor = cursor.map(|mut c| {
            c.pane_height = layout.window_height;
            c.pane_width = layout.window_width;
            c.history_size = 0;
            // Rebasing the frame onto the window is what the renderer needs, but
            // it also erases where pane 0 sits in it, which cursor painting and
            // mouse forwarding both need. Carry pane 0's rectangle alongside.
            c.composite_pane0 = layout.first_pane();
            c
        });
        let content = pane0_rows.as_deref().map_or_else(
            || layout.composite(),
            |rows| layout.composite_with_first_pane_rows(&pane0, rows),
        );
        Ok(WindowCapture {
            content,
            cursor,
            wrapped: Vec::new(),
        })
    }

    /// Second fork of capture_window_composited_with_cursor: window dimensions
    /// plus geometry and visible capture for each of count panes, chained into
    /// one tmux invocation.
    ///
    /// Panes are addressed by server-unique `#{pane_id}` (resolved first via
    /// `list-panes`), never by index: `.0` resolves only when
    /// `pane-base-index` is 0, which no caller may assume.
    ///
    /// Returned rather than composited on the spot so the live preview can
    /// cache a layout across frames and re-render only pane 0 from its VT grid
    /// (see [`WindowLayout::composite_with_first_pane_rows`]).
    #[cfg(test)]
    pub(crate) fn capture_window_layout(&self, count: u16) -> Option<WindowLayout> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.capture_window_layout_with_deadline(count, &deadline)
    }

    /// Server-unique `#{pane_id}` for the session's first window's panes, in
    /// index order. Index addressing (`.0`) is unusable: it resolves only
    /// when `pane-base-index` is 0, and `list-panes` order follows creation
    /// order, so the lowest pane index is found by explicit sort.
    /// Returns fewer ids when panes vanished.
    fn all_pane_ids(
        &self,
        want: usize,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Vec<String> {
        super::utils::first_window_pane_ids_with_deadline(&self.name, deadline)
            .unwrap_or_default()
            .into_iter()
            .take(want)
            .collect()
    }

    pub(crate) fn capture_window_layout_with_deadline(
        &self,
        count: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<WindowLayout> {
        /// Marks the start of each pane's segment in the chained output. Pane
        /// content could in principle contain this line, which would split one
        /// pane's rows in two; the cost is a single garbled preview frame, and
        /// the string is unusual enough to make that a non-event.
        const SENTINEL: &str = "@@aoe-pane@@";
        /// Leading line carrying the window's own dimensions, so a cached
        /// layout is self-contained and needs no separate probe.
        const WINDOW_SENTINEL: &str = "@@aoe-win@@";

        let ids = self.all_pane_ids(count as usize, deadline);
        let first_id = ids.first()?;
        let mut args: Vec<String> = vec![
            "display-message".to_string(),
            "-p".to_string(),
            "-t".to_string(),
            first_id.clone(),
            "-F".to_string(),
            format!("{WINDOW_SENTINEL} #{{window_width}} #{{window_height}}"),
        ];
        for id in &ids {
            let target = id.clone();
            args.push(";".to_string());
            args.extend([
                "display-message".to_string(),
                "-p".to_string(),
                "-t".to_string(),
                target.clone(),
                "-F".to_string(),
                format!("{SENTINEL} #{{pane_id}} #{{pane_left}} #{{pane_top}} #{{pane_width}} #{{pane_height}}"),
                ";".to_string(),
                "capture-pane".to_string(),
                "-t".to_string(),
                target,
                "-p".to_string(),
                "-e".to_string(),
                // Keep trailing bg fills, matching the VT path.
                "-N".to_string(),
            ]);
        }

        let mut command = crate::tmux::tmux_command();
        command.args(&args);
        let output = deadline.run(&mut command).ok()?;
        if !output.status.success() {
            return None;
        }

        let raw = String::from_utf8_lossy(&output.stdout);

        let (header, rest) = raw.split_once('\n')?;
        let dims = header.strip_prefix(WINDOW_SENTINEL)?;
        let mut fields = dims.split_whitespace();
        let window_width: u16 = fields.next().and_then(|f| f.parse().ok())?;
        let window_height: u16 = fields.next().and_then(|f| f.parse().ok())?;
        if window_width == 0 || window_height == 0 {
            return None;
        }

        let mut panes = parse_pane_segments(rest, SENTINEL);
        if panes.is_empty() {
            return None;
        }
        // Backstop for zoomed layouts: keep the first of each overlapping set.
        let mut kept: Vec<CapturedPane> = Vec::with_capacity(panes.len());
        for pane in panes.drain(..) {
            if !kept.iter().any(|k| k.geom.overlaps(&pane.geom)) {
                kept.push(pane);
            }
        }
        let panes = kept;
        Some(WindowLayout {
            window_width,
            window_height,
            panes,
        })
    }

    /// Test-only convenience wrapper: production callers consume the cursor
    /// from capture_window_composited_with_cursor directly.
    #[cfg(test)]
    fn capture_window_composited(&self, lines: usize) -> Result<String> {
        Ok(self.capture_window_composited_with_cursor(lines)?.0)
    }

    /// Plain capture of the last `lines` rows: wrapped lines joined (`-J`) and no
    /// escapes (unlike `capture_pane`, which passes `-e`), so callers match on the
    /// text rather than on embedded SGR sequences. Used to scrape the pane.
    pub fn capture_plain(&self, lines: usize) -> Result<String> {
        self.capture_plain_for_preview(lines, None)
    }

    pub(crate) fn capture_plain_for_preview(
        &self,
        lines: usize,
        pinned_pane: Option<&AgentPaneIdentity>,
    ) -> Result<String> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let target = match pinned_pane {
            Some(pane) if self.matches_agent_pane(pane, &deadline)? => {
                std::borrow::Cow::Borrowed(pane.pane_id.as_str())
            }
            Some(_) => return Ok(String::new()),
            None if self.exists_with_deadline(&deadline) => {
                std::borrow::Cow::Owned(format!("={}:^", self.name))
            }
            None => return Ok(String::new()),
        };
        let mut command = crate::tmux::tmux_command();
        command.args([
            "capture-pane",
            "-t",
            &target,
            "-p",
            "-J",
            "-S",
            &format!("-{}", lines),
        ]);
        match deadline.run(&mut command) {
            Ok(output) if output.status.success() => {
                Ok(String::from_utf8_lossy(&output.stdout).to_string())
            }
            _ => Ok(String::new()),
        }
    }

    /// Capture the pane's full scrollback (from session start) with wrapped
    /// lines joined (`-J`) and no escape sequences (`-e` omitted), for
    /// summarizing the first turn in smart-rename. Unlike
    /// [`capture_pane`](Self::capture_pane), which caps at the last N lines,
    /// this uses `-S -` so a first prompt that has scrolled up is still
    /// included.
    pub fn capture_pane_full(&self) -> Result<String> {
        if !self.exists() {
            return Ok(String::new());
        }
        let target = format!("={}:^", self.name);
        let mut command = crate::tmux::tmux_command();
        command.args(["capture-pane", "-t", &target, "-p", "-J", "-S", "-"]);
        match crate::tmux::TmuxCommandDeadline::new().run(&mut command) {
            Ok(output) if output.status.success() => {
                Ok(String::from_utf8_lossy(&output.stdout).to_string())
            }
            Ok(_) => Ok(String::new()),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(String::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Capture the pane like [`capture_pane`](Self::capture_pane), but in the
    /// same `tmux` fork also query the cursor position + visibility, so the
    /// live-send preview can paint a real cursor without paying a second fork
    /// per capture cycle. Returns `None` for the cursor if the pane is gone
    /// or the header didn't parse, in which case the caller simply paints no
    /// cursor.
    ///
    /// The chained commands are NOT atomic: tmux processes pane output
    /// between them, so while an agent streams (scrolling the pane), the
    /// cursor/history read before the capture can describe a different
    /// screen than the captured content. A renderer that maps the cursor
    /// onto the content via `history + y` then paints the cursor on the
    /// wrong row, one row per scroll that slipped in (measured at ~100% of
    /// frames against a pane printing 50 lines/s). The probe therefore runs
    /// TWICE, before and after the capture, and the cursor is reported only
    /// when both probes agree; a raced frame paints content with no cursor,
    /// which beats painting it on the wrong row. At rest the first try
    /// agrees and the cursor never blinks.
    pub fn capture_pane_with_cursor(&self, lines: usize) -> Result<(String, Option<PaneCursor>)> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.capture_pane_with_cursor_with_deadline(lines, None, &deadline)
    }

    /// The pane a held VT channel owns, which input and capture must keep targeting.
    pub(crate) fn live_channel_pane(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<String> {
        #[cfg(unix)]
        return crate::tmux::vt::channel_pane_id(&self.name, deadline);
        #[cfg(not(unix))]
        {
            let _ = deadline;
            None
        }
    }

    pub(crate) fn live_pane_target_with_deadline(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<String> {
        if let Some(id) = self.live_channel_pane(deadline) {
            return Ok(id);
        }
        super::utils::first_pane_id_with_deadline(&self.name, deadline)
            .ok_or_else(|| anyhow::anyhow!("No agent pane in session {}", self.name))
    }

    /// Sample the foreground identity of a pane while it belongs to this session.
    pub(crate) fn agent_pane_identity(
        &self,
        pane: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Option<AgentPaneIdentity>> {
        Ok(self
            .observe_agent_pane(pane, deadline)?
            .map(|(identity, _)| identity))
    }

    pub(crate) fn matches_agent_pane(
        &self,
        expected: &AgentPaneIdentity,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<bool> {
        Ok(self
            .agent_pane_identity(&expected.pane_id, deadline)?
            .as_ref()
            == Some(expected))
    }

    fn observe_agent_pane(
        &self,
        pane: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Option<(AgentPaneIdentity, u32)>> {
        if !super::utils::is_pane_id(pane) {
            return Ok(None);
        }
        // Only this pane may contribute command text to the result.
        const FIELDS: &str =
            "#{pane_dead}\t#{pane_pid}\t#{window_id}\t#{pane_current_command}\t#{pane_start_command}";
        let mut command = crate::tmux::tmux_query_command();
        command.args([
            "list-panes",
            "-s",
            "-t",
            &format!("={}:", self.name),
            "-F",
            &format!("#{{?#{{==:#{{pane_id}},{pane}}},{FIELDS},}}"),
        ]);
        let output = deadline.run(&mut command)?;
        if !output.status.success() {
            if super::utils::session_confirmed_absent(&output.stderr, &self.name, deadline) {
                return Ok(None);
            }
            bail!(
                "tmux list-panes failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let fields = std::str::from_utf8(&output.stdout)?.trim_matches('\n');
        if fields.is_empty() {
            return Ok(None);
        }
        let mut fields = fields.splitn(5, '\t');
        let dead = fields.next().unwrap_or_default();
        if dead == "1" {
            return Ok(None);
        }
        let (Some(pane_pid), Some(window), Some(command), Some(start)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            bail!("tmux did not report the state of pane {pane}");
        };
        anyhow::ensure!(
            dead == "0" && !command.is_empty(),
            "tmux did not report a live command for pane {pane}"
        );
        if super::utils::is_pane_running_shell_command(
            command,
            start.contains(PANE_ENV_FILE_PREFIX),
        ) {
            return Ok(None);
        }
        let pane_pid = pane_pid.parse::<u32>()?;
        let foreground_pid = process::foreground_group_leader(pane_pid)?.ok_or_else(|| {
            anyhow::anyhow!("Could not identify the foreground process of pane {pane}")
        })?;
        let foreground_birth =
            process::process_birth_identity(foreground_pid)?.ok_or_else(|| {
                anyhow::anyhow!("The foreground process of pane {pane} changed during inspection")
            })?;
        let foreground_image = process::foreground_image_identity(foreground_pid)?;
        #[cfg(target_os = "linux")]
        anyhow::ensure!(
            foreground_image.is_some(),
            "The foreground executable of pane {pane} is unavailable"
        );
        anyhow::ensure!(
            process::foreground_group_leader(pane_pid)? == Some(foreground_pid),
            "The foreground process of pane {pane} changed during inspection"
        );
        Ok(Some((
            AgentPaneIdentity {
                pane_id: pane.to_owned(),
                pane_pid,
                foreground_pid,
                foreground_birth,
                foreground_image,
                foreground_command: command.to_owned(),
            },
            window
                .strip_prefix('@')
                .ok_or_else(|| anyhow::anyhow!("tmux did not report the window for pane {pane}"))?
                .parse()?,
        )))
    }

    fn confirmed_agent_window(
        &self,
        expected: &AgentPaneIdentity,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<u32> {
        self.observe_agent_pane(&expected.pane_id, deadline)?
            .filter(|(current, _)| current == expected)
            .map(|(_, window)| window)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "The confirmed agent process changed before input could be delivered"
                )
            })
    }

    pub(crate) fn capture_pane_with_cursor_with_deadline(
        &self,
        lines: usize,
        pinned_pane: Option<&AgentPaneIdentity>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<(String, Option<PaneCursor>)> {
        let target = match pinned_pane {
            Some(pane) if self.matches_agent_pane(pane, deadline)? => {
                std::borrow::Cow::Borrowed(pane.pane_id.as_str())
            }
            Some(_) => return Ok((String::new(), None)),
            None => std::borrow::Cow::Owned(self.live_pane_target_with_deadline(deadline)?),
        };
        let start = format!("-{}", lines);
        const HEADER_FMT: &str = CURSOR_FMT;
        let joined_mark = crate::tmux::wraps::sentinel();
        let mut command = crate::tmux::tmux_command();
        command.args([
            "display-message",
            "-p",
            "-t",
            &target,
            "-F",
            HEADER_FMT,
            ";",
            "capture-pane",
            "-t",
            &target,
            "-p",
            "-e",
            // Keep trailing bg fills, matching the VT path.
            "-N",
            "-S",
            &start,
            ";",
            // The same rows joined, for which ones soft-wrap.
            "display-message",
            "-p",
            "-t",
            &target,
            &joined_mark,
            ";",
            "capture-pane",
            "-t",
            &target,
            "-p",
            "-J",
            "-S",
            &start,
            ";",
            "display-message",
            "-p",
            "-t",
            &target,
            "-F",
            HEADER_FMT,
        ]);
        let output = deadline.run(&mut command)?;

        if !output.status.success() {
            if pinned_pane.is_some() {
                bail!(
                    "tmux capture failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return Ok((String::new(), None));
        }

        let raw = String::from_utf8_lossy(&output.stdout);
        // First line: pre-capture cursor header. Last line: post-capture
        // header. Everything between is the verbatim cursor-aware preview
        // capture output.
        let mut parts = raw.splitn(2, '\n');
        let cursor_line = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        let (content, after_line) = match rest.rfind('\n') {
            // `rest` ends with the trailing '\n' of the post-header line, so
            // search for the newline that PRECEDES it to split content from
            // the post-header.
            Some(_) => {
                let trimmed = rest.strip_suffix('\n').unwrap_or(rest);
                match trimmed.rfind('\n') {
                    Some(idx) => (&trimmed[..=idx], &trimmed[idx + 1..]),
                    // Single line: no content, just the post-header.
                    None => ("", trimmed),
                }
            }
            None => ("", rest),
        };
        let before = PaneCursor::parse(cursor_line);
        let after = PaneCursor::parse(after_line);
        // The joined half went missing; its bytes must not render.
        let Some((rows, joined)) =
            crate::tmux::wraps::split_at_sentinel(content.as_bytes(), &joined_mark)
        else {
            return Ok((String::new(), None));
        };
        let mut rows = rows.to_vec();
        if let Some(height) = after.or(before).map(|c| c.pane_height) {
            let wraps = crate::tmux::wraps::soft_wraps(
                &String::from_utf8_lossy(&rows),
                &String::from_utf8_lossy(joined),
            );
            crate::tmux::wraps::relink_continuations(&target, &mut rows, &wraps, height, deadline);
        }
        Ok((
            String::from_utf8_lossy(&rows).into_owned(),
            merge_cursor_probes(before, after),
        ))
    }

    /// Deliver raw bytes to the session's agent pane via `tmux send-keys
    /// -H`, one hex argument per byte, chunked so a large paste cannot
    /// overflow `execve` ARG_MAX (the same bound the TUI's live-send path
    /// uses; macOS caps total argv at 256KB and per-byte hex args burn it
    /// ~13x faster than the payload size). tmux injects the bytes in
    /// order, so a bracketed paste split across forks reassembles
    /// transparently on the agent's PTY. This is the web live view's
    /// input path: raw bytes from the browser (printables, CSI sequences,
    /// control bytes) all ride the same encoding.
    pub fn send_raw_bytes(&self, bytes: &[u8]) -> Result<()> {
        let target =
            self.live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())?;
        InputPane::Resolved(&target).send_raw_bytes(bytes)
    }

    /// Paste `text` into the session's first pane through tmux's own paste
    /// path, so the bracketed-paste markers are emitted only when the
    /// receiving program actually set DECSET 2004. Hand-rolling the markers
    /// instead (as a raw `send-keys -H` payload) delivers them to raw shells
    /// and simple REPLs that never asked for them, which render the leftovers
    /// as literal `00~` / `01~` text on the live-send paste path.
    ///
    /// tmux translates LF to CR by default.
    pub fn paste_text(&self, text: &str) -> Result<()> {
        let target =
            self.live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())?;
        InputPane::Resolved(&target).paste(text)
    }

    pub fn get_pane_pid(&self) -> Option<u32> {
        process::get_pane_pid(&self.name)
    }

    pub fn get_foreground_pid(&self) -> Option<u32> {
        let pane_pid = self.get_pane_pid()?;
        process::get_foreground_pid(pane_pid).or(Some(pane_pid))
    }

    pub fn detect_status(&self, profile: &str, tool: &str) -> Result<Status> {
        let content = self.capture_pane(50)?;
        Ok(super::status_detection::detect_status_from_content_in(
            profile, &content, tool,
        ))
    }

    /// Send literal text to the session's first window pane, followed by Enter.
    /// Short single-line text is delivered via `send-keys -l`; multi-line or
    /// long payloads route through `paste-buffer -p` (bracketed paste) so the
    /// receiving agent ingests the whole block as a paste rather than
    /// submitting per line.
    pub fn send_keys(&self, text: &str) -> Result<()> {
        self.send_keys_with_delay(text, 0)
    }

    /// Like [`send_keys`](Self::send_keys), but waits `enter_delay_ms` between
    /// the literal text and the final Enter. Agents with paste-burst detection
    /// (e.g. Codex) swallow Enter keys that arrive within their burst window,
    /// treating them as newlines instead of submit. The delay lets the
    /// suppression window expire before Enter is sent.
    pub fn send_keys_with_delay(&self, text: &str, enter_delay_ms: u64) -> Result<()> {
        if !self.exists() {
            bail!("Session does not exist: {}", self.name);
        }

        let target =
            self.live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())?;
        Self::send_keys_to(InputPane::Resolved(&target), text, enter_delay_ms, || {})
    }

    /// Send text and Enter to the selected physical pane, not a later replacement.
    pub fn send_keys_to_pane(&self, pane: &str, text: &str, enter_delay_ms: u64) -> Result<()> {
        let receipt = self.observe_input_pane(pane)?;
        Self::send_keys_to_observed_pane(&receipt, text, enter_delay_ms, || {})
    }

    /// Submit only while the receipt's pane still holds a live agent, including after the delay.
    pub(crate) fn send_keys_to_agent_pane(
        &self,
        pane: &AgentPaneIdentity,
        receipt: &crate::session::LegacyToolObservation,
        text: &str,
        enter_delay_ms: u64,
    ) -> Result<()> {
        Self::send_keys_to(
            InputPane::Agent(self, pane, receipt),
            text,
            enter_delay_ms,
            || {},
        )
    }

    pub(crate) fn observe_input_pane(
        &self,
        pane: &str,
    ) -> Result<crate::session::LegacyToolObservation> {
        super::utils::observe_input_pane(&self.name, pane, &crate::tmux::TmuxCommandDeadline::new())
    }

    pub(crate) fn send_keys_to_observed_pane(
        receipt: &crate::session::LegacyToolObservation,
        text: &str,
        enter_delay_ms: u64,
        on_text: impl FnMut(),
    ) -> Result<()> {
        Self::send_keys_to(InputPane::Observed(receipt), text, enter_delay_ms, on_text)
    }

    fn send_keys_to(
        input: InputPane<'_>,
        text: &str,
        enter_delay_ms: u64,
        mut on_text: impl FnMut(),
    ) -> Result<()> {
        let target = input.id();
        Self::send_input_body(input, text, &mut on_text)?;
        if enter_delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(enter_delay_ms));
        }
        #[cfg(test)]
        crate::tmux::test_helpers::after_text_typed(target);
        let result = input.send_keys(&["Enter"]);
        if matches!(input, InputPane::Agent(..)) {
            result
        } else {
            result.with_context(|| format!("did not submit text in tmux pane '{target}'"))
        }
    }

    pub(crate) fn send_observed_input_body(
        receipt: &crate::session::LegacyToolObservation,
        text: &str,
        submit: bool,
    ) -> Result<()> {
        let input = InputPane::Observed(receipt);
        if submit {
            Self::send_input_body(input, text, || {})
        } else {
            input.paste(text)
        }
    }

    pub(crate) fn submit_observed_input(
        receipt: &crate::session::LegacyToolObservation,
    ) -> Result<()> {
        Self::guarded_input(receipt, "send-keys", &["Enter"])
    }

    pub(crate) fn send_observed_input_bytes(
        receipt: &crate::session::LegacyToolObservation,
        bytes: &[u8],
        accepted: impl FnOnce(),
    ) -> Result<()> {
        let mut accepted = Some(accepted);
        Self::send_guarded_raw_bytes(
            receipt,
            bytes,
            || Ok(()),
            || {
                if let Some(accepted) = accepted.take() {
                    accepted();
                }
            },
        )
    }

    pub(crate) fn send_observed_input_bytes_while(
        receipt: &crate::session::LegacyToolObservation,
        bytes: &[u8],
        before_chunk: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        Self::send_guarded_raw_bytes(receipt, bytes, before_chunk, || {})
    }

    fn send_guarded_raw_bytes(
        receipt: &crate::session::LegacyToolObservation,
        bytes: &[u8],
        mut before_chunk: impl FnMut() -> Result<()>,
        mut on_chunk: impl FnMut(),
    ) -> Result<()> {
        for chunk in bytes.chunks(MAX_RAW_BYTES_PER_SEND) {
            let hex: Vec<_> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let mut args = Vec::with_capacity(hex.len() + 1);
            args.push("-H");
            args.extend(hex.iter().map(String::as_str));
            before_chunk()?;
            Self::guarded_input(receipt, "send-keys", &args)?;
            on_chunk();
        }
        Ok(())
    }

    fn send_input_body(input: InputPane<'_>, text: &str, mut on_text: impl FnMut()) -> Result<()> {
        let target = input.id();
        let delivery = submit_text(text);
        tracing::debug!(target: "tmux.command",
            "send_keys_with_delay: bytes={} lines={} paste={} target={}",
            text.len(),
            text.lines().count(),
            matches!(delivery, SubmitText::Paste(_)),
            target
        );

        match delivery {
            SubmitText::Paste(text) => input.paste(text)?,
            SubmitText::Literal(payload) => {
                if let InputPane::Observed(receipt) = input {
                    return Self::send_guarded_raw_bytes(
                        receipt,
                        payload.as_bytes(),
                        || Ok(()),
                        on_text,
                    );
                }
                input.send_literal(&payload)?;
            }
        }
        on_text();

        Ok(())
    }

    fn guarded_input(
        receipt: &crate::session::LegacyToolObservation,
        verb: &str,
        args: &[&str],
    ) -> Result<()> {
        Self::guarded_input_with_deadline(
            receipt,
            verb,
            args,
            &crate::tmux::TmuxCommandDeadline::new(),
        )
    }

    fn input_scope(receipt: &crate::session::LegacyToolObservation) -> Result<(String, String)> {
        let identity = &receipt.identity;
        let server = &receipt.server;
        anyhow::ensure!(
            crate::process::process_birth_identity(server.pid)?.as_ref() == Some(&server.birth),
            InputTargetChanged
        );
        let pane_pid = identity
            .pane_pid
            .context("terminal pane process is unknown")?;
        let session = Self::tmux_format_literal(&identity.session_id);
        let pane = Self::tmux_format_literal(&identity.pane_id);
        let socket = Self::tmux_format_literal(&server.socket);
        let ownership =
            format!("#{{&&:#{{==:#{{session_id}},{session}}},#{{==:#{{pane_id}},{pane}}}}}");
        let process = format!("#{{&&:#{{==:#{{pane_dead}},0}},#{{==:#{{pane_pid}},{pane_pid}}}}}");
        let server_guard = format!(
            "#{{&&:#{{==:#{{pid}},{}}},#{{==:#{{socket_path}},{socket}}}}}",
            server.pid
        );
        let condition = format!("#{{&&:{ownership},#{{&&:{process},{server_guard}}}}}");
        let target = format!("{}:.{}", identity.session_id, identity.pane_id);
        Ok((target, condition))
    }

    fn guarded_input_with_deadline(
        receipt: &crate::session::LegacyToolObservation,
        verb: &str,
        args: &[&str],
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<()> {
        Self::write_to_receipt(receipt, None, verb, args.iter().copied(), deadline)
    }

    fn write_to_receipt<'a>(
        receipt: &crate::session::LegacyToolObservation,
        foreground: Option<&AgentPaneIdentity>,
        verb: &str,
        args: impl Iterator<Item = &'a str>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<()> {
        let (target, mut condition) = Self::input_scope(receipt)?;
        let target_word = InputPane::word(&target);
        let refused = "display-message -p aoe-input-refused";
        let mut effect = format!("{verb} -t {target_word}");
        for arg in args {
            effect.push(' ');
            effect.push_str(&InputPane::word(arg));
        }
        effect.push_str(" ; display-message -p aoe-input-accepted");
        if let Some(pane) = foreground {
            anyhow::ensure!(
                receipt.identity.pane_id == pane.pane_id
                    && receipt.identity.pane_pid == Some(pane.pane_pid),
                InputTargetChanged
            );
            condition = format!(
                "#{{&&:{condition},#{{==:#{{pane_current_command}},{}}}}}",
                Self::tmux_format_literal(&pane.foreground_command)
            );
        }
        condition = format!("#{{&&:{condition},#{{==:#{{pane_input_off}},0}}}}");
        if verb == "send-keys" {
            let exclusive = format!("#{{&&:{condition},#{{==:#{{synchronize-panes}},0}}}}");
            let mode = "#{||:#{==:#{pane_in_mode},0},#{==:#{pane_mode},copy-mode}}";
            condition = format!("#{{&&:{exclusive},{mode}}}");
            let post_mode = format!("#{{&&:{exclusive},#{{==:#{{pane_in_mode}},0}}}}");
            let quit = InputPane::quoted(&format!("copy-mode -q -t {target_word}"));
            // `after-copy-mode` hooks can change the target or synchronization.
            effect = format!(
                "if-shell -t {target_word} -F '#{{==:#{{pane_mode}},copy-mode}}' {quit} ; if-shell -t {target_word} -F {} {} {}",
                InputPane::quoted(&post_mode),
                InputPane::quoted(&effect),
                InputPane::quoted(refused)
            );
        }
        if let Some(pane) = foreground {
            // Recheck the receipt in tmux's command queue after the foreground shell probe.
            let guarded_effect = format!(
                "if-shell -t {} -F {} {}",
                InputPane::word(&target),
                InputPane::quoted(&condition),
                InputPane::quoted(&effect)
            );
            effect = format!(
                "if-shell {} {}",
                Self::tmux_command_string_literal(&InputPane::foreground_check(pane)),
                InputPane::quoted(&guarded_effect)
            );
        }
        let mut command = crate::tmux::tmux_query_command_for_socket(&receipt.server.socket);
        command.args([
            "if-shell", "-t", &target, "-F", &condition, &effect, refused,
        ]);
        let output = deadline.run(&mut command)?;
        if foreground.is_some() {
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|line| line.trim() == "aoe-input-accepted"),
                "The confirmed agent process changed before input could be delivered"
            );
            return Ok(());
        }
        if output.status.success() && output.stdout == b"aoe-input-refused\n" {
            return Err(InputTargetChanged.into());
        }
        anyhow::ensure!(
            output.status.success() && output.stdout == b"aoe-input-accepted\n",
            "terminal input was not acknowledged: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// Send exactly these tokens, with no implicit Enter, to answer an agent's own
    /// permission prompt.
    pub fn send_key_tokens(&self, tokens: &[crate::agents::KeyToken<'_>]) -> Result<()> {
        if !self.exists() {
            bail!("Session does not exist: {}", self.name);
        }

        let target =
            self.live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())?;
        for token in tokens {
            match token {
                crate::agents::KeyToken::Literal(text) => {
                    InputPane::Resolved(&target).send_keys(&["-l", "--", text])?;
                }
                crate::agents::KeyToken::Named(name) => {
                    InputPane::Resolved(&target).send_keys(&[name])?;
                }
            }
        }

        Ok(())
    }

    /// Restore automatic window sizing after live-send forced a manual
    /// size. tmux's `resize-window -x -y` silently switches the window-
    /// size option to `manual`, so without this call a later
    /// `attach-session` from a full-size terminal would keep the window
    /// at the small preview dimensions live-send left behind. Re-setting
    /// the option to `latest` is the documented escape hatch and matches
    /// the policy `append_window_size_args` installs at session create.
    /// Best-effort: failures (session gone, tmux ENOENT) are swallowed
    /// so a stuck pane never blocks the user's exit from live mode.
    pub fn reset_size_to_latest_client(&self) {
        if !self.exists() {
            return;
        }
        Self::reset_window_size(
            &format!("={}:", self.name),
            &crate::tmux::TmuxCommandDeadline::new(),
        );
    }

    /// Restore automatic sizing for `windows`, except the session's current
    /// window: a surface that took over sizes that one and must keep it.
    pub(crate) fn restore_automatic_size_except(&self, windows: &[u32]) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let mut probe = crate::tmux::tmux_command();
        probe.args([
            "display-message",
            "-p",
            "-t",
            &format!("={}:", self.name),
            "-F",
            "#{window_id}",
        ]);
        let Some(current) = deadline
            .run(&mut probe)
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        else {
            // The successor's window is unknown, so leaving the moved window
            // manual beats stomping a live owner's geometry.
            return;
        };
        for window in windows {
            if current != format!("@{window}") {
                Self::reset_window_size(&format!("={}:@{window}", self.name), &deadline);
            }
        }
    }

    fn reset_window_size(target: &str, deadline: &crate::tmux::TmuxCommandDeadline) {
        let _ = deadline.run(crate::tmux::tmux_command().args([
            "set-option",
            "-w",
            "-t",
            target,
            "window-size",
            "latest",
        ]));
    }

    /// Read the live vertical chrome (status-bar rows) for pane_target from
    /// tmux. None when the geometry cannot be read; callers then size the
    /// window with no chrome adjustment (the pre-#2766 behavior).
    fn pane_chrome_rows_with_deadline(
        &self,
        pane_target: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<u16> {
        let mut command = crate::tmux::tmux_command();
        command.args([
            "display-message",
            "-p",
            "-t",
            pane_target,
            "-F",
            "#{window_height} #{pane_height}",
        ]);
        let output = deadline.run(&mut command).ok()?;
        if !output.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&output.stdout);
        let mut fields = line.split_whitespace();
        let window_height: u16 = fields.next()?.parse().ok()?;
        let pane_height: u16 = fields.next()?.parse().ok()?;
        Some(chrome_rows(window_height, pane_height))
    }
    /// Try to become the sole size owner of this session. Returns true if we
    /// hold the lock afterward.
    ///
    /// One tmux window has one size, but three writers resize it (the web PTY
    /// attach, the mobile capture viewer, and the TUI's preview sync), each
    /// living in a different process. The lock lives in tmux user options so
    /// every process sees the same owner and only the owner calls
    /// [`resize_window_if_owner`](Self::resize_window_if_owner); non-owners
    /// render best-effort.
    ///
    /// Steals the lock when the current holder's heartbeat is older than
    /// `ttl`, so a crashed or disconnected owner self-heals. A queue-local
    /// compare-and-set against the observed owner pair resolves concurrent
    /// vacant claims and refuses to overwrite a heartbeat refreshed later.
    pub fn claim_size_owner(&self, owner_id: &str, ttl: Duration) -> bool {
        self.claim_owner_at(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, owner_id, ttl)
    }

    /// Bump the heartbeat iff we still own the lock. Returns false when
    /// ownership was lost (another client took over), so the caller can demote
    /// itself. Cheap enough to call on each capture/render tick.
    pub fn refresh_size_owner(&self, owner_id: &str) -> bool {
        self.refresh_owner_at(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, owner_id)
    }

    /// The shared claim protocol behind the size- and VT-owner locks. A claim
    /// compares the exact owner pair it observed and publishes its replacement
    /// in one tmux queue, so a stale claimant cannot overwrite a renewal or a
    /// winner that already claimed a vacant lock.
    fn claim_owner_at(&self, opt: &str, hb_opt: &str, owner_id: &str, ttl: Duration) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.claim_owner_at_with_deadline(opt, hb_opt, owner_id, ttl, &deadline)
    }

    fn set_owner_pair_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        heartbeat: u64,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        let heartbeat = heartbeat.to_string();
        let target = format!("={}:", self.name);
        let mut command = crate::tmux::tmux_command();
        command.args([
            "set-option",
            "-t",
            &target,
            opt,
            owner_id,
            ";",
            "set-option",
            "-t",
            &target,
            hb_opt,
            &heartbeat,
        ]);
        deadline
            .run(&mut command)
            .is_ok_and(|output| output.status.success())
    }

    fn owner_pair_condition(opt: &str, hb_opt: &str, owner: &str, heartbeat: &str) -> String {
        let owner = Self::tmux_format_literal(owner);
        let heartbeat = Self::tmux_format_literal(heartbeat);
        format!("#{{&&:#{{==:#{{{opt}}},{owner}}},#{{==:#{{{hb_opt}}},{heartbeat}}}}}")
    }

    fn replace_owner_pair_if_observed_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        observed: (&str, &str),
        owner_id: &str,
        heartbeat: u64,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> std::io::Result<bool> {
        let condition = Self::owner_pair_condition(opt, hb_opt, observed.0, observed.1);
        let owner_id = Self::tmux_command_string_literal(owner_id);
        let target = Self::tmux_command_string_literal(&format!("={}:", self.name));
        let replace = format!(
            "set-option -t {target} {opt} {owner_id} ; set-option -t {target} {hb_opt} {heartbeat} ; display-message -p aoe-owner-replaced"
        );
        let mut command = crate::tmux::tmux_command();
        command.args([
            "if-shell",
            "-t",
            &format!("={}:", self.name),
            "-F",
            &condition,
            &replace,
        ]);
        let output = deadline.run(&mut command)?;
        if !output.status.success() {
            return Err(std::io::Error::other("tmux owner replacement failed"));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.trim() == "aoe-owner-replaced"))
    }

    fn release_owner_pair_at_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        heartbeat: u64,
        restore: SizeRestore<'_>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        let condition = Self::owner_pair_condition(opt, hb_opt, owner_id, &heartbeat.to_string());
        self.release_owner_matching_with_deadline(opt, hb_opt, &condition, restore, deadline);
    }

    fn release_owner_matching_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        condition: &str,
        restore: SizeRestore<'_>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        use std::fmt::Write as _;

        let session = format!("={}:", self.name);
        let target = Self::tmux_command_string_literal(&session);
        let mut release =
            format!("set-option -u -t {target} {opt} ; set-option -u -t {target} {hb_opt}");
        match restore {
            SizeRestore::None => {}
            SizeRestore::Current => {
                let _ = write!(release, " ; set-option -w -t {target} window-size latest");
            }
            SizeRestore::Windows(windows) => {
                for window in windows {
                    let target = Self::tmux_command_string_literal(&format!("{session}@{window}"));
                    let _ = write!(release, " ; set-option -qw -t {target} window-size latest");
                }
            }
        }
        let mut command = crate::tmux::tmux_command();
        command.args(["if-shell", "-t", &session, "-F", condition, &release]);
        if let Err(error) = deadline.run(&mut command) {
            tracing::debug!(target: "tmux.command", %error, "owner release failed");
        }
    }

    fn owner_snapshot_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> std::io::Result<(String, String)> {
        let format = format!("#{{{opt}}}|#{{{hb_opt}}}");
        let mut command = crate::tmux::tmux_command();
        command.args([
            "display-message",
            "-p",
            "-t",
            &format!("={}:", self.name),
            "-F",
            &format,
        ]);
        let output = deadline.run(&mut command)?;
        if !output.status.success() {
            return Err(std::io::Error::other("tmux owner snapshot failed"));
        }
        let line = String::from_utf8_lossy(&output.stdout);
        let Some((owner, heartbeat)) = line.trim().split_once('|') else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "tmux owner snapshot is malformed",
            ));
        };
        Ok((owner.to_string(), heartbeat.to_string()))
    }

    fn parse_owner_snapshot(
        owner: &str,
        heartbeat: &str,
    ) -> std::io::Result<Option<(String, u64)>> {
        if owner.is_empty() && heartbeat.is_empty() {
            return Ok(None);
        }
        if owner.is_empty() || heartbeat.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "owner pair is incomplete",
            ));
        }
        let heartbeat = heartbeat.parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "owner heartbeat is not an integer",
            )
        })?;
        Ok(Some((owner.to_string(), heartbeat)))
    }

    fn claim_owner_at_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        ttl: Duration,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        self.claim_owner_outcome_with_deadline(opt, hb_opt, owner_id, ttl, deadline)
            == OwnerClaim::Claimed
    }

    fn claim_owner_outcome_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        ttl: Duration,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> OwnerClaim {
        let (observed_owner, observed_heartbeat) =
            match self.owner_snapshot_with_deadline(opt, hb_opt, deadline) {
                Ok(snapshot) => snapshot,
                Err(_) => return OwnerClaim::Error,
            };
        let current = Self::parse_owner_snapshot(&observed_owner, &observed_heartbeat)
            .ok()
            .flatten();
        let now = now_ms();
        let claimable = match current.as_ref() {
            None => true,
            Some((id, _)) if id == owner_id => true,
            Some((_, hb)) => now.saturating_sub(*hb) > ttl.as_millis() as u64,
        };
        if !claimable {
            return OwnerClaim::Held;
        }
        let heartbeat = next_owner_heartbeat(current.as_ref().map_or(0, |(_, hb)| *hb));
        let replaced = self.replace_owner_pair_if_observed_with_deadline(
            opt,
            hb_opt,
            (&observed_owner, &observed_heartbeat),
            owner_id,
            heartbeat,
            deadline,
        );
        if matches!(replaced, Ok(true)) {
            return OwnerClaim::Claimed;
        }

        let after = self.owner_at_result_with_deadline(opt, hb_opt, deadline);
        if matches!(&after, Ok(Some((id, _))) if id == owner_id) {
            return OwnerClaim::Claimed;
        }
        if replaced.is_err() {
            self.release_owner_pair_at_with_deadline(
                opt,
                hb_opt,
                owner_id,
                heartbeat,
                SizeRestore::None,
                deadline,
            );
            return OwnerClaim::Error;
        }
        match after {
            Ok(Some((_, hb))) if now_ms().saturating_sub(hb) <= ttl.as_millis() as u64 => {
                OwnerClaim::Held
            }
            _ => OwnerClaim::Error,
        }
    }

    fn refresh_owner_at(&self, opt: &str, hb_opt: &str, owner_id: &str) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.refresh_owner_at_with_deadline(opt, hb_opt, owner_id, &deadline)
    }

    fn refresh_owner_at_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        let owner_id = Self::tmux_format_literal(owner_id);
        let condition = format!("#{{==:#{{{opt}}},{owner_id}}}");
        let target = Self::tmux_command_string_literal(&format!("={}:", self.name));
        let refresh = format!(
            "set-option -t {target} {hb_opt} {} ; display-message -p aoe-owner-refreshed",
            next_owner_heartbeat(0)
        );
        let mut command = crate::tmux::tmux_command();
        command.args([
            "if-shell",
            "-t",
            &format!("={}:", self.name),
            "-F",
            &condition,
            &refresh,
        ]);
        deadline.run(&mut command).is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.trim() == "aoe-owner-refreshed")
        })
    }

    fn owner_at(&self, opt: &str, hb_opt: &str) -> Option<(String, u64)> {
        self.owner_at_result(opt, hb_opt).ok().flatten()
    }

    fn owner_at_result(&self, opt: &str, hb_opt: &str) -> std::io::Result<Option<(String, u64)>> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.owner_at_result_with_deadline(opt, hb_opt, &deadline)
    }

    fn owner_at_result_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> std::io::Result<Option<(String, u64)>> {
        let (owner, heartbeat) = self.owner_snapshot_with_deadline(opt, hb_opt, deadline)?;
        Self::parse_owner_snapshot(&owner, &heartbeat)
    }

    pub fn claim_vt_owner(&self, owner_id: &str, ttl: Duration) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.claim_vt_owner_with_deadline(owner_id, ttl, &deadline) == OwnerClaim::Claimed
    }

    pub(crate) fn claim_vt_owner_with_deadline(
        &self,
        owner_id: &str,
        ttl: Duration,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> OwnerClaim {
        self.claim_owner_outcome_with_deadline(
            VT_OWNER_OPT,
            VT_OWNER_HB_OPT,
            owner_id,
            ttl,
            deadline,
        )
    }

    pub fn refresh_vt_owner(&self, owner_id: &str) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.refresh_vt_owner_with_deadline(owner_id, &deadline)
    }

    pub(crate) fn refresh_vt_owner_with_deadline(
        &self,
        owner_id: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        self.refresh_owner_at_with_deadline(VT_OWNER_OPT, VT_OWNER_HB_OPT, owner_id, deadline)
    }

    pub(super) fn tmux_format_literal(value: &str) -> String {
        let mut escaped = String::with_capacity(value.len());
        for ch in value.chars() {
            if matches!(ch, ',' | '#' | '}') {
                escaped.push('#');
            }
            escaped.push(ch);
        }
        escaped
    }

    pub(super) fn tmux_command_string_literal(value: &str) -> String {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for ch in value.chars() {
            if matches!(ch, '\\' | '"' | '$') {
                quoted.push('\\');
            }
            if ch == '#' {
                quoted.push('#');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        quoted
    }

    pub(super) fn tmux_command_format_string(value: &str) -> String {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for ch in value.chars() {
            if matches!(ch, '\\' | '"' | '$') {
                quoted.push('\\');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        quoted
    }

    /// Returns the applied window row count (`rows` plus status-bar chrome)
    /// on success, so callers can later compare the observed window size
    /// against what was actually set; `None` when the guard declined or tmux
    /// errored.
    fn resize_window_if_format_with_deadline(
        &self,
        condition: &str,
        pinned: Option<(u32, &AgentPaneIdentity)>,
        cols: u16,
        rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<u16> {
        if cols == 0 || rows == 0 {
            return None;
        }
        let (pane_target, window_target, guard_target, condition) = match pinned {
            Some((window, pane)) => {
                let window = format!("={}:@{window}", self.name);
                let target = format!("{window}.{}", pane.pane_id);
                let pane_matches = format!(
                    "#{{&&:#{{==:#{{pane_id}},{}}},#{{==:#{{pane_pid}},{}}}}}",
                    pane.pane_id, pane.pane_pid,
                );
                let guard = format!("#{{&&:{condition},{pane_matches}}}");
                (
                    target.clone(),
                    window,
                    target,
                    std::borrow::Cow::Owned(guard),
                )
            }
            None => {
                let first = format!("={}:^", self.name);
                (
                    first.clone(),
                    first,
                    format!("={}:", self.name),
                    std::borrow::Cow::Borrowed(condition),
                )
            }
        };
        let window_rows = self
            .pane_chrome_rows_with_deadline(&pane_target, deadline)
            .map(|chrome| rows.saturating_add(chrome))
            .unwrap_or(rows);
        // if-shell -F evaluates the owner/attachment guard and inserts this
        // branch in the same tmux command queue. No other client can replace
        // the guarded state between the check and resize-window.
        let target = Self::tmux_command_string_literal(&window_target);
        let resize = format!(
            "resize-window -t {target} -x {cols} -y {window_rows} ; display-message -p aoe-resize-applied"
        );
        let mut command = crate::tmux::tmux_command();
        command.args(["if-shell", "-t", &guard_target, "-F", &condition, &resize]);
        deadline
            .run(&mut command)
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|line| line.trim() == "aoe-resize-applied")
            })
            .then_some(window_rows)
    }

    fn release_owner_at_with_deadline(
        &self,
        opt: &str,
        hb_opt: &str,
        owner_id: &str,
        restore: SizeRestore<'_>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        let owner_id = Self::tmux_format_literal(owner_id);
        let condition = format!("#{{==:#{{{opt}}},{owner_id}}}");
        self.release_owner_matching_with_deadline(opt, hb_opt, &condition, restore, deadline);
    }

    pub fn release_vt_owner(&self, owner_id: &str) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.release_vt_owner_with_deadline(owner_id, &deadline);
    }

    pub(crate) fn release_vt_owner_with_deadline(
        &self,
        owner_id: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        self.release_owner_at_with_deadline(
            VT_OWNER_OPT,
            VT_OWNER_HB_OPT,
            owner_id,
            SizeRestore::None,
            deadline,
        );
    }
    /// Arm a pane pipe only if this exact channel generation still owns the
    /// lease when tmux executes pipe-pane, and, with `require_unpiped`, the
    /// pane has no pipe yet. Competing vacant-lock claimants can
    /// both pass their confirm read; this final queue-local guard fences the
    /// claimant that lost afterward.
    pub(crate) fn arm_vt_pipe_if_owner_with_deadline(
        &self,
        owner_id: &str,
        pane_id: &str,
        flags: &str,
        pipe_command: &str,
        require_unpiped: bool,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        let owner_format = Self::tmux_format_literal(owner_id);
        let owner_condition = format!("#{{==:#{{{VT_OWNER_OPT}}},{owner_format}}}");
        // `pane_pipe` resolves against the target, so the guard targets the
        // pane. A user's own pipe-pane must not be replaced.
        let (condition, if_target) = if require_unpiped {
            (
                format!("#{{&&:{owner_condition},#{{==:#{{pane_pipe}},0}}}}"),
                pane_id.to_string(),
            )
        } else {
            (owner_condition, format!("={}:", self.name))
        };
        let target = Self::tmux_command_string_literal(pane_id);
        let session_target = Self::tmux_command_string_literal(&format!("={}:", self.name));
        let pipe_command = Self::tmux_command_string_literal(pipe_command);
        let owner_command = Self::tmux_command_string_literal(owner_id);
        let arm = format!(
            "pipe-pane {flags} -t {target} {pipe_command} ; set-option -t {session_target} {VT_PIPE_OWNER_OPT} {owner_command} ; set-option -F -t {target} {VT_PIPE_PID_OPT} '#{{pane_pipe_pid}}' ; display-message -p aoe-pipe-armed"
        );
        let mut command = crate::tmux::tmux_command();
        command.args(["if-shell", "-t", &if_target, "-F", &condition, &arm]);
        let Ok(output) = deadline.run(&mut command) else {
            return false;
        };
        let armed = output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.trim() == "aoe-pipe-armed");
        if !armed {
            tracing::debug!(
                session = %self.name,
                expected_owner = owner_id,
                status = ?output.status.code(),
                stdout = %String::from_utf8_lossy(&output.stdout),
                stderr = %String::from_utf8_lossy(&output.stderr),
                "tmux pipe arm guard failed"
            );
        }
        armed
    }

    /// Release the lease and close the pane pipe iff this exact channel
    /// generation still owns them. The pipe closes only when the pipe-owner
    /// option matches and the pane's current pipe pid is non-empty and equals
    /// the pid recorded at arm time, so a user's replacement pipe-pane, a
    /// rejected arm, or a stale channel never loses its pipe. Without
    /// `pane_pipe_pid` the pipe is never closed here: the forwarder exits on
    /// EOF when the reader closes its socket and tmux clears the pipe itself,
    /// which older tmux does only at the pane's next output.
    /// Markers are always cleared.
    pub(crate) fn release_vt_pipe_owner_with_deadline(
        &self,
        owner_id: &str,
        pane_id: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) {
        let owner_format = Self::tmux_format_literal(owner_id);
        let condition = format!(
            "#{{||:#{{==:#{{{VT_PIPE_OWNER_OPT}}},{owner_format}}},#{{==:#{{{VT_OWNER_OPT}}},{owner_format}}}}}"
        );
        let clear_lease_condition = format!("#{{==:#{{{VT_OWNER_OPT}}},{owner_format}}}");
        let target = Self::tmux_command_string_literal(pane_id);
        let session_target = Self::tmux_command_string_literal(&format!("={}:", self.name));
        let clear_lease = format!(
            "set-option -u -t {session_target} {VT_OWNER_OPT} ; set-option -u -t {session_target} {VT_OWNER_HB_OPT}"
        );
        let pipe_owned_condition = format!(
            "#{{&&:#{{&&:#{{==:#{{{VT_PIPE_OWNER_OPT}}},{owner_format}}},#{{!=:#{{pane_pipe_pid}},}}}},#{{==:#{{pane_pipe_pid}},#{{{VT_PIPE_PID_OPT}}}}}}}"
        );
        let marker_owned_condition = format!("#{{==:#{{{VT_PIPE_OWNER_OPT}}},{owner_format}}}");
        let clear_markers = format!(
            "set-option -u -t {session_target} {VT_PIPE_OWNER_OPT} ; set-option -u -t {session_target} {VT_PIPE_PID_OPT}"
        );
        let release = format!(
            "if-shell -t {target} -F '{pipe_owned_condition}' 'pipe-pane -t {target}' ; if-shell -t {session_target} -F '{marker_owned_condition}' '{clear_markers}' ; if-shell -t {session_target} -F '{clear_lease_condition}' '{clear_lease}'"
        );
        let mut command = crate::tmux::tmux_command();
        command.args([
            "if-shell",
            "-t",
            &format!("={}:", self.name),
            "-F",
            &condition,
            &release,
        ]);
        if let Err(error) = deadline.run(&mut command) {
            tracing::debug!(target: "tmux.command", %error, "owner release failed");
        }
    }

    /// Force ownership to owner_id, even over a live holder. Used by the
    /// explicit "take over" action: a user tap is an intentional steal, not
    /// the passive flap the heartbeat guards against.
    pub fn steal_size_owner(&self, owner_id: &str) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.set_owner_pair_with_deadline(
            SIZE_OWNER_OPT,
            SIZE_OWNER_HB_OPT,
            owner_id,
            next_owner_heartbeat(0),
            &deadline,
        )
    }

    /// Resize the window iff owner_id still holds the size-owner lock at the
    /// instant tmux executes resize-window. Returns whether the resize landed.
    ///
    /// The format guard and resize run in one tmux command queue. A local
    /// owner flag or a separate show-options result can become stale between
    /// subprocesses when another surface takes over.
    pub fn resize_window_if_owner(&self, owner_id: &str, cols: u16, rows: u16) -> bool {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.resize_window_if_owner_with_deadline(owner_id, cols, rows, &deadline)
    }

    fn resize_window_if_owner_with_deadline(
        &self,
        owner_id: &str,
        cols: u16,
        rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        self.resize_at_if_owner_with_deadline(owner_id, cols, rows, None, deadline)
    }

    pub(crate) fn resize_agent_window_if_owner(
        &self,
        pane: &AgentPaneIdentity,
        owner_id: &str,
        cols: u16,
        rows: u16,
        resized_windows: &mut Vec<u32>,
    ) -> Result<bool> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let window = self.confirmed_agent_window(pane, &deadline)?;
        Ok(self.resize_at_if_owner_with_deadline(
            owner_id,
            cols,
            rows,
            Some(AgentResize {
                window,
                pane,
                resized_windows,
            }),
            &deadline,
        ))
    }

    fn resize_at_if_owner_with_deadline(
        &self,
        owner_id: &str,
        cols: u16,
        rows: u16,
        mut pinned: Option<AgentResize<'_>>,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        loop {
            let Ok(Some((observed_owner, heartbeat))) =
                self.owner_at_result_with_deadline(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, deadline)
            else {
                return false;
            };
            if observed_owner != owner_id {
                return false;
            }
            let condition = Self::owner_pair_condition(
                SIZE_OWNER_OPT,
                SIZE_OWNER_HB_OPT,
                owner_id,
                &heartbeat.to_string(),
            );
            let target = pinned.as_mut().map(|resize| {
                // A timed-out tmux client may already have applied the resize.
                if cols != 0 && rows != 0 && !resize.resized_windows.contains(&resize.window) {
                    resize.resized_windows.push(resize.window);
                }
                (resize.window, resize.pane)
            });
            if self
                .resize_window_if_format_with_deadline(&condition, target, cols, rows, deadline)
                .is_some()
            {
                return true;
            }

            let restore = pinned.as_ref().map_or(SizeRestore::Current, |resize| {
                SizeRestore::Windows(resize.resized_windows)
            });
            match self.owner_at_result_with_deadline(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, deadline) {
                Ok(Some((id, refreshed_heartbeat))) if id == owner_id => {
                    if refreshed_heartbeat != heartbeat {
                        continue;
                    }
                    self.release_owner_pair_at_with_deadline(
                        SIZE_OWNER_OPT,
                        SIZE_OWNER_HB_OPT,
                        owner_id,
                        refreshed_heartbeat,
                        restore,
                        deadline,
                    );
                }
                Ok(_) => {}
                Err(_) => {
                    self.release_owner_pair_at_with_deadline(
                        SIZE_OWNER_OPT,
                        SIZE_OWNER_HB_OPT,
                        owner_id,
                        heartbeat,
                        restore,
                        deadline,
                    );
                }
            }
            return false;
        }
    }
    /// Resize a detached pane only if the inactive owner state observed here
    /// is unchanged when tmux executes resize-window. This fences a live owner
    /// or terminal attach that arrives after the preliminary worker checks.
    /// Returns the applied window row count on success, `None` when declined.
    pub(crate) fn resize_window_if_detached_without_active_owner_after_exists_with_deadline(
        &self,
        cols: u16,
        rows: u16,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<u16> {
        let owner_condition = match self.owner_at_result_with_deadline(
            SIZE_OWNER_OPT,
            SIZE_OWNER_HB_OPT,
            deadline,
        ) {
            Ok(None) => {
                format!("#{{&&:#{{==:#{{{SIZE_OWNER_OPT}}},}},#{{==:#{{{SIZE_OWNER_HB_OPT}}},}}}}")
            }
            Ok(Some((_, heartbeat)))
                if now_ms().saturating_sub(heartbeat) <= SIZE_OWNER_TTL.as_millis() as u64 =>
            {
                return None;
            }
            Ok(Some((owner, heartbeat))) => {
                let owner = Self::tmux_format_literal(&owner);
                format!(
                    "#{{&&:#{{==:#{{{SIZE_OWNER_OPT}}},{owner}}},#{{==:#{{{SIZE_OWNER_HB_OPT}}},{heartbeat}}}}}"
                )
            }
            Err(_) => return None,
        };
        let condition = format!("#{{&&:#{{==:#{{session_attached}},0}},{owner_condition}}}");
        self.resize_window_if_format_with_deadline(&condition, None, cols, rows, deadline)
    }

    /// Whether at least one tmux client is attached to this session, from
    /// `#{session_attached}` (the attached client count, per session).
    ///
    /// The TUI's passive preview resize checks this so it stops sizing a
    /// session the user just attached to. `has_active_size_owner` does not
    /// cover that case: it only sees surfaces that claim the size-owner lock
    /// (the web/mobile live views), and a plain `switch-client` attach claims
    /// nothing, so the passive resize shrank the window back to the preview
    /// pane's dimensions right after the attach (#3071).
    ///
    /// Returns None unless tmux authoritatively reports the attached client
    /// count. Passive resize must fail closed on timeout, non-zero exit, or
    /// malformed output instead of treating an unknown state as detached.
    pub fn is_attached(&self) -> Option<bool> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.is_attached_with_deadline(&deadline)
    }

    pub(crate) fn is_attached_with_deadline(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<bool> {
        let mut command = crate::tmux::tmux_command();
        command.args([
            "display-message",
            "-t",
            &format!("={}:", self.name),
            "-p",
            "#{session_attached}",
        ]);
        let out = deadline.run(&mut command).ok()?;
        if !out.status.success() {
            return None;
        }
        let attached = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u32>()
            .ok()?;
        Some(attached > 0)
    }

    /// Whether a non-stale size owner currently holds the lock. A passive
    /// writer (the TUI's detached preview sync) checks this to defer to an
    /// active owner without claiming the lock itself.
    pub fn has_active_size_owner(&self) -> Option<bool> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.has_active_size_owner_with_deadline(&deadline)
    }

    pub(crate) fn has_active_size_owner_with_deadline(
        &self,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<bool> {
        self.owner_at_result_with_deadline(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, deadline)
            .ok()
            .map(|owner| {
                owner.is_some_and(|(_, hb)| {
                    now_ms().saturating_sub(hb) <= SIZE_OWNER_TTL.as_millis() as u64
                })
            })
    }
    /// Read the current size owner and its last heartbeat (unix millis), if a
    /// lock is held.
    pub fn size_owner(&self) -> Option<(String, u64)> {
        self.owner_at(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT)
    }

    /// Release the lock iff we own it. Restores `window-size latest` once the
    /// lock is vacant so a later out-of-band `tmux attach` from a real terminal
    /// sizes the window to itself instead of staying pinned at our grid.
    pub fn release_size_owner(&self, owner_id: &str) {
        self.release_size_owner_and_restore(owner_id, SizeRestore::Current);
    }

    pub(crate) fn release_size_owner_for_windows(&self, owner_id: &str, windows: &[u32]) {
        self.release_size_owner_and_restore(owner_id, SizeRestore::Windows(windows));
    }

    fn release_size_owner_and_restore(&self, owner_id: &str, restore: SizeRestore<'_>) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        self.release_owner_at_with_deadline(
            SIZE_OWNER_OPT,
            SIZE_OWNER_HB_OPT,
            owner_id,
            restore,
            &deadline,
        );
    }

    #[cfg(test)]
    fn set_user_option(&self, opt: &str, value: &str) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let _ = self.set_user_option_with_deadline(opt, value, &deadline);
    }

    #[cfg(test)]
    fn set_user_option_with_deadline(
        &self,
        opt: &str,
        value: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        let mut command = crate::tmux::tmux_command();
        command.args(["set-option", "-t", &format!("={}:", self.name), opt, value]);
        deadline
            .run(&mut command)
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[cfg(test)]
    fn unset_user_option(&self, opt: &str) {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let _ = self.unset_user_option_with_deadline(opt, &deadline);
    }

    #[cfg(test)]
    fn unset_user_option_with_deadline(
        &self,
        opt: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> bool {
        let mut command = crate::tmux::tmux_command();
        command.args(["set-option", "-u", "-t", &format!("={}:", self.name), opt]);
        deadline
            .run(&mut command)
            .map(|output| output.status.success())
            .unwrap_or(false)
    }
}

/// One physical destination for every write, including the parts of a split payload.
#[derive(Clone, Copy)]
pub(crate) enum InputPane<'a> {
    Resolved(&'a str),
    Agent(
        &'a Session,
        &'a AgentPaneIdentity,
        &'a crate::session::LegacyToolObservation,
    ),
    Observed(&'a crate::session::LegacyToolObservation),
}

impl<'a> InputPane<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Resolved(id) => id,
            Self::Agent(_, pane, _) => &pane.pane_id,
            Self::Observed(receipt) => &receipt.identity.pane_id,
        }
    }

    pub(crate) fn checked_id(self) -> Result<&'a str> {
        if let Self::Agent(session, pane, receipt) = self {
            anyhow::ensure!(
                receipt.identity.pane_id == pane.pane_id
                    && receipt.identity.pane_pid == Some(pane.pane_pid),
                InputTargetChanged
            );
            anyhow::ensure!(
                session.matches_agent_pane(pane, &crate::tmux::TmuxCommandDeadline::new())?,
                "The confirmed agent process changed before input could be delivered"
            );
        }
        Ok(self.id())
    }

    pub(crate) fn send_literal(self, text: &str) -> Result<()> {
        if !matches!(self, Self::Resolved(_)) {
            // Hex bytes keep the payload out of tmux command parsing and carry
            // any `;` or newline verbatim through the guarded write.
            return self.send_raw_bytes(text.as_bytes());
        }
        let (head, semis) = peel_trailing_semicolons(text);
        if !head.is_empty() {
            self.send_keys(&["-l", "--", head])?;
        }
        if semis != 0 {
            self.send_raw_bytes(&text.as_bytes()[head.len()..])?;
        }
        Ok(())
    }

    pub(crate) fn send_raw_bytes(self, bytes: &[u8]) -> Result<()> {
        self.send_raw_bytes_while(bytes, || Ok(()))
    }

    pub(crate) fn send_raw_bytes_while(
        self,
        bytes: &[u8],
        mut before_chunk: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        if let Self::Observed(receipt) = self {
            return Session::send_observed_input_bytes_while(receipt, bytes, before_chunk);
        }
        for batch in raw_byte_batches(bytes) {
            let mut argv: Vec<String> = ["send-keys", "-t", self.checked_id()?, "-H"]
                .map(String::from)
                .to_vec();
            argv.extend(batch);
            before_chunk()?;
            self.apply(&argv, &crate::tmux::TmuxCommandDeadline::new())?;
        }
        Ok(())
    }

    pub(crate) fn paste(self, text: &str) -> Result<()> {
        self.paste_while(text, || Ok(()))
    }

    /// The named buffer belongs to this paste; delete it even if authorization is lost after loading.
    pub(crate) fn paste_while(
        self,
        text: &str,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        static SEND_COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = SEND_COUNTER.fetch_add(1, Ordering::Relaxed);
        let buf_name = format!("aoe-send-{}-{}", std::process::id(), seq);
        let command = || match self {
            Self::Observed(receipt) | Self::Agent(_, _, receipt) => {
                crate::tmux::tmux_query_command_for_socket(&receipt.server.socket)
            }
            _ => crate::tmux::tmux_command(),
        };
        Self::paste_with_buffer(
            text,
            &buf_name,
            &crate::tmux::TmuxCommandDeadline::new(),
            command,
            |deadline| {
                let args = ["-d", "-p", "-b", &buf_name];
                if let Self::Observed(receipt) = self {
                    authorize()?;
                    return Session::guarded_input_with_deadline(
                        receipt,
                        "paste-buffer",
                        &args,
                        deadline,
                    );
                }
                let pane = self.checked_id()?;
                let argv =
                    ["paste-buffer", "-t", pane, "-d", "-p", "-b", &buf_name].map(String::from);
                authorize()?;
                if matches!(self, Self::Agent(..)) {
                    return self.apply(&argv, deadline);
                }
                let output = deadline.run(command().args(argv))?;
                anyhow::ensure!(
                    output.status.success(),
                    "tmux paste-buffer failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            },
        )
    }

    fn paste_with_buffer(
        text: &str,
        buf_name: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
        command: impl Fn() -> std::process::Command,
        effect: impl FnOnce(&crate::tmux::TmuxCommandDeadline) -> Result<()>,
    ) -> Result<()> {
        // A regular stdin file cannot block on pipe capacity if the client stops reading.
        let mut input = tempfile::tempfile()?;
        input.write_all(text.as_bytes())?;
        input.rewind()?;
        let result = (|| {
            let output = deadline.run_with_stdin(
                command().args(["load-buffer", "-b", buf_name, "-"]),
                Stdio::from(input),
            )?;
            anyhow::ensure!(
                output.status.success(),
                "tmux load-buffer failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            effect(deadline)
        })();
        if result.is_err() {
            let cleanup = crate::tmux::TmuxCommandDeadline::until(
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            let _ = cleanup.run(command().args(["delete-buffer", "-b", buf_name]));
        }
        result
    }

    pub(crate) fn send_keys(self, args: &[&str]) -> Result<()> {
        if let Self::Observed(receipt) = self {
            return Session::guarded_input(receipt, "send-keys", args);
        }
        let mut argv: Vec<String> = ["send-keys", "-t", self.checked_id()?]
            .map(String::from)
            .to_vec();
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.apply(&argv, &crate::tmux::TmuxCommandDeadline::new())
    }

    /// Run one tmux write. For a receipt pane a shell check re-reads the
    /// foreground process and executable, and tmux compares the pane, its leader
    /// and its foreground command on both sides of that check, the second time in
    /// the command queue step before the write.
    ///
    /// A pane cannot be written atomically with a process check: a handoff after
    /// that last comparison, or one during the shell check to a process with the
    /// same command name, still receives the write.
    fn apply(self, argv: &[String], deadline: &crate::tmux::TmuxCommandDeadline) -> Result<()> {
        let Self::Agent(_, pane, receipt) = self else {
            let output = deadline.run(crate::tmux::tmux_command().args(argv))?;
            if !output.status.success() {
                bail!(
                    "Failed to send keys: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return Ok(());
        };
        Session::write_to_receipt(
            receipt,
            Some(pane),
            &argv[0],
            argv[3..].iter().map(String::as_str),
            deadline,
        )
    }

    /// Shell check run by tmux before the write: the probed process must still
    /// exist, on Linux with the probed executable, and own the terminal's
    /// foreground. Ownership comes last because it can change while the process
    /// and its executable stay the same.
    fn foreground_check(pane: &crate::daemon::AgentPaneIdentity) -> String {
        let leader = pane.pane_pid;
        let foreground = pane.foreground_pid;
        let mut check = format!("test -n \"$(ps -o pid= -p {foreground})\"");
        if let Some(image) = &pane.foreground_image {
            check.push_str(&format!(
                " && test \"$(stat -Lc '%d:%i' /proc/{foreground}/exe 2>/dev/null)\" = \"{image}\""
            ));
        }
        check.push_str(&format!(
            " && test \"$(ps -o tpgid= -p {leader} | tr -d ' ')\" = \"{foreground}\""
        ));
        #[cfg(test)]
        check.push_str(&crate::tmux::test_helpers::foreground_check_step(
            &pane.pane_id,
        ));
        check
    }

    /// Quote for command parsing only. `if-shell` branches and `-F` conditions nest
    /// without a format pass between the levels, so `#` must not be doubled.
    fn quoted(word: &str) -> String {
        Session::tmux_command_format_string(word)
    }

    /// Quote only words tmux would split or expand. Hex batches and key names
    /// stay bare, so a guarded write stays well under the command limit.
    fn word(word: &str) -> String {
        if word.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '-' | '_' | '.' | '/' | ':' | '@' | '%' | '+' | '=')
        }) {
            word.to_owned()
        } else {
            Self::quoted(word)
        }
    }

    #[cfg(test)]
    pub(crate) fn send_guarded_for_test(self, args: &[&str]) -> Result<()> {
        let mut argv: Vec<String> = ["send-keys", "-t", self.id()].map(String::from).to_vec();
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.apply(&argv, &crate::tmux::TmuxCommandDeadline::new())
    }
}

fn sanitize_session_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(20)
        .collect()
}

/// Max bytes per `send-keys -H` fork. Each byte becomes one two-char
/// argv entry, so a bound well under ARG_MAX keeps the spawn safe on
/// every platform (macOS caps argv+envp at 256KB). A guarded write also
/// serializes the batch into one `if-shell` command, which tmux caps at
/// 16 KiB; 3000 bare hex words stay under it.
const MAX_RAW_BYTES_PER_SEND: usize = 3000;

/// Split a raw byte payload into per-fork hex argument batches for
/// [`Session::send_raw_bytes`]. Pure so the chunk bound and byte order
/// are unit-testable without tmux.
fn raw_byte_batches(bytes: &[u8]) -> Vec<Vec<String>> {
    bytes
        .chunks(MAX_RAW_BYTES_PER_SEND)
        .map(|chunk| chunk.iter().map(|b| format!("{:02x}", b)).collect())
        .collect()
}

/// Carries a scoped launch into its shell; distinct from the launch's own
/// heredoc on fd 3 and the container env fd.
const SCOPED_LAUNCH_FD: u8 = 4;
const _: () = assert!(
    SCOPED_LAUNCH_FD != 3 && SCOPED_LAUNCH_FD != crate::session::environment::CONTAINER_EXEC_ENV_FD
);

/// Set per pane by tmux or by the launch shell. A script export would run after
/// them, pointing the pane at an outer tmux, pinning a stale `PWD`, or, for the
/// identity names under zsh, calling `setuid`.
const PANE_OWNED_ENV_KEYS: &[&str] = &[
    "_",
    "EGID",
    "EUID",
    "GID",
    "IFS",
    "OLDPWD",
    "PWD",
    "SHLVL",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TMUX",
    "TMUX_PANE",
    "UID",
    "USERNAME",
];

/// Host env pairs as launch-script exports. Values stay off tmux's argv, which
/// `ps` shows to other users and which macOS keeps as the tmux server's title.
pub(super) fn launch_script_env(pairs: Vec<(String, String)>) -> Vec<PaneEnvMutation> {
    pairs
        .into_iter()
        .filter(|(key, _)| !PANE_OWNED_ENV_KEYS.contains(&key.as_str()))
        .map(|(key, value)| PaneEnvMutation::set(key, value))
        .collect()
}

/// A one-shot, mode-0600 environment channel for a pane command.
///
/// The guard owns cleanup until the pane unlinks the file after sourcing it.
/// A successful tmux create alone does not transfer cleanup ownership.
pub(super) struct EphemeralEnvFile {
    path: Option<std::path::PathBuf>,
    container_env_path: Option<std::path::PathBuf>,
}

impl EphemeralEnvFile {
    pub(super) fn create(
        env: &[PaneEnvMutation],
        container_env: &[(String, String)],
    ) -> Result<Self> {
        let mut channel = Self {
            path: None,
            container_env_path: None,
        };
        if !container_env.is_empty() {
            let file = crate::session::environment::container_env_file(
                container_env
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )?;
            let (_handle, path) = file.keep().map_err(|error| error.error)?;
            channel.container_env_path = Some(path);
        }

        let mut file = tempfile::Builder::new()
            .prefix(PANE_ENV_FILE_PREFIX)
            .tempfile()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        for mutation in env {
            let key = mutation.key();
            if !crate::session::environment::is_valid_env_key(key) {
                tracing::warn!(target: "session.create", "invalid protected environment key '{}'; skipping", key);
                continue;
            }
            match mutation {
                PaneEnvMutation::Set { key, value } => {
                    // A read-only name aborts zsh and POSIX-mode bash, so try it in a
                    // subshell first. Builtins only: the value never reaches an argv.
                    let export = format!("export {}={}", key, shell_escape_script_word(value));
                    writeln!(file, "if ({export}) 2>/dev/null; then {export}; fi")?;
                }
                PaneEnvMutation::Unset { key } => writeln!(file, "unset {}", key)?,
            }
        }
        file.flush()?;
        let (_handle, path) = file.keep().map_err(|error| error.error)?;
        channel.path = Some(path);
        Ok(channel)
    }

    /// `scope` runs the launch as `<prefix> env ... <shell> /dev/fd/4` with the
    /// launch in a heredoc on fd 4, still a child of the pane shell, so it
    /// stays out of every argv. `env` restores the pane's `INVOCATION_ID`,
    /// which `systemd-run` overwrites.
    pub(super) fn wrap_command(
        &self,
        command: Option<&str>,
        scope: Option<&crate::process::systemd::ScopePrefix>,
    ) -> Result<String> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("protected environment channel already consumed"))?;
        let launch = command.map(str::to_owned).unwrap_or_else(|| {
            crate::session::environment::login_shell_command(
                &crate::session::environment::user_shell(),
            )
        });
        let shell = crate::session::environment::user_posix_shell();
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        if let Some(container_env_path) = self.container_env_path.as_deref() {
            writeln!(
                file,
                "exec {}<{} || exit 1",
                crate::session::environment::CONTAINER_EXEC_ENV_FD,
                shell_escape_script_word(&container_env_path.to_string_lossy())
            )?;
            writeln!(
                file,
                "rm -f -- {}",
                shell_escape_script_word(&container_env_path.to_string_lossy())
            )?;
        }
        writeln!(
            file,
            "rm -f -- {}",
            shell_escape_script_word(&path.to_string_lossy())
        )?;
        match scope {
            Some(scope) => {
                // The inner shell closes fd 4 first, so the agent does not inherit it.
                let body = format!("exec {SCOPED_LAUNCH_FD}<&-\n{launch}");
                let mut delimiter = "AOE_SCOPED_LAUNCH".to_string();
                while body.lines().any(|line| line == delimiter) {
                    delimiter.push('_');
                }
                let words: Vec<String> = scope
                    .with_env_restore()
                    .iter()
                    .map(|word| shell_escape_script_word(word))
                    .chain([
                        // Expanded by the pane shell, so it carries the pane's value.
                        r#"${INVOCATION_ID+"INVOCATION_ID=$INVOCATION_ID"}"#.to_string(),
                        shell_escape_script_word(&shell),
                        format!("/dev/fd/{SCOPED_LAUNCH_FD} {SCOPED_LAUNCH_FD}<<'{delimiter}'"),
                    ])
                    .collect();
                writeln!(file, "{}\n{body}\n{delimiter}", words.join(" "))?;
            }
            None => writeln!(file, "{launch}")?,
        }
        file.flush()?;

        // The pane command is one short script invocation: exports and the launch
        // stay in the file.
        Ok(format!(
            "exec {} {}",
            crate::session::environment::shell_escape(&shell),
            crate::session::environment::shell_escape(&path.to_string_lossy())
        ))
    }

    pub(super) fn wait_until_consumed(&self, timeout: Duration) -> bool {
        let Some(path) = self.path.as_deref() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        loop {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
                Err(_) => return false,
                Ok(_) if Instant::now() >= deadline => return false,
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    pub(super) fn disarm(&mut self) {
        self.path = None;
        self.container_env_path = None;
    }
}

impl Drop for EphemeralEnvFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.container_env_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// How [`Session::send_keys_with_delay`] delivers `text` before its Enter.
pub(crate) enum SubmitText<'a> {
    /// Beyond a few characters, or multi-line: an Enter right after literal keystrokes
    /// can land inside the agent's paste-burst window and insert a newline instead.
    Paste(&'a str),
    /// Typed literally, padded so a leading `/` cannot leave autocomplete open.
    Literal(std::borrow::Cow<'a, str>),
}

pub(crate) fn submit_text(text: &str) -> SubmitText<'_> {
    const PASTE_BYTE_THRESHOLD: usize = 16;
    if text.len() >= PASTE_BYTE_THRESHOLD || text.contains('\n') {
        SubmitText::Paste(text)
    } else {
        SubmitText::Literal(pad_slash_command_for_autocomplete(text))
    }
}

/// Split a literal payload into its leading content and the count of trailing `;` bytes.
/// tmux drops a trailing `;` from a `send-keys -l` payload, reading it as a command
/// separator even after `--` (#1942), so callers send `head` literally and the
/// semicolons as raw bytes. Embedded and leading semicolons survive untouched.
fn peel_trailing_semicolons(s: &str) -> (&str, usize) {
    let head = s.trim_end_matches(';');
    (head, s.len() - head.len())
}

/// A leading `/` opens some agents' autocomplete, which would eat the Enter;
/// a trailing space closes it.
fn pad_slash_command_for_autocomplete(text: &str) -> std::borrow::Cow<'_, str> {
    if text.trim_start().starts_with('/') {
        std::borrow::Cow::Owned(format!("{text} "))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Build the argument list for tmux new-session command. Shared by the
/// agent session and the paired/container terminal sessions (their
/// invocations are identical; only the session-name prefix differs).
/// Extracted for testability.
pub(crate) fn build_create_args(
    session_name: &str,
    working_dir: &str,
    env: &[(&str, &str)],
    command: Option<&str>,
    size: Option<(u16, u16)>,
) -> Vec<String> {
    let mut args = vec![
        "new-session".to_string(),
        "-d".to_string(),
        "-s".to_string(),
        session_name.to_string(),
        "-c".to_string(),
        working_dir.to_string(),
    ];

    // `-e` needs tmux 3.2+, already assumed elsewhere. Argv is world-readable:
    // only non-secret values belong here; see `launch_script_env`.
    for (key, value) in env {
        args.push("-e".to_string());
        args.push(format!("{key}={value}"));
    }

    if let Some((width, height)) = size {
        args.push("-x".to_string());
        args.push(width.to_string());
        args.push("-y".to_string());
        args.push(height.to_string());
    }

    if let Some(cmd) = command {
        args.push(cmd.to_string());
    }

    args
}

#[cfg(test)]
mod tests {
    use crate::tmux::utils::{append_pane_base_index_args, append_remain_on_exit_args};

    #[cfg(target_os = "linux")]
    use super::super::test_helpers::require_tmux;
    use super::super::test_helpers::{
        only_pane_id, pane_field, wait_for_pane_command, wait_for_pane_dead, TmuxTestSession,
    };
    use super::*;
    struct ReadyCaptureProbe {
        captured: std::sync::mpsc::Sender<String>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    thread_local! {
        static READY_CAPTURE: std::cell::RefCell<Option<ReadyCaptureProbe>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn observe_ready_capture(content: &str) {
        READY_CAPTURE.with(|slot| {
            if let Some(probe) = slot.borrow().as_ref() {
                if probe.captured.send(content.to_owned()).is_ok() {
                    let _ = probe.resume.recv();
                }
            }
        });
    }

    struct ReadyCaptureGuard(Option<ReadyCaptureProbe>);

    impl ReadyCaptureGuard {
        fn install(probe: ReadyCaptureProbe) -> Self {
            Self(READY_CAPTURE.with(|slot| slot.replace(Some(probe))))
        }
    }

    impl Drop for ReadyCaptureGuard {
        fn drop(&mut self) {
            READY_CAPTURE.with(|slot| slot.replace(self.0.take()));
        }
    }

    /// Helper: check if tmux is available for tests that need it
    fn tmux_available() -> bool {
        crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Leave one window at index 1, regardless of the server configuration.
    fn rebase_first_window_to_index_one(session_name: &str) {
        let target = format!("={session_name}:");
        let window = pane_field(session_name, "#{window_id}");
        let index = pane_field(session_name, "#{window_index}");
        let set = crate::tmux::tmux_command()
            .args([
                "set-option",
                "-t",
                &target,
                "base-index",
                "1",
                ";",
                "set-option",
                "-t",
                &target,
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("set base-index");
        assert!(set.status.success());
        if index != "1" {
            let moved = crate::tmux::tmux_command()
                .args([
                    "move-window",
                    "-d",
                    "-s",
                    &window,
                    "-t",
                    &format!("{session_name}:1"),
                ])
                .output()
                .expect("move window");
            assert!(
                moved.status.success(),
                "move window: {}",
                String::from_utf8_lossy(&moved.stderr)
            );
        }
        let listed = crate::tmux::tmux_command()
            .args(["list-windows", "-t", &target, "-F", "#{window_index}"])
            .output()
            .expect("list windows");
        assert!(listed.status.success());
        assert_eq!(String::from_utf8_lossy(&listed.stdout).trim(), "1");
    }

    /// Set the server-global `pane-base-index` for the rest of the scope and
    /// restore the previous value on drop, including on unwind.
    ///
    /// Modelling a user who sets `pane-base-index 1` needs the global option:
    /// aoe pins the session-level one, and a window-level value would take
    /// precedence over that pin rather than losing to it. Every test in this
    /// binary that forks `tmux new-session` carries the default
    /// `#[serial_test::serial]` key, so the global is exclusive for the
    /// guard's lifetime. Construct it only once a session exists: both
    /// `set-option -g` and `show-options -g` fail against a stopped server.
    struct GlobalPaneBaseIndex(String);

    impl GlobalPaneBaseIndex {
        fn set(value: &str) -> Self {
            // A failed read would restore an empty string, and
            // `set-option -g pane-base-index ""` leaves the global at `value`
            // for the rest of the binary's run: every later unpinned session
            // then numbers panes from 1 and the `.0` targets fall through to
            // the active pane.
            let read = crate::tmux::tmux_command()
                .args(["show-options", "-g", "-v", "pane-base-index"])
                .output()
                .expect("tmux show-options -g pane-base-index");
            assert!(
                read.status.success(),
                "failed to read the global pane-base-index: {}",
                String::from_utf8_lossy(&read.stderr)
            );
            let previous = String::from_utf8_lossy(&read.stdout).trim().to_string();
            // tmux prints the default rather than nothing, so an empty read
            // means the option is not what this guard thinks it is; restoring
            // `""` would leave the global at `value` for the rest of the run.
            assert!(
                !previous.is_empty(),
                "tmux reported no global pane-base-index to restore"
            );
            let applied = crate::tmux::tmux_command()
                .args(["set-option", "-g", "pane-base-index", value])
                .output()
                .expect("tmux set-option -g pane-base-index");
            assert!(
                applied.status.success(),
                "failed to set a global pane-base-index of {value}"
            );
            Self(previous)
        }
    }

    impl Drop for GlobalPaneBaseIndex {
        fn drop(&mut self) {
            let _ = crate::tmux::tmux_command()
                .args(["set-option", "-g", "pane-base-index", &self.0])
                .output();
        }
    }

    /// Create a detached session for the composite tests, applying the guards
    /// the rest of this module treats as mandatory:
    ///
    /// * `pane-base-index 0` chained into the create, so the `^.{i}` indexed
    ///   pane targets the layout probe uses resolve on a host that sets
    ///   `pane-base-index 1` globally (#488, #2231).
    /// * [`refresh_session_cache`] afterwards, because every capture entry point
    ///   is `exists()`-gated and a cache refreshed concurrently by another test
    ///   would make the call a silent `Ok("")` rather than a visible failure.
    fn start_composite_session(name: &str, cols: u16, rows: u16, cmd: &str) -> Session {
        let status = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                &cols.to_string(),
                "-y",
                &rows.to_string(),
                cmd,
                ";",
                "set-option",
                "-t",
                name,
                "pane-base-index",
                "0",
            ])
            .status()
            .expect("tmux new-session");
        assert!(status.success(), "failed to create {name}");
        refresh_session_cache();
        Session::from_name(name)
    }

    /// Split `session` horizontally and refresh the cache, mirroring
    /// [`start_composite_session`]'s guards for the second pane.
    fn split_composite_session(session: &Session, cmd: &str) {
        let status = crate::tmux::tmux_command()
            .args(["split-window", "-h", "-t", &session.name, cmd])
            .status()
            .expect("tmux split-window");
        assert!(status.success(), "failed to split {}", session.name);
        refresh_session_cache();
    }

    /// Poll until the pane has painted `needle`. A fixed sleep is flaky under
    /// parallel suite load: the shell must spawn and the command run before a
    /// capture sees anything. Mirrors
    /// `capture_pane_with_cursor_returns_content_and_cursor`.
    fn wait_for_pane_text(session: &Session, needle: &str) {
        wait_for_text(session, needle, "pane", |s| s.capture_pane(20));
    }

    /// Poll until the composited capture contains `needle`, for the panes a
    /// plain `capture_pane` cannot see.
    fn wait_for_composite_text(session: &Session, needle: &str) {
        wait_for_text(session, needle, "composite", |s| {
            s.capture_window_composited(20)
        });
    }

    /// Shared poll loop. Reports the LAST OBSERVED capture on timeout rather
    /// than taking a fresh one, which is the thing you want when this trips in
    /// CI: a re-capture at panic time can show different content than the poll
    /// ever saw, which sends the reader chasing the wrong thing.
    fn wait_for_text(
        session: &Session,
        needle: &str,
        what: &str,
        capture: impl Fn(&Session) -> Result<String>,
    ) {
        let mut last = None;
        for _ in 0..50 {
            let seen = capture(session).unwrap_or_default();
            if seen.contains(needle) {
                return;
            }
            last = Some(seen);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!(
            "{what} for {} never painted {needle:?}; last seen: {last:?}",
            session.name
        );
    }

    /// A tmux server stopped with SIGSTOP accepts the connection and never answers, as a wedged
    /// one does. Its capture ends at the deadline, and the killed client is reaped.
    #[cfg(unix)]
    #[test]
    fn a_capture_from_a_stopped_server_ends_at_its_deadline() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let dir = tempfile::tempdir().expect("socket dir");
        let socket = dir.path().join("s");
        let tmux = || {
            let mut command = std::process::Command::new("tmux");
            command.arg("-S").arg(&socket).args(["-f", "/dev/null"]);
            command
        };
        let started = tmux()
            .args(["new-session", "-d", "-s", "wedged", "sleep 600"])
            .status()
            .expect("start a private tmux server");
        assert!(started.success());
        let pid_out = tmux()
            .args(["display-message", "-p", "#{pid}"])
            .output()
            .expect("read the server pid");
        let pid: i32 = String::from_utf8_lossy(&pid_out.stdout)
            .trim()
            .parse()
            .expect("server pid");

        /// Resumes and kills the private server however the test ends, a panic included.
        struct Server<'a>(nix::unistd::Pid, &'a std::path::Path);
        impl Drop for Server<'_> {
            fn drop(&mut self) {
                let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
                let _ = std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(self.1)
                    .arg("kill-server")
                    .status();
                let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGKILL);
            }
        }
        let server = Server(nix::unistd::Pid::from_raw(pid), &socket);
        nix::sys::signal::kill(server.0, nix::sys::signal::Signal::SIGSTOP).expect("SIGSTOP");
        let state = |pid: i32| {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let bound = std::time::Instant::now() + Duration::from_secs(10);
        while !state(pid).starts_with('T') {
            assert!(
                std::time::Instant::now() < bound,
                "the server never stopped: {:?}",
                state(pid)
            );
            std::thread::yield_now();
        }

        let mut capture = capture_target_command(tmux(), "wedged", 0);
        let timeout = Duration::from_millis(300);
        let before = std::time::Instant::now();
        let err = crate::tmux::TmuxCommandDeadline::with_timeout(timeout)
            .run(&mut capture)
            .expect_err("a stopped server never answers");
        let waited = before.elapsed();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(waited < timeout + Duration::from_secs(5), "{waited:?}");
        let socket_text = socket.to_string_lossy().into_owned();
        let ps = std::process::Command::new("ps")
            .args(["-eo", "pid=,args="])
            .output()
            .expect("ps");
        let leftover: Vec<String> = String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|line| line.contains(&socket_text))
            .filter(|line| line.split_whitespace().next() != Some(pid.to_string().as_str()))
            .map(str::to_owned)
            .collect();
        assert!(
            leftover.is_empty(),
            "a client outlived its deadline: {leftover:?}"
        );
        drop(server);
    }

    /// Every capture inside the readiness wait is cut off at the wait's own deadline, one shared
    /// instant rather than a fresh budget per poll.
    #[test]
    fn readiness_captures_never_outlast_the_wait() {
        let deadline = Instant::now() + Duration::from_millis(1000);
        let seen = std::cell::RefCell::new(Vec::new());
        let ready = Session::poll_until_ready(
            deadline,
            &["never"],
            |_| None::<()>,
            |deadline| {
                seen.borrow_mut().push(deadline.deadline);
                Ok(None)
            },
        );
        assert_eq!(ready, Ok(false));
        let seen = seen.into_inner();
        assert!(seen.len() >= 2, "{seen:?}");
        // Compare instants, not `now + remaining()`: that saturates to `now` on a late poll.
        assert!(seen.iter().all(|d| *d == deadline), "{deadline:?} {seen:?}");
    }

    /// Each capture entry point runs through its deadline: a spent one captures nothing from a
    /// live pane that the same call reads without it.
    #[test]
    #[serial_test::serial]
    fn a_spent_deadline_stops_every_capture_entry_point() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (_guard, session) = owner_lock_session("aoe_test_capture_deadline");
        let pane = only_pane_id(session.name());
        let spent = || crate::tmux::TmuxCommandDeadline::with_timeout(Duration::ZERO);
        let fresh = crate::tmux::TmuxCommandDeadline::new;
        assert!(session
            .capture_target(&pane, 0, &fresh())
            .unwrap()
            .is_some());
        let rows: [(&str, Box<dyn Fn() -> bool>); 2] = [
            (
                "capture_target",
                Box::new(|| {
                    session
                        .capture_target(&pane, 0, &spent())
                        .unwrap()
                        .is_some()
                }),
            ),
            (
                "try_capture_pane_in_with",
                Box::new(|| session.try_capture_pane_in_with(&pane, 0, &spent()).is_ok()),
            ),
        ];
        for (name, captured) in rows {
            assert!(!captured(), "{name} captured past a spent deadline");
        }

        // capture_with probes first, so its deadline has to survive them and run out at the
        // capture itself. Warm the exists cache, count the probes, then spend the deadline there.
        let executions = || crate::tmux::TMUX_COMMAND_EXECUTIONS.with(std::cell::Cell::get);
        let capture_with = |deadline| session.capture_with(0, &deadline).ok().flatten();
        let _ = capture_with(fresh());
        let before = executions();
        assert!(
            capture_with(fresh()).is_some(),
            "capture_with reads the live pane"
        );
        let probes = executions() - before - 1;
        assert!(probes >= 1, "capture_with resolves its pane first");
        let budget = i64::try_from(probes).unwrap();
        let before = executions();
        assert!(
            capture_with(crate::tmux::TmuxCommandDeadline::expiring_after_commands(
                budget
            ))
            .is_none(),
            "capture_with captured past a spent deadline"
        );
        assert_eq!(
            executions() - before,
            probes,
            "capture_with's probes ran, its capture didn't"
        );
        assert!(
            capture_with(crate::tmux::TmuxCommandDeadline::expiring_after_commands(
                budget + 1
            ))
            .is_some(),
            "capture_with captures with one command to spare"
        );
        for (name, run) in [
            (
                "capture_pane_in_session",
                Box::new(|| {
                    capture_pane_in_session(&pane, session.name(), 0).unwrap();
                }) as Box<dyn Fn()>,
            ),
            (
                "capture_pane_full",
                Box::new(|| {
                    session.capture_pane_full().unwrap();
                }),
            ),
        ] {
            let before = crate::tmux::TMUX_COMMAND_EXECUTIONS.with(std::cell::Cell::get);
            run();
            assert!(
                crate::tmux::TMUX_COMMAND_EXECUTIONS.with(std::cell::Cell::get) > before,
                "{name} ran its capture without a deadline"
            );
        }
    }

    /// A failed `capture-pane` is no output at all, while a successful empty one is a blank pane.
    #[test]
    fn a_failed_capture_is_kept_apart_from_a_blank_pane() {
        for (success, stdout, expected) in [
            (true, "x", Some("x")),
            (true, "", Some("")),
            (false, "junk", None),
        ] {
            assert_eq!(
                capture_output(success, stdout.as_bytes()).as_deref(),
                expected,
                "{success} {stdout:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn only_the_strict_capture_reports_a_missing_session() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let missing =
            Session::from_name(&format!("aoe_test_no_such_session_{}", std::process::id()));
        assert!(missing.try_capture_pane(10).is_err());
        assert_eq!(missing.capture_pane(10).unwrap(), "");
    }

    #[test]
    fn peel_trailing_semicolons_splits_trailing_run_only() {
        // tmux eats a trailing `;` from a `send-keys -l` payload, so callers peel
        // the trailing run and sends it as raw hex (#1942).
        assert_eq!(peel_trailing_semicolons(";"), ("", 1));
        assert_eq!(peel_trailing_semicolons("ls;"), ("ls", 1));
        assert_eq!(peel_trailing_semicolons(";;"), ("", 2));
        assert_eq!(peel_trailing_semicolons("a;;"), ("a", 2));
        // Embedded and leading semicolons survive `-l`, so they stay on the
        // literal head and nothing is peeled.
        assert_eq!(peel_trailing_semicolons("a;b"), ("a;b", 0));
        assert_eq!(peel_trailing_semicolons(";a"), (";a", 0));
        assert_eq!(peel_trailing_semicolons("hello"), ("hello", 0));
        assert_eq!(peel_trailing_semicolons(""), ("", 0));
    }

    #[test]
    fn raw_byte_batches_chunk_and_roundtrip_in_order() {
        for len in [0, MAX_RAW_BYTES_PER_SEND + 10, 100_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 256) as u8).collect();
            let batches = raw_byte_batches(&payload);
            assert_eq!(batches.len(), len.div_ceil(MAX_RAW_BYTES_PER_SEND), "{len}");
            assert!(batches[..batches.len().saturating_sub(1)]
                .iter()
                .all(|batch| batch.len() == MAX_RAW_BYTES_PER_SEND));
            let roundtrip: Vec<u8> = batches
                .iter()
                .flatten()
                .map(|h| {
                    assert_eq!(h.len(), 2, "{h:?} is not two hex digits");
                    u8::from_str_radix(h, 16).unwrap()
                })
                .collect();
            assert_eq!(roundtrip, payload, "{len}");
        }
    }

    #[test]
    fn pads_slash_prefixed_messages_only() {
        let cases = [
            ("/audit", "/audit "),
            ("/", "/ "),
            ("  /audit", "  /audit "),
            ("audit", "audit"),
            ("please run /audit", "please run /audit"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(
                pad_slash_command_for_autocomplete(input),
                expected,
                "input {input:?}"
            );
        }
    }

    /// A known marker must take precedence over stable loading content.
    #[test]
    #[serial_test::serial]
    fn wait_until_ready_blocks_until_the_marker_appears() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_ready_marker");
        let name = guard.name().to_string();
        let temp = tempfile::tempdir().expect("release tempdir");
        let release = temp.path().join("release");
        let quote =
            |p: &std::path::Path| format!("'{}'", p.to_string_lossy().replace('\'', r#"'\''"#));
        // Hold a stable loading screen until the waiter has rejected it.
        let script = format!(
            "echo 'booting, please wait ...'; until [ -f {} ]; do sleep 0.02; done; echo 'ask anything...'; sleep 30",
            quote(&release)
        );
        let status = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "80",
                "-y",
                "24",
                "sh",
                "-c",
                &script,
                ";",
                "set-option",
                "-t",
                &name,
                "pane-base-index",
                "0",
            ])
            .status()
            .expect("tmux new-session");
        assert!(status.success());
        refresh_session_cache();

        struct ReleaseOnDrop<'a>(&'a std::path::Path);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                let _ = std::fs::write(self.0, b"");
            }
        }
        let (captured_tx, captured_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (stable, last, premature, returned_on_marker, released, joined) =
            std::thread::scope(|scope| {
                let name = &name;
                let waiter = scope.spawn(move || {
                    let _probe = ReadyCaptureGuard::install(ReadyCaptureProbe {
                        captured: captured_tx,
                        resume: resume_rx,
                    });
                    Session::from_name(name)
                        .wait_until_ready(std::time::Duration::from_secs(60), &["ask anything"]);
                });
                let _release_on_unwind = ReleaseOnDrop(&release);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut stable = 0;
                let mut last: Option<String> = None;
                let mut premature = false;
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    let Ok(now) = captured_rx.recv_timeout(remaining) else {
                        break;
                    };
                    premature |= now.to_lowercase().contains("ask anything");
                    stable = if now.trim().len() <= 20 {
                        0
                    } else if last.as_deref() == Some(now.as_str()) {
                        stable + 1
                    } else {
                        1
                    };
                    last = Some(now);
                    // The third capture proves the first two decisions did not accept the static screen.
                    if stable >= 3 || premature {
                        break;
                    }
                    let _ = resume_tx.send(());
                }
                let released = std::fs::write(&release, b"");
                let _ = resume_tx.send(());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut marker_seen = false;
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    let Ok(now) = captured_rx.recv_timeout(remaining) else {
                        break;
                    };
                    marker_seen = now.to_lowercase().contains("ask anything");
                    let _ = resume_tx.send(());
                    if marker_seen {
                        break;
                    }
                }
                let returned = captured_rx.recv_timeout(std::time::Duration::from_secs(2));
                drop(resume_tx);
                drop(captured_rx);
                (
                    stable,
                    last,
                    premature,
                    marker_seen
                        && matches!(
                            returned,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                        ),
                    released,
                    waiter.join(),
                )
            });
        joined.expect("readiness waiter exits");
        released.expect("release the pane");
        assert!(!premature, "the marker appeared before release");
        assert!(
            stable >= 3,
            "waiter did not reject consecutive stable captures: {last:?}"
        );
        assert!(
            returned_on_marker,
            "the waiter must return upon observing the released marker"
        );
    }

    #[test]
    fn chrome_rows_accounts_for_status_bar_and_ignores_splits() {
        // #2766: the reporter's tmux yields a pane one row shorter than the
        // window (status bar), so a window sized to `rows` leaves a `rows - 1`
        // pane and the owner loop re-asserts forever. chrome=1 here lets the
        // caller size the window to rows+1 and land the pane at `rows`.
        assert_eq!(chrome_rows(67, 66), 1, "one status row");
        // No status bar (or a tmux that doesn't reserve the row when detached):
        // window == pane, chrome 0, pre-#2766 behavior preserved.
        assert_eq!(chrome_rows(66, 66), 0, "no chrome");
        // Multi-line status bar.
        assert_eq!(chrome_rows(68, 66), 2, "two status rows");
        assert_eq!(chrome_rows(71, 66), 5, "max plausible chrome");
        // A large delta is a multi-pane split, not chrome: resolve to 0 rather
        // than balloon the window chasing an unreachable pane size.
        assert_eq!(chrome_rows(40, 18), 0, "split layout is not chrome");
        // Degenerate: pane taller than window can't underflow.
        assert_eq!(chrome_rows(10, 20), 0, "saturating, no panic");
    }

    #[test]
    fn pane_segments_split_by_sentinel_and_drop_bad_geometry() {
        // raw capture -> (pane id, left, width, first row) per kept pane
        let cases: [(&str, &[(&str, u16, u16, &str)]); 3] = [
            (
                "@@s@@ %17 0 0 6 2\nleft1\nleft2\n@@s@@ %23 7 0 6 2\nright1\nright2\n",
                &[("%17", 0, 6, "left1"), ("%23", 7, 6, "right1")],
            ),
            (
                "@@s@@ bogus\norphan\n@@s@@ %23 0 0 4 1\nkeep\n",
                &[("%23", 0, 4, "keep")],
            ),
            ("just some output\n", &[]),
        ];
        for (raw, expected) in cases {
            let panes = parse_pane_segments(raw, "@@s@@");
            let got: Vec<(String, u16, u16, String)> = panes
                .iter()
                .map(|p| {
                    let row = crate::tmux::utils::strip_ansi(&p.rows[0]);
                    (
                        p.id.clone(),
                        p.geom.left,
                        p.geom.width,
                        row.trim_end().to_string(),
                    )
                })
                .collect();
            let expected: Vec<(String, u16, u16, String)> = expected
                .iter()
                .map(|&(id, left, width, row)| (id.to_string(), left, width, row.to_string()))
                .collect();
            assert_eq!(got, expected, "{raw:?}");
            assert!(panes
                .iter()
                .all(|p| p.rows.len() == usize::from(p.geom.height)));
        }
    }

    #[test]
    fn pane_cursor_parses_format_line() {
        let c = PaneCursor::parse("3 2 1 24 120 74 1 1 1 1").expect("parses");
        assert_eq!(
            c,
            PaneCursor {
                x: 3,
                y: 2,
                visible: true,
                pane_height: 24,
                history_size: 120,
                pane_width: 74,
                alternate_on: true,
                mouse_tracking: true,
                mouse_sgr: true,
                mouse_all: true,
                position_reliable: true,
                composite_pane0: None,
            }
        );
        // Legacy mouse (tracking on, SGR off) parses with mouse_sgr false.
        let c = PaneCursor::parse("3 2 1 24 120 74 1 1 0 0").expect("parses");
        assert!(c.mouse_tracking);
        assert!(!c.mouse_sgr);
        assert!(!c.mouse_all);
        // Button-only tracking (1000/1002): any + SGR set, all-motion off.
        let c = PaneCursor::parse("3 2 1 24 120 74 1 1 1 0").expect("parses");
        assert!(c.mouse_tracking && c.mouse_sgr);
        assert!(!c.mouse_all);
        // The six-field (pre-alternate/mouse) line still parses, the new
        // flags defaulting to false.
        let c = PaneCursor::parse("3 2 1 24 120 74").expect("parses");
        assert!(!c.alternate_on);
        assert!(!c.mouse_tracking);
        assert!(!c.mouse_sgr);
        assert!(!c.mouse_all);
        // Four-field (pre-history) lines still parse, trailing fields 0.
        let c = PaneCursor::parse("3 2 0 24").expect("parses");
        assert!(!c.visible);
        assert_eq!(c.history_size, 0);
        assert_eq!(c.pane_width, 0);
        assert!(!c.alternate_on);
        assert!(!c.mouse_tracking);
        assert!(!c.mouse_sgr);
        // cursor_flag 0 => hidden.
        assert!(!PaneCursor::parse("0 0 0 10").unwrap().visible);
        // Garbage / short input yields None rather than a bogus cursor.
        assert!(PaneCursor::parse("").is_none());
        assert!(PaneCursor::parse("1 2 3").is_none());
        assert!(PaneCursor::parse("a b c d").is_none());
        // A freshly parsed probe trusts its own position.
        assert!(
            PaneCursor::parse("3 2 1 24 120 74 1 1 1")
                .unwrap()
                .position_reliable
        );
    }

    #[test]
    fn merge_cursor_probes_trusts_position_only_without_drift() {
        let probe = |line: &str| PaneCursor::parse(line);
        // (before, after) -> (x, y, position_reliable) of the merged probe
        let cases = [
            (
                "3 2 1 24 120 80 1 1 1",
                "5 4 1 24 120 80 1 1 1",
                Some((5, 4, true)),
            ),
            // History growth or a pane resize between probes is drift.
            (
                "3 2 1 24 120 80 1 1 1",
                "3 2 1 24 137 80 1 1 1",
                Some((3, 2, false)),
            ),
            (
                "3 2 1 24 120 80 1 0 0",
                "3 2 1 30 120 80 1 0 0",
                Some((3, 2, false)),
            ),
            ("", "3 2 1 24 120 80 1 1 1", None),
            ("3 2 1 24 120 80 1 1 1", "", None),
            ("", "", None),
        ];
        for (before, after, expected) in cases {
            let merged = merge_cursor_probes(probe(before), probe(after));
            assert_eq!(
                merged.map(|m| (m.x, m.y, m.position_reliable)),
                expected,
                "{before:?} -> {after:?}"
            );
            if let Some(merged) = merged {
                assert_eq!(merged.alternate_on, probe(after).unwrap().alternate_on);
                assert_eq!(merged.mouse_sgr, probe(after).unwrap().mouse_sgr);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn session_created_is_conservative_epoch_millisecond_watermark() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_session_created");
        let output = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", guard.name()])
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());

        let created_at_ms = Session::from_name(guard.name()).created_at_ms().unwrap();
        assert!(created_at_ms > 0);
        assert_eq!(created_at_ms % 1000, 999);
    }

    /// The marker has to survive the wiring, not just tmux. Every kind is
    /// created through its own production path and read back through the very
    /// scan command and parser the session cache uses, so a typo in the `-F`
    /// string or a missing chain on one kind fails here. A rename must not
    /// lose the mark, since that is the case it exists for (smart rename is on
    /// by default).
    #[test]
    #[serial_test::serial]
    fn every_kind_is_marked_at_creation_and_keeps_its_mark_across_a_rename() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().to_string_lossy().to_string();
        // A distinct id per run so these names cannot collide with a parallel
        // test's, and a title that sanitizes cleanly.
        let id = format!("kindmark{}", std::process::id());
        let title = "Vikings";

        let agent = Session::new(&id, title).expect("agent session");
        let _agent_guard = TmuxTestSession::from_name(agent.name());
        agent
            .create(&dir, Some("sleep 30"), "default")
            .expect("create the agent session");

        let terminal = crate::tmux::TerminalSession::new(&id, title).expect("terminal session");
        let _terminal_guard = TmuxTestSession::from_name(terminal.name());
        terminal
            .create_with_size(&dir, Some("sleep 30"), None, "default")
            .expect("create the paired terminal");

        let tool = crate::tmux::ToolSession::new(&id, title, "lazygit");
        let _tool_guard = TmuxTestSession::from_name(tool.session_name());
        tool.create_with_size(&dir, "sleep 30", None, "default", &id, "lazygit")
            .expect("create the tool sub-session");

        let scan = crate::tmux::probe_live_sessions().expect("the scan reaches tmux");
        assert_eq!(
            scan.get(agent.name()).and_then(|s| s.kind),
            Some(crate::tmux::SessionKind::Agent),
        );
        assert_eq!(
            scan.get(terminal.name()).and_then(|s| s.kind),
            Some(crate::tmux::SessionKind::Terminal),
        );
        assert_eq!(
            scan.get(tool.session_name()).and_then(|s| s.kind),
            Some(crate::tmux::SessionKind::Tool),
        );

        let renamed = TmuxTestSession::new("aoe_test_kind_renamed");
        crate::tmux::tmux_command()
            .args(["rename-session", "-t", agent.name(), renamed.name()])
            .output()
            .expect("tmux rename-session");
        let scan = crate::tmux::probe_live_sessions().expect("the scan reaches tmux");
        assert_eq!(
            scan.get(renamed.name()).and_then(|s| s.kind),
            Some(crate::tmux::SessionKind::Agent),
            "the mark travels with the session, unlike its name"
        );
    }

    #[test]
    #[serial_test::serial]
    fn capture_remains_available_under_streaming_load() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_race");
        // Match production pane indexing even when tmux.conf uses pane-base-index 1.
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
                "bash -c 'i=0; while true; do echo line-$((i++)); done'",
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
        refresh_session_cache();
        let session = Session::from_name(guard.name());
        wait_for_pane_text(&session, "line-");

        // Cursor mapping is covered by the deterministic merge_cursor_probes tests.
        for _ in 0..30 {
            let (content, _cursor) = session
                .capture_pane_with_cursor(50)
                .expect("capture should not error under load");
            assert!(
                content.contains("line-"),
                "capture must contain producer output"
            );
        }
    }

    /// Detached 80x24 session with a known pane index, plus the cache refresh
    /// the lock paths need: the session is created behind the existence
    /// cache's back, and a cache warmed without it turns every exists()-guarded
    /// lock call into a false no-op.
    fn owner_lock_session(prefix: &str) -> (TmuxTestSession, Session) {
        let guard = TmuxTestSession::new(prefix);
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
                "sleep 30",
                ";",
                "set-window-option",
                "-t",
                guard.name(),
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(out.status.success());
        refresh_session_cache();
        let session = Session::from_name(guard.name());
        (guard, session)
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn recovered_composed_send_rechecks_the_foreground_before_enter() {
        super::super::test_helpers::require_tmux!();
        super::super::test_helpers::settle_server();
        let fixture = TmuxTestSession::new("aoe_test_send_pin");
        let session = start_composite_session(
            fixture.name(),
            80,
            24,
            "exec /bin/bash --noprofile --norc -c 'set -m; cat; echo SECOND_FOREGROUND; cat; :'",
        );
        let pane = only_pane_id(fixture.name());
        wait_for_pane_command(&pane, "cat");

        let identity = super::super::test_helpers::observe_test_agent(fixture.name(), &pane);
        let receipt = session.observe_input_pane(&pane).unwrap();
        let original_pid = pane_field(&pane, "#{pane_pid}");
        let target = pane.clone();
        let name = fixture.name().to_owned();
        super::super::test_helpers::on_text_typed(&pane, move || {
            super::InputPane::Resolved(&target)
                .send_keys(&["C-u"])
                .unwrap();
            super::InputPane::Resolved(&target)
                .send_keys(&["C-d"])
                .unwrap();
            let session = Session::from_name(&name);
            wait_for_pane_text(&session, "SECOND_FOREGROUND");
            wait_for_pane_command(&target, "cat");
            assert_eq!(pane_field(&target, "#{pane_pid}"), original_pid);
        });
        let error = session
            .send_keys_to_agent_pane(&identity, &receipt, "marker", 0)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("confirmed agent process changed"),
            "{error}"
        );
        assert_eq!(only_pane_id(fixture.name()), pane);
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn guarded_receipt_write_accepts_a_payload_over_four_kib() {
        super::super::test_helpers::require_tmux!();
        super::super::test_helpers::settle_server();
        let fixture = TmuxTestSession::new("aoe_test_input_batch");
        // Canonical mode would cap the line the tty holds for `cat`.
        let session =
            start_composite_session(fixture.name(), 80, 24, "stty -icanon -echo; exec cat");
        let pane = only_pane_id(fixture.name());
        wait_for_pane_command(&pane, "cat");
        let identity = super::super::test_helpers::observe_test_agent(fixture.name(), &pane);
        let receipt = session.observe_input_pane(&pane).unwrap();

        let mut sent = 0;
        // One full batch, then a payload split over two.
        for bytes in [super::MAX_RAW_BYTES_PER_SEND, 4500] {
            super::InputPane::Agent(&session, &identity, &receipt)
                .send_literal(&"A".repeat(bytes))
                .expect("a guarded batch must stay under tmux's command limit");
            sent += bytes;
            wait_for_text(&session, &"A".repeat(sent), "unwrapped pane", |s| {
                Ok(s.capture_pane(200)?.split_whitespace().collect())
            });
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn guarded_receipt_write_refuses_a_same_name_foreground_replacement() {
        super::super::test_helpers::require_tmux!();
        super::super::test_helpers::settle_server();
        let fixture = TmuxTestSession::new("aoe_test_foreground_guard");
        let session = start_composite_session(
            fixture.name(),
            80,
            24,
            "exec /bin/bash --noprofile --norc -c 'set -m; cat; echo SECOND_FOREGROUND; cat; :'",
        );
        let pane = only_pane_id(fixture.name());
        wait_for_pane_command(&pane, "cat");
        // The probe accepted this foreground `cat`; a second `cat` replaces it
        // under the same pane leader and command name.
        let identity = super::super::test_helpers::observe_test_agent(fixture.name(), &pane);
        let receipt = session.observe_input_pane(&pane).unwrap();
        super::InputPane::Resolved(&pane)
            .send_keys(&["C-u"])
            .unwrap();
        super::InputPane::Resolved(&pane)
            .send_keys(&["C-d"])
            .unwrap();
        wait_for_pane_text(&session, "SECOND_FOREGROUND");
        wait_for_pane_command(&pane, "cat");

        let error = super::InputPane::Agent(&session, &identity, &receipt)
            .send_guarded_for_test(&["-l", "--", "stale"])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("confirmed agent process changed"),
            "{error}"
        );
        super::InputPane::Resolved(&pane)
            .send_literal("fence")
            .unwrap();
        wait_for_pane_text(&session, "fence");
        assert!(
            !session
                .capture_pane(10)
                .unwrap_or_default()
                .contains("stale"),
            "input reached the replacement foreground process"
        );
    }

    /// A stopped agent keeps its PID and executable while its shell takes the
    /// terminal back, here after the shell check has passed.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn guarded_receipt_write_refuses_a_shell_that_resumed_during_the_check() {
        use super::InputPane;

        super::super::test_helpers::require_tmux!();
        type Write = fn(InputPane<'_>) -> anyhow::Result<()>;
        let writes: [(&str, Write); 3] = [
            ("text", |input| input.send_literal("stale")),
            ("paste", |input| input.paste("stale")),
            ("Enter", |input| input.send_keys(&["Enter"])),
        ];
        for (case, write) in writes {
            super::super::test_helpers::settle_server();
            let fixture = TmuxTestSession::new("aoe_test_resumed_shell");
            let session = start_composite_session(
                fixture.name(),
                80,
                24,
                "exec env PS1='READY> ' HISTFILE=/dev/null INPUTRC=/dev/null \
                 /bin/bash --noprofile --norc -i",
            );
            let pane = only_pane_id(fixture.name());
            wait_for_pane_text(&session, "READY>");
            let shell = InputPane::Resolved(&pane);
            shell.send_literal("cat").unwrap();
            shell.send_keys(&["Enter"]).unwrap();
            wait_for_pane_command(&pane, "cat");
            let identity = super::super::test_helpers::observe_test_agent(fixture.name(), &pane);
            let receipt = session.observe_input_pane(&pane).unwrap();

            // Ends once the shell owns the terminal. A handoff that never comes
            // leaves the check passing, so the write goes through and the test fails.
            super::super::test_helpers::on_foreground_checked(
                &pane,
                &format!(
                    "{{ kill -STOP {agent}; n=0; \
                     until test \"$(ps -o tpgid= -p {leader} | tr -d ' ')\" = {leader}; do \
                     n=$((n + 1)); test $n -lt 500 || break; sleep 0.01; done; }}",
                    agent = identity.foreground_pid,
                    leader = identity.pane_pid,
                ),
            );
            let result = write(InputPane::Agent(&session, &identity, &receipt));

            assert!(
                crate::process::process_birth_is_live(
                    identity.foreground_pid,
                    &identity.foreground_birth
                )
                .unwrap(),
                "{case}: the stopped agent must outlive the write"
            );
            assert_eq!(
                crate::process::foreground_image_identity(identity.foreground_pid).unwrap(),
                identity.foreground_image,
                "{case}"
            );
            wait_for_text(&session, "READY>READY>", "prompts", |s| {
                let screen = s.capture_pane(20)?;
                Ok("READY>".repeat(screen.matches("READY>").count()))
            });
            shell.send_literal("fence").unwrap();
            wait_for_pane_text(&session, "fence");
            let screen = session.capture_pane(20).unwrap();
            assert!(
                screen.trim_end().ends_with("READY> fence")
                    && screen.matches("READY>").count() == 2,
                "{case}: input reached the resumed shell:\n{screen}"
            );
            let error = result.expect_err(case);
            assert!(
                error
                    .to_string()
                    .contains("confirmed agent process changed"),
                "{case}: {error}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn guarded_receipt_write_refuses_a_pane_moved_during_foreground_check() {
        super::super::test_helpers::require_tmux!();
        let original = TmuxTestSession::new("aoe_test_input_move");
        let peer = TmuxTestSession::new("aoe_test_input_peer");
        let session = start_composite_session(original.name(), 80, 24, "exec cat");
        start_composite_session(peer.name(), 80, 24, "exec cat");
        let pane = only_pane_id(original.name());
        let peer_pane = only_pane_id(peer.name());
        wait_for_pane_command(&pane, "cat");
        let identity = super::super::test_helpers::observe_test_agent(original.name(), &pane);
        let receipt = session.observe_input_pane(&pane).unwrap();
        let output = crate::tmux::tmux_command()
            .args(["split-window", "-d", "-t", &pane, "exec cat"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        super::super::test_helpers::on_foreground_checked(
            &pane,
            &format!(
                "tmux -S {} join-pane -d -s {pane} -t {peer_pane}",
                crate::session::environment::shell_escape(&receipt.server.socket)
            ),
        );
        let result = InputPane::Agent(&session, &identity, &receipt)
            .send_guarded_for_test(&["-l", "--", "STALE"]);
        assert!(
            result.is_err(),
            "guard must refuse a pane moved to another session"
        );
        assert_eq!(pane_field(&pane, "#{session_name}"), peer.name());
        assert_eq!(
            pane_field(&pane, "#{pane_pid}"),
            identity.pane_pid.to_string()
        );

        InputPane::Resolved(&pane).send_literal("FENCE").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let output = crate::tmux::tmux_command()
                .args(["capture-pane", "-p", "-t", &pane])
                .output()
                .unwrap();
            let screen = String::from_utf8_lossy(&output.stdout);
            if screen.contains("FENCE") {
                assert!(!screen.contains("STALE"), "{screen}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{screen}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn guarded_receipt_write_refuses_a_pane_respawned_after_the_probe() {
        super::super::test_helpers::require_tmux!();
        super::super::test_helpers::settle_server();
        let fixture = TmuxTestSession::new("aoe_test_input_guard");
        let session = start_composite_session(fixture.name(), 80, 24, "exec cat");
        let pane = only_pane_id(fixture.name());
        wait_for_pane_command(&pane, "cat");
        let identity = super::super::test_helpers::observe_test_agent(fixture.name(), &pane);
        let receipt = session.observe_input_pane(&pane).unwrap();

        // The probe already accepted `identity`; the replacement arrives before the write.
        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exec cat"])
            .status()
            .unwrap()
            .success());
        wait_for_pane_command(&pane, "cat");
        let error = super::InputPane::Agent(&session, &identity, &receipt)
            .send_guarded_for_test(&["-l", "--", "stale"])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("confirmed agent process changed"),
            "{error}"
        );
        super::InputPane::Resolved(&pane)
            .send_literal("fence")
            .unwrap();
        wait_for_pane_text(&session, "fence");
        assert!(
            !session
                .capture_pane(10)
                .unwrap_or_default()
                .contains("stale"),
            "input reached the replacement after its probe"
        );
    }

    #[test]
    #[serial_test::serial]
    fn takeover_restores_the_moved_window_but_not_the_successor() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_takeover_size");
        let name = guard.name();
        assert!(crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "80",
                "-y",
                "24",
                "exec cat"
            ])
            .status()
            .unwrap()
            .success());
        refresh_session_cache();
        let session = Session::from_name(name);
        let first = only_pane_id(name);
        let moved = String::from_utf8(
            crate::tmux::tmux_command()
                .args([
                    "new-window",
                    "-d",
                    "-t",
                    &format!("={name}:"),
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "exec cat",
                ])
                .output()
                .expect("new-window")
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_ne!(moved, first);
        for pane in [&first, &moved] {
            assert!(crate::tmux::tmux_command()
                .args(["resize-window", "-t", pane, "-x", "90", "-y", "30"])
                .status()
                .unwrap()
                .success());
            assert_eq!(pane_field(pane, "#{window-size}"), "manual");
        }
        let moved_window = pane_field(&moved, "#{window_id}")
            .trim_start_matches('@')
            .parse()
            .unwrap();

        session.restore_automatic_size_except(&[moved_window]);
        assert_eq!(pane_field(&moved, "#{window-size}"), "latest");
        assert_eq!(pane_field(&first, "#{window-size}"), "manual");

        // The successor's current window must keep its own geometry.
        assert!(crate::tmux::tmux_command()
            .args(["select-window", "-t", &moved])
            .status()
            .unwrap()
            .success());
        assert!(crate::tmux::tmux_command()
            .args(["resize-window", "-t", &moved, "-x", "90", "-y", "30"])
            .status()
            .unwrap()
            .success());
        session.restore_automatic_size_except(&[moved_window]);
        assert_eq!(pane_field(&moved, "#{window-size}"), "manual");
    }

    #[test]
    #[serial_test::serial]
    fn missing_transport_target_never_sends_to_a_prefix_sibling() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let missing = TmuxTestSession::new("aoe_test_exact_transport");
        let sibling = TmuxTestSession::new(&format!("{}_t1", missing.name()));
        let sibling_session = start_composite_session(sibling.name(), 80, 24, "cat");
        let session = Session::from_name(missing.name());
        assert!(session.send_raw_bytes(b"wrong-target\n").is_err());
        assert!(session.paste_text("wrong-target\n").is_err());
        assert!(!sibling_session
            .capture_pane(10)
            .unwrap()
            .contains("wrong-target"));
    }

    #[test]
    #[serial_test::serial]
    fn size_owner_lock_claims_rejects_steals_and_releases() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (guard, session) = owner_lock_session("aoe_test_owner");

        // Vacant -> first claimer wins and is recorded.
        assert!(session.claim_size_owner("a", Duration::from_secs(10)));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("a".to_string())
        );
        // Re-claiming as the same owner is idempotent (stays true).
        assert!(session.claim_size_owner("a", Duration::from_secs(10)));

        // A different client cannot claim while the owner's heartbeat is fresh.
        assert!(!session.claim_size_owner("b", Duration::from_secs(10)));
        assert!(session.refresh_size_owner("a"));
        assert!(!session.refresh_size_owner("b"));

        // A stale heartbeat is stealable through the normal claim path.
        std::thread::sleep(Duration::from_millis(5));
        assert!(session.claim_size_owner("c", Duration::from_millis(1)));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("c".to_string())
        );

        // A claimant that observed a stale pair cannot overwrite a renewal
        // that landed before its compare-and-set branch executes.
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let observed = session
            .owner_snapshot_with_deadline(SIZE_OWNER_OPT, SIZE_OWNER_HB_OPT, &deadline)
            .expect("owner snapshot");
        assert!(session.refresh_size_owner("c"));
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert!(!session
            .replace_owner_pair_if_observed_with_deadline(
                SIZE_OWNER_OPT,
                SIZE_OWNER_HB_OPT,
                (&observed.0, &observed.1),
                "stale-claimer",
                next_owner_heartbeat(0),
                &deadline,
            )
            .expect("conditional owner replacement"));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("c".to_string())
        );

        // An explicit take-over steals even a fresh lock.
        assert!(session.steal_size_owner("d"));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("d".to_string())
        );

        let pane_size = || {
            let output = crate::tmux::tmux_command()
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    &format!("={}:^", guard.name()),
                    "#{pane_width} #{pane_height}",
                ])
                .output()
                .expect("tmux pane size");
            assert!(output.status.success());
            let fields: Vec<u16> = String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .map(|field| field.parse().expect("numeric pane dimension"))
                .collect();
            (fields[0], fields[1])
        };

        // One owner-pair snapshot precedes the chrome probe and queue-local
        // guard. Reading owner and heartbeat separately would add a fourth
        // fork, expose a torn pair, and reopen the takeover race.
        let _ = crate::tmux::fork_probe::take();
        {
            let _probe = crate::tmux::fork_probe::arm();
            assert!(session.resize_window_if_owner("d", 90, 30));
            assert_eq!(crate::tmux::fork_probe::take(), 3);
        }
        assert_eq!(pane_size(), (90, 30));
        assert!(!session.resize_window_if_owner("not-d", 91, 31));
        assert_eq!(pane_size(), (90, 30));

        // A verified owner whose authoritative resize fails must release the
        // lock before the caller demotes itself. Zero width deterministically
        // exercises the failure path without relying on tmux timing.
        assert!(!session.resize_window_if_owner("d", 0, 24));
        assert!(session.size_owner().is_none());
        assert!(session.steal_size_owner("d"));

        // A conditional release is one tmux command queue: a non-owner no-op
        // cannot race a later takeover between a read and separate unsets.
        let _ = crate::tmux::fork_probe::take();
        {
            let _probe = crate::tmux::fork_probe::arm();
            session.release_size_owner("not-d");
            assert_eq!(crate::tmux::fork_probe::take(), 1);
        }
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("d".to_string())
        );
        {
            let _probe = crate::tmux::fork_probe::arm();
            session.release_size_owner("d");
            assert_eq!(crate::tmux::fork_probe::take(), 1);
        }
        assert!(session.size_owner().is_none());

        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert!(session
            .resize_window_if_detached_without_active_owner_after_exists_with_deadline(
                91, 31, &deadline,
            )
            .is_some());
        assert_eq!(pane_size(), (91, 31));
        assert!(session.claim_size_owner("active", Duration::from_secs(10)));
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert!(session
            .resize_window_if_detached_without_active_owner_after_exists_with_deadline(
                92, 32, &deadline,
            )
            .is_none());
        assert_eq!(pane_size(), (91, 31));
        session.release_size_owner("active");

        // The resize must land on the FIRST window even when the session's
        // current window is a later one: preview capture, the chrome probe,
        // and the observed-size reconcile all read `:^`, so a bare-session
        // target (which tmux resolves to the current window) would resize the
        // wrong window and the reconcile would loop chasing a mismatch.
        let out = crate::tmux::tmux_command()
            .args(["new-window", "-t", guard.name(), "sleep 30"])
            .output()
            .expect("tmux new-window");
        assert!(out.status.success());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert!(session
            .resize_window_if_detached_without_active_owner_after_exists_with_deadline(
                93, 33, &deadline,
            )
            .is_some());
        assert_eq!(
            pane_size(),
            (93, 33),
            "the first window must be the resize target"
        );
        let out = crate::tmux::tmux_command()
            .args(["kill-window", "-t", &format!("{}:$", guard.name())])
            .output()
            .expect("tmux kill-window");
        assert!(out.status.success());

        // A partial owner write is unknown to passive readers, but a later
        // claimant must repair it rather than leaving the lock wedged forever.
        session.set_user_option(SIZE_OWNER_OPT, "partial");
        session.unset_user_option(SIZE_OWNER_HB_OPT);
        assert_eq!(session.has_active_size_owner(), None);
        assert!(session.claim_size_owner("recovered", Duration::from_secs(10)));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("recovered".to_string())
        );
        session.release_size_owner("recovered");

        // Format operands escape only tmux's actual separators. Prefixing a
        // literal brace or colon with '#' changes the operand on tmux 3.6+.
        let literal_owner = "owner{with:literal";
        assert!(session.claim_size_owner(literal_owner, Duration::from_secs(10)));
        assert!(session.refresh_size_owner(literal_owner));
        session.release_size_owner(literal_owner);
        assert!(session.size_owner().is_none());
    }
    /// A guarded resize that never got to run leaves the shared budget spent.
    /// Verification and cleanup must run on that same budget: on a fresh
    /// deadline they read back the unchanged heartbeat and release the lock.
    #[test]
    #[serial_test::serial]
    fn resize_window_if_owner_keeps_timeout_recovery_in_one_deadline() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (_guard, session) = owner_lock_session("aoe_test_owner_resize_deadline");
        assert!(session.steal_size_owner("owner"));

        // The owner snapshot and the chrome probe behind the guarded resize.
        const COMMANDS_BEFORE_RESIZE: i64 = 2;
        let deadline =
            crate::tmux::TmuxCommandDeadline::expiring_after_commands(COMMANDS_BEFORE_RESIZE);
        assert!(!session.resize_window_if_owner_with_deadline("owner", 91, 31, &deadline));
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("owner".to_string())
        );
    }

    #[test]
    #[serial_test::serial]
    fn resize_window_if_owner_retries_same_owner_heartbeat_until_deadline() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (guard, session) = owner_lock_session("aoe_test_owner_resize_heartbeat");
        assert!(session.steal_size_owner("owner"));

        // Every message the owner reads moves the heartbeat, so the queue-local
        // guard never matches and each attempt loses the race to the same owner.
        let hook = format!(
            "set-option -F -t {} @aoe_test_show_count '#{{e|+:#{{@aoe_test_show_count}},1}}' ; set-option -F -t {} {SIZE_OWNER_HB_OPT} '#{{e|+:#{{{SIZE_OWNER_HB_OPT}}},1}}'",
            guard.name(),
            guard.name(),
        );
        let out = crate::tmux::tmux_command()
            .args([
                "set-option",
                "-t",
                guard.name(),
                "@aoe_test_show_count",
                "0",
                ";",
                "set-hook",
                "-t",
                guard.name(),
                "after-display-message",
                &hook,
            ])
            .output()
            .expect("tmux heartbeat hook");
        assert!(out.status.success());

        // An attempt spends four tmux commands and displays three messages: the
        // guarded resize prints nothing while its condition fails. Budgeting two
        // attempts leaves the third attempt's owner read past the deadline.
        const COMMANDS_PER_ATTEMPT: i64 = 4;
        const MESSAGES_PER_ATTEMPT: u64 = 3;
        const ATTEMPTS: i64 = 2;
        let deadline = crate::tmux::TmuxCommandDeadline::expiring_after_commands(
            COMMANDS_PER_ATTEMPT * ATTEMPTS,
        );
        assert!(!session.resize_window_if_owner_with_deadline("owner", 91, 31, &deadline));

        let out = crate::tmux::tmux_command()
            .args([
                "set-hook",
                "-u",
                "-t",
                guard.name(),
                "after-display-message",
                ";",
                "show-options",
                "-v",
                "-t",
                guard.name(),
                "@aoe_test_show_count",
            ])
            .output()
            .expect("tmux heartbeat hook count");
        assert!(out.status.success());
        let show_count: u64 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("numeric hook count");
        assert_eq!(
            show_count,
            MESSAGES_PER_ATTEMPT * ATTEMPTS as u64,
            "retries did not run once per heartbeat race"
        );
        assert_eq!(
            session.size_owner().map(|(id, _)| id),
            Some("owner".to_string())
        );
    }

    #[test]
    #[serial_test::serial]
    fn vt_owner_lock_claims_rejects_and_releases_independently() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (guard, session) = owner_lock_session("aoe_test_vt_owner");

        // Same claim protocol as the size owner: vacant -> first claimer
        // wins, idempotent re-claim, fresh lock rejects others, stale lock
        // steals through the normal claim path.
        assert!(session.claim_vt_owner("pid-1", Duration::from_secs(10)));
        assert!(session.claim_vt_owner("pid-1", Duration::from_secs(10)));
        assert!(!session.claim_vt_owner("pid-2", Duration::from_secs(10)));
        assert_eq!(
            session.claim_vt_owner_with_deadline(
                "pid-2",
                Duration::from_secs(10),
                &crate::tmux::TmuxCommandDeadline::new()
            ),
            OwnerClaim::Held
        );
        assert!(session.refresh_vt_owner("pid-1"));
        assert!(!session.refresh_vt_owner("pid-2"));
        std::thread::sleep(Duration::from_millis(5));
        assert!(session.claim_vt_owner("pid-3", Duration::from_millis(1)));

        // The two locks are independent option pairs: holding the VT pipe
        // must not block a size claim or vice versa.
        assert!(session.claim_size_owner("sz", Duration::from_secs(10)));
        assert!(session.refresh_vt_owner("pid-3"));

        let pane_id = super::super::first_pane_id(guard.name()).expect("agent pane ID");
        let pane_is_piped = || {
            let output = crate::tmux::tmux_command()
                .args(["display-message", "-p", "-t", &pane_id, "#{pane_pipe}"])
                .output()
                .expect("tmux pane pipe state");
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "1"
        };
        // Without `pane_pipe_pid` release leaves the pipe to its forwarder's
        // EOF exit; close it by hand so the rest of the test starts clean.
        let pid_supported = crate::tmux::test_helpers::pane_pipe_pid_supported(&pane_id);
        let assert_pipe_closed_by_release = || {
            if pid_supported {
                assert!(!pane_is_piped());
            } else {
                let _ = crate::tmux::tmux_command()
                    .args(["pipe-pane", "-t", &pane_id])
                    .output();
            }
        };
        let pipe_temp = tempfile::tempdir().expect("pipe tempdir");
        let pipe_marker = pipe_temp.path().join("armed #$");
        let pipe_command = format!(
            "touch '{}' ; exec cat >/dev/null",
            pipe_marker.to_string_lossy()
        );

        let deadline = crate::tmux::TmuxCommandDeadline::new();
        assert!(session.arm_vt_pipe_if_owner_with_deadline(
            "pid-3",
            &pane_id,
            "-IO",
            &pipe_command,
            false,
            &deadline,
        ));
        assert!(pane_is_piped());
        for _ in 0..100 {
            if pipe_marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pipe_marker.exists(), "quoted pipe command must run intact");

        // Change focus before teardown: neither arm nor release may follow it.
        let split = crate::tmux::tmux_command()
            .args([
                "split-window",
                "-t",
                &pane_id,
                "-P",
                "-F",
                "#{pane_id}",
                "sleep 30",
            ])
            .output()
            .expect("split secondary pane");
        assert!(split.status.success());
        let secondary_id = String::from_utf8(split.stdout).unwrap().trim().to_string();
        assert_ne!(
            pane_id, secondary_id,
            "agent={pane_id}, active={secondary_id}"
        );
        assert!(pane_is_piped(), "agent={pane_id}, active={secondary_id}");
        // A replacement claimed the lease but has not armed yet. Closing the
        // old generation's pipe must leave the replacement's lease intact.
        session.set_user_option(VT_OWNER_OPT, "pid-4");
        session.set_user_option(VT_OWNER_HB_OPT, &now_ms().to_string());
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        session.release_vt_pipe_owner_with_deadline("pid-3", &pane_id, &deadline);
        assert!(session.refresh_vt_owner("pid-4"));
        assert_pipe_closed_by_release();

        // Once pid-4 arms, the stale pid-3 generation can neither re-arm nor
        // tear down the replacement's pipe or lease.
        assert!(session.arm_vt_pipe_if_owner_with_deadline(
            "pid-4",
            &pane_id,
            "-O",
            &pipe_command,
            true,
            &deadline,
        ));
        assert!(
            !session.arm_vt_pipe_if_owner_with_deadline(
                "pid-4",
                &pane_id,
                "-O",
                &pipe_command,
                true,
                &deadline,
            ),
            "an already piped pane must not be re-armed"
        );
        assert!(!session.arm_vt_pipe_if_owner_with_deadline(
            "pid-3",
            &pane_id,
            "-O",
            &pipe_command,
            false,
            &deadline,
        ));
        session.release_vt_pipe_owner_with_deadline("pid-3", &pane_id, &deadline);
        assert!(session.refresh_vt_owner("pid-4"));
        assert!(pane_is_piped());

        // A replacement that owns only the lease must release that lease
        // without tearing down the older generation's still-live pane pipe.
        session.set_user_option(VT_OWNER_OPT, "pid-5");
        session.set_user_option(VT_OWNER_HB_OPT, &now_ms().to_string());
        session.release_vt_owner_with_deadline("pid-5", &deadline);
        assert!(!session.refresh_vt_owner("pid-5"));
        assert!(pane_is_piped());

        session.release_vt_pipe_owner_with_deadline("pid-4", &pane_id, &deadline);
        assert!(!session.refresh_vt_owner("pid-4"));
        assert_pipe_closed_by_release();

        // A rejected guarded arm over a user's own pipe-pane must leave that
        // pipe open on release while still clearing the lease.
        let user_pipe = crate::tmux::tmux_command()
            .args(["pipe-pane", "-O", "-t", &pane_id, "cat >/dev/null"])
            .output()
            .expect("user pipe-pane");
        assert!(user_pipe.status.success());
        assert!(pane_is_piped());
        session.set_user_option(VT_OWNER_OPT, "pid-6");
        session.set_user_option(VT_OWNER_HB_OPT, &now_ms().to_string());
        assert!(!session.arm_vt_pipe_if_owner_with_deadline(
            "pid-6",
            &pane_id,
            "-O",
            &pipe_command,
            true,
            &deadline,
        ));
        session.release_vt_pipe_owner_with_deadline("pid-6", &pane_id, &deadline);
        assert!(!session.refresh_vt_owner("pid-6"));
        assert!(pane_is_piped(), "user's pipe-pane must survive release");
        session.release_size_owner("sz");
    }

    #[test]
    #[serial_test::serial]
    fn capture_pane_with_cursor_returns_content_and_cursor() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_cursor");
        let name = guard.name().to_string();
        // `printf` (no trailing newline, no shell prompt, no input echo) parks
        // the cursor deterministically just past the written text: "hello" is
        // 5 columns, so the cursor lands at (5, 0). `sleep` keeps the pane
        // alive across the capture; generous so a test thread starved by
        // parallel suite load can't outlive the pane before capturing.
        // Pin `pane-base-index 0` so the `^.{i}` indexed pane targets in the
        // layout probe resolve on hosts with `pane-base-index 1` set globally
        // (see #488, #2231). The single-pane `^` targets are base-index agnostic.
        let status = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "40",
                "-y",
                "10",
                "sh -c 'printf hello; sleep 60'",
                ";",
                "set-option",
                "-t",
                &name,
                "pane-base-index",
                "0",
            ])
            .status()
            .expect("tmux new-session");
        assert!(status.success());

        // Poll until the pane has painted; a fixed sleep is flaky under
        // parallel test load (the pane needs the shell to spawn and printf
        // to run before capture sees anything).
        let session = Session::from_name(&name);
        let mut painted = (String::new(), None);
        for _ in 0..50 {
            let (content, cursor) = session
                .capture_pane_with_cursor(5)
                .expect("capture with cursor");
            if content.contains("hello") {
                painted = (content, cursor);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let (content, cursor) = painted;

        // The capture content is the same text the plain path would return:
        // the cursor line must have been split off, not leak into the body.
        assert!(
            content.contains("hello"),
            "capture content should hold the written text, got: {content:?}"
        );
        let cursor = cursor.expect("a live session reports a cursor");
        assert!(cursor.visible, "default cursor is visible");
        assert_eq!(cursor.pane_height, 10, "pane was created 10 rows tall");
        assert_eq!(
            (cursor.x, cursor.y),
            (5, 0),
            "cursor parks just past 'hello'"
        );
    }

    #[test]
    #[serial_test::serial]
    fn observed_input_refuses_a_replacement_before_text_or_delayed_enter() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let guard = TmuxTestSession::new("aoe_test_native_input");
        let session = Session::from_name(guard.name());
        let command = r#"sh -c 'printf "reader-ready\n"; while IFS= read -r line; do printf "got:<%s>\n" "$line"; done'"#;
        session.create("/tmp", Some(command), "default")?;
        let pane = only_pane_id(guard.name());
        wait_for_text(&session, "reader-ready", "original reader", |s| {
            s.capture_pane(20)
        });
        let original = session.observe_input_pane(&pane)?;

        let target = pane.clone();
        crate::tmux::test_helpers::on_text_typed(&pane, move || {
            let output = crate::tmux::tmux_command()
                .args(["respawn-pane", "-k", "-t", &target, command])
                .output()
                .expect("respawn the checked pane before Enter");
            assert!(output.status.success(), "{:?}", output.stderr);
        });
        let mut accepted = false;
        let error =
            Session::send_keys_to_observed_pane(&original, "old-body", 0, || accepted = true)
                .expect_err("the replacement must not receive the delayed Enter");
        assert!(accepted, "the original pane accepted the body: {error:#}");
        assert!(
            format!("{error:#}").contains("aoe-input-refused"),
            "{error:#}"
        );

        wait_for_text(&session, "reader-ready", "replacement reader", |s| {
            s.capture_pane(20)
        });
        let replacement = session.observe_input_pane(&pane)?;
        assert_eq!(replacement.identity.pane_id, original.identity.pane_id);
        assert_ne!(replacement.identity.pane_pid, original.identity.pane_pid);

        let mut replayed = false;
        let error =
            Session::send_keys_to_observed_pane(&original, "stale\npaste", 0, || replayed = true)
                .expect_err("the stale paste must not reach the replacement");
        assert!(!replayed);
        assert!(error.to_string().contains("aoe-input-refused"), "{error:#}");
        Session::send_keys_to_observed_pane(&replacement, "-fresh ü;\"", 0, || {})?;
        wait_for_text(
            &session,
            "got:<-fresh ü;\">",
            "fresh input reached the replacement",
            |s| s.capture_pane(20),
        );
        let screen = session.capture_pane(20)?;
        assert!(!screen.contains("got:<>"), "{screen}");
        assert!(!screen.contains("old-body"), "{screen}");
        assert!(!screen.contains("stale"), "{screen}");
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn guarded_input_exits_copy_mode_without_broadcasting_to_synchronized_panes() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let guard = TmuxTestSession::new("aoe_test_native_input_modes");
        let session = Session::from_name(guard.name());
        let reader = r#"sh -c 'stty -echo; printf "reader-ready\n"; IFS= read -r line; printf "received:<%s>\n" "$line"; exec sleep 30'"#;
        session.create("/tmp", Some(reader), "default")?;
        let pane = only_pane_id(guard.name());
        let command = |args: &[&str]| -> Result<()> {
            let output = crate::tmux::tmux_command().args(args).output()?;
            anyhow::ensure!(output.status.success(), "{:?}", output.stderr);
            Ok(())
        };
        command(&["split-window", "-t", &pane, "-d", reader])?;
        wait_for_text(&session, "reader-ready", "raw reader", |s| {
            s.capture_pane(20)
        });
        let receipt = session.observe_input_pane(&pane)?;

        command(&["set-window-option", "-t", &pane, "synchronize-panes", "on"])?;
        assert!(
            Session::send_observed_input_bytes(&receipt, b"wrong-pane", || {})
                .unwrap_err()
                .is::<InputTargetChanged>()
        );
        command(&["set-window-option", "-t", &pane, "synchronize-panes", "off"])?;
        command(&["select-pane", "-d", "-t", &pane])?;
        assert!(InputPane::Observed(&receipt)
            .paste("disabled-paste")
            .unwrap_err()
            .is::<InputTargetChanged>());
        assert!(
            Session::send_observed_input_bytes(&receipt, b"disabled-key", || {})
                .unwrap_err()
                .is::<InputTargetChanged>()
        );
        command(&["select-pane", "-e", "-t", &pane])?;
        let hook = format!("set-window-option -t {pane} synchronize-panes on");
        command(&["copy-mode", "-t", &pane])?;
        let sid = &receipt.identity.session_id;
        command(&["set-hook", "-t", sid, "after-copy-mode", &hook])?;
        assert!(
            Session::send_observed_input_bytes(&receipt, b"hook-would-broadcast", || {})
                .unwrap_err()
                .is::<InputTargetChanged>()
        );
        command(&["set-hook", "-u", "-t", sid, "after-copy-mode"])?;
        command(&["set-window-option", "-t", &pane, "synchronize-panes", "off"])?;
        command(&["copy-mode", "-t", &pane])?;
        Session::send_observed_input_bytes(&receipt, b"fresh\r", || {})?;
        wait_for_text(&session, "received:<fresh>", "guarded receiver", |s| {
            s.capture_pane(20)
        });
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn guarded_input_uses_the_admitted_session_for_a_linked_pane() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let source = TmuxTestSession::new("aoe_test_native_link_source");
        let peer = TmuxTestSession::new("aoe_test_native_link_peer");
        let session = Session::from_name(source.name());
        let reader = r#"sh -c 'printf "reader-ready\n"; while IFS= read -r line; do printf "got:<%s>\n" "$line"; done'"#;
        session.create("/tmp", Some(reader), "default")?;
        Session::from_name(peer.name()).create("/tmp", Some("cat"), "default")?;
        let pane = only_pane_id(source.name());
        wait_for_text(&session, "reader-ready", "linked reader", |s| {
            s.capture_pane(20)
        });
        let original = session.observe_input_pane(&pane)?;
        let command = |args: &[&str]| -> Result<String> {
            let output = crate::tmux::tmux_command().args(args).output()?;
            anyhow::ensure!(output.status.success(), "{args:?}: {:?}", output.stderr);
            Ok(String::from_utf8(output.stdout)?)
        };
        Session::send_observed_input_body(&original, "linked body", true)?;
        command(&[
            "link-window",
            "-s",
            &format!("={}:", source.name()),
            "-t",
            &format!("={}:3", peer.name()),
        ])?;
        assert_eq!(session.observe_input_pane(&pane)?, original);
        Session::submit_observed_input(&original)?;
        wait_for_text(
            &session,
            "got:<linked body>",
            "delayed Enter in linked reader",
            |s| s.capture_pane(20),
        );
        command(&["kill-session", "-t", &format!("={}", source.name())])?;
        assert!(Session::send_observed_input_bytes(&original, b"stale", || {}).is_err());
        assert_eq!(
            command(&["display-message", "-p", "-t", &pane, "#{pane_id}"])?.trim(),
            pane
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn observed_input_rechecks_authorization_between_tmux_chunks() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let sink = dir.path().join("received");
        let guard = TmuxTestSession::new("aoe_test_native_chunk_authority");
        let session = Session::from_name(guard.name());
        session.create("/tmp", Some(&format!(
            "stty raw -echo; printf 'wire-ready'; head -c {} > {}; printf 'wire-done'; exec sleep 30",
            MAX_RAW_BYTES_PER_SEND + 1,
            crate::session::environment::shell_escape(&sink.to_string_lossy())
        )), "default")?;
        wait_for_text(&session, "wire-ready", "raw reader", |s| s.capture_pane(20));
        let receipt = session.observe_input_pane(&only_pane_id(guard.name()))?;
        let mut allowed = true;
        let error = Session::send_observed_input_bytes_while(
            &receipt,
            &[b'x'; MAX_RAW_BYTES_PER_SEND + 1],
            || {
                anyhow::ensure!(std::mem::take(&mut allowed), "lease revoked");
                Ok(())
            },
        )
        .expect_err("second chunk requires a fresh authorization check");
        assert_eq!(error.to_string(), "lease revoked");
        Session::send_observed_input_bytes(&receipt, b"!", || {})?;
        wait_for_text(&session, "wire-done", "raw reader completion", |s| {
            s.capture_pane(20)
        });
        let expected = [vec![b'x'; MAX_RAW_BYTES_PER_SEND], vec![b'!']].concat();
        assert_eq!(std::fs::read(sink)?, expected);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn receipt_paste_rechecks_authorization_after_loading_its_buffer() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let guard = TmuxTestSession::new("aoe_test_native_paste_authority");
        let session = Session::from_name(guard.name());
        let reader = r#"sh -c 'stty -echo; printf "reader-ready\n"; IFS= read -r line; printf "received:<%s>\n" "$line"; exec sleep 30'"#;
        session.create("/tmp", Some(reader), "default")?;
        wait_for_text(&session, "reader-ready", "paste reader", |s| {
            s.capture_pane(20)
        });
        let receipt = session.observe_input_pane(&only_pane_id(guard.name()))?;
        let input = InputPane::Observed(&receipt);
        let mut loaded = None;
        let error = input
            .paste_while("stale", || {
                let buffers = crate::tmux::tmux_command()
                    .args(["list-buffers", "-F", "#{buffer_name}|#{buffer_sample}"])
                    .output()?;
                anyhow::ensure!(buffers.status.success(), "list buffers failed");
                loaded = String::from_utf8(buffers.stdout)?
                    .lines()
                    .find_map(|line| line.strip_suffix("|stale"))
                    .map(str::to_owned);
                anyhow::ensure!(loaded.is_some(), "guard did not run after buffer loading");
                anyhow::bail!("lease revoked");
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "lease revoked");
        let discarded = crate::tmux::tmux_command()
            .args(["show-buffer", "-b", &loaded.expect("loaded buffer")])
            .output()?;
        assert!(
            !discarded.status.success(),
            "refused paste left its buffer behind"
        );
        input.paste("fresh")?;
        input.send_keys(&["Enter"])?;
        wait_for_text(
            &session,
            "received:<fresh>",
            "only the authorized paste arrived",
            |s| s.capture_pane(20),
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stalled_paste_load_times_out_without_attempting_the_effect() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let trace = directory.path().join("commands");
        let text = "x".repeat(1024 * 1024);
        let deadline =
            crate::tmux::TmuxCommandDeadline::with_timeout(std::time::Duration::from_secs(2));
        let error = InputPane::paste_with_buffer(&text, "test-buffer", &deadline, || {
            let mut command = std::process::Command::new("/bin/sh");
            command.args([
                "-c",
                "printf '%s\\n' \"$1\" >> \"$0\"; if [ \"$1\" = load-buffer ]; then exec sleep 4; fi",
            ]);
            command.arg(&trace);
            command
        }, |_| panic!("a failed load must not apply the paste"))
        .expect_err("a load that never consumes stdin must time out");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::TimedOut),
            "{error:#}",
        );
        assert_eq!(
            std::fs::read_to_string(trace)?,
            "load-buffer\ndelete-buffer\n"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn observed_input_delivers_long_bytes_and_alt_hash_exactly() -> Result<()> {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("received");
        let guard = TmuxTestSession::new("aoe_test_native_wire_input");
        let session = Session::from_name(guard.name());
        let command = format!(
            "stty raw -echo; printf 'wire-ready\\n'; head -c 4098 > {}; printf 'wire-done\\n'; exec sleep 30",
            crate::session::environment::shell_escape(&file.to_string_lossy())
        );
        session.create("/tmp", Some(&command), "default")?;
        let pane = only_pane_id(guard.name());
        wait_for_text(&session, "wire-ready", "raw reader", |s| s.capture_pane(20));
        let receipt = session.observe_input_pane(&pane)?;
        let payload = vec![b'x'; 4096];
        Session::send_observed_input_bytes(&receipt, &payload, || {})?;
        InputPane::Observed(&receipt).send_keys(&["M-#"])?;
        wait_for_text(&session, "wire-done", "raw reader completion", |s| {
            s.capture_pane(20)
        });
        let expected = [payload.as_slice(), b"\x1b#"].concat();
        assert!(
            std::fs::read(file)? == expected,
            "input changed across the guarded wire"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn send_key_tokens_appends_no_implicit_enter() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_tokens_no_enter");
        let name = guard.name().to_string();
        // A later suffix and Enter must complete the same first read.
        let status = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "40",
                "-y",
                "10",
                r#"sh -c 'read -r line; printf "got:<%s>" "$line"; sleep 60'"#,
                ";",
                "set-option",
                "-t",
                &name,
                "pane-base-index",
                "0",
            ])
            .status()
            .expect("tmux new-session");
        assert!(status.success());
        // The global session-existence cache has a short TTL and can be
        // refreshed by unrelated concurrent tests between session creation
        // and this check; inject directly so `exists()` can't false-negative.
        crate::tmux::test_inject_session_into_cache(&name);

        let session = Session::from_name(&name);
        session
            .send_key_tokens(&[crate::agents::KeyToken::Literal("hi")])
            .expect("send_key_tokens");

        let pane = only_pane_id(&name);
        for args in [
            vec!["send-keys", "-t", &pane, "-l", "--", "-tail"],
            vec!["send-keys", "-t", &pane, "Enter"],
        ] {
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .expect("complete input line")
                .success());
        }
        wait_for_text(
            &session,
            "got:<hi-tail>",
            "one complete input line",
            |session| session.capture_pane(20),
        );
    }

    #[test]
    #[serial_test::serial]
    fn send_key_tokens_sends_exact_sequence_in_order() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_tokens_sequence");
        let name = guard.name().to_string();
        let status = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "40",
                "-y",
                "10",
                "sh -c 'read -r line; printf \"got:%s\" \"$line\"; sleep 60'",
                ";",
                "set-option",
                "-t",
                &name,
                "pane-base-index",
                "0",
            ])
            .status()
            .expect("tmux new-session");
        assert!(status.success());
        // See the comment in send_key_tokens_appends_no_implicit_enter above:
        // avoid a race against the global session-existence cache's TTL.
        crate::tmux::test_inject_session_into_cache(&name);

        let session = Session::from_name(&name);
        session
            .send_key_tokens(&[
                crate::agents::KeyToken::Literal("hi"),
                crate::agents::KeyToken::Named("Enter"),
            ])
            .expect("send_key_tokens");

        let mut content = String::new();
        for _ in 0..50 {
            content = session.capture_pane(20).expect("capture_pane");
            if content.contains("got:hi") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            content.contains("got:hi"),
            "literal text followed by a named Enter token should submit the line, got: {content:?}"
        );
    }

    /// #3265: tmux silently falls back to its server's `$HOME` when `-c`
    /// points at a directory that doesn't exist, landing a fresh/restarted
    /// pane in the daemon's launch directory instead of the session's
    /// `project_path`. `create_with_size_env` must refuse to spawn rather
    /// than let that happen invisibly.
    #[test]
    #[serial_test::serial]
    fn test_create_with_size_env_rejects_missing_working_dir() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_missing_dir");
        let session = super::Session::from_name(guard.name());
        let tmp = tempfile::TempDir::new().unwrap();
        let missing_dir = tmp.path().join("does-not-exist");
        let result = session.create_with_size(
            missing_dir.to_str().unwrap(),
            Some("sleep 5"),
            None,
            "default",
        );

        assert!(
            result.is_err(),
            "create_with_size_env must reject a missing working directory instead of \
             silently falling back to tmux's own $HOME"
        );
        assert!(
            !session.exists(),
            "no tmux session should have been created"
        );
    }
    #[test]
    fn expired_deadline_stops_vt_owner_commands_immediately() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let deadline = crate::tmux::TmuxCommandDeadline::with_timeout(Duration::ZERO);
        let before = crate::tmux::TMUX_COMMAND_EXECUTIONS.with(std::cell::Cell::get);
        let session = Session::from_name("aoe_test_expired_owner");
        assert_eq!(
            session.claim_vt_owner_with_deadline("owner", Duration::from_secs(10), &deadline),
            OwnerClaim::Error
        );
        session.release_vt_owner_with_deadline("owner", &deadline);
        session.release_vt_pipe_owner_with_deadline("owner", "%1", &deadline);
        assert_eq!(
            crate::tmux::TMUX_COMMAND_EXECUTIONS.with(std::cell::Cell::get),
            before,
            "expired owner operations must not attempt a subprocess"
        );
    }

    /// #3071: is_attached gates the TUI's passive preview resize, so it has
    /// to be right in both directions. The detached half is the cheap one; the
    /// attached half needs a real tmux client, which the sibling test below
    /// gets by running one inside a second tmux session.
    #[test]
    #[serial_test::serial]
    fn test_is_attached_false_for_detached_session() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_attached");
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                guard.name(),
                "-x",
                "80",
                "-y",
                "24",
                "sleep 30",
            ])
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());

        let session = Session::from_name(guard.name());
        assert_eq!(
            session.is_attached(),
            Some(false),
            "Detached session should report is_attached() == false",
        );
    }

    /// The attached half of the #3071 guard. A `-d` session can host a real
    /// tmux client without a controlling terminal: give a second session a
    /// command that unsets `$TMUX` and attaches to the first, and the first
    /// session's `session_attached` count goes to 1. Without this the detached
    /// test alone would pass against a hard-coded `false`, which is the exact
    /// inversion that reintroduces the bug.
    #[test]
    #[serial_test::serial]
    fn test_is_attached_true_with_live_client() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let target = TmuxTestSession::new("aoe_test_attached_target");
        let created = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                target.name(),
                "-x",
                "80",
                "-y",
                "24",
                "sleep 30",
            ])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());

        // Rebuild this build's tmux argv (program plus any `-S`/`-L` socket
        // flags) so the nested client lands on the same server the test
        // isolates onto, and force a usable TERM: the server's base env can
        // carry `dumb` in CI, which tmux refuses to attach with.
        let probe = crate::tmux::tmux_command();
        let mut argv = vec![probe.get_program().to_string_lossy().into_owned()];
        argv.extend(probe.get_args().map(|a| a.to_string_lossy().into_owned()));
        let attach_cmd = format!(
            "unset TMUX; TERM=xterm-256color exec {} attach-session -t {}",
            argv.join(" "),
            target.name()
        );

        let client = TmuxTestSession::new("aoe_test_attached_client");
        let spawned = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                client.name(),
                "-x",
                "100",
                "-y",
                "40",
                &attach_cmd,
            ])
            .output()
            .expect("tmux new-session (client)");
        assert!(spawned.status.success());

        let session = Session::from_name(target.name());
        let mut attached = false;
        for _ in 0..40 {
            if session.is_attached() == Some(true) {
                attached = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            attached,
            "a session with a live tmux client must report is_attached() == true"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_is_pane_dead_on_running_session() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_alive");
        let session_name = guard.name().to_string();

        // Create a session with a long-running command
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session_name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep 30",
                ";",
                "set-option",
                "-p",
                "-t",
                &session_name,
                "remain-on-exit",
                "on",
            ])
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());
        wait_for_pane_command(&only_pane_id(&session_name), "sleep");

        // Pane should NOT be dead (sleep is still running)
        let pane_dead = crate::tmux::tmux_command()
            .args(["display-message", "-t", &session_name, "-p", "#{pane_dead}"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        assert!(!pane_dead, "Pane should be alive while command is running");

        // The distinction the session-id poller depends on: tmux
        // answers a `display-message` against a session it cannot find with
        // exit 0 and an empty stdout, so "alive" and "no such session" are
        // only separable by whether the format expanded at all. `is_pane_dead`
        // keeps folding a missing session into `false` for the callers that
        // gate on `exists()` first.
        use crate::tmux::utils::{is_pane_dead, probe_pane, PaneProbe};
        assert_eq!(probe_pane(&session_name), PaneProbe::Alive);
        let absent = format!("{session_name}_absent");
        assert_eq!(probe_pane(&absent), PaneProbe::Missing);
        assert!(
            !is_pane_dead(&absent),
            "a missing session is not a dead pane"
        );
    }

    /// Regression test for #435: with multiple tmux windows, pane health
    /// checks must target the first window's pane explicitly so that a dead
    /// pane in a second window does not cause the agent pane to be killed.
    ///
    /// The dead pane has to outlive its process for the active window to stay
    /// the wrong answer. `remain-on-exit` is a window/pane option, so it is
    /// set on the second window's pane while that pane still blocks on a
    /// release file, rather than raced against a command that exits at once.
    #[test]
    #[serial_test::serial]
    fn test_is_pane_dead_targets_window_zero_with_multiple_windows() {
        use crate::tmux::test_helpers::pane_field;

        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_multiwin");
        let session_name = guard.name().to_string();

        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &session_name,
            "-x",
            "80",
            "-y",
            "24",
            "sleep 30",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        append_remain_on_exit_args(&mut args, &session_name);
        append_pane_base_index_args(&mut args, &session_name);
        let output = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());
        let first_pane = only_pane_id(&session_name);

        rebase_first_window_to_index_one(&session_name);

        // Install remain-on-exit before releasing the active second pane.
        let temp = tempfile::tempdir().unwrap();
        let release = temp.path().join("release");
        let output = crate::tmux::tmux_command()
            .args([
                "new-window",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &session_name,
                &format!("until [ -e '{}' ]; do sleep 0.02; done", release.display()),
                ";",
                "set-option",
                "-p",
                "-t",
                &session_name,
                "remain-on-exit",
                "on",
            ])
            .output()
            .expect("tmux new-window");
        assert!(output.status.success());
        let second_pane = String::from_utf8(output.stdout).unwrap().trim().to_string();
        assert!(
            second_pane.starts_with('%'),
            "expected a pane id from new-window -P, got {second_pane:?}"
        );
        std::fs::write(&release, b"go").unwrap();
        wait_for_pane_dead(&second_pane);
        assert_eq!(pane_field(&first_pane, "#{pane_dead}"), "0");
        assert_eq!(pane_field(&session_name, "#{pane_id}"), second_pane);

        // The agent pane (first window) is still alive, so is_pane_dead should
        // return false even though the second window's pane has exited. With
        // no window 0 a `:0.0` target resolves to the active window, which is
        // that dead second window.
        assert!(
            !is_pane_dead(&session_name),
            "is_pane_dead should check the first window's pane, not the active window"
        );
    }

    /// Regression test: capture_pane must target the first window's pane
    /// regardless of which window is currently active, and regardless of
    /// the user's tmux base-index setting.
    ///
    /// The pane prints a marker before exec'ing `sleep`, so the capture has
    /// something to assert on: `capture_pane` swallows a failed tmux call into
    /// `Ok(String::new())`, and the `:0.0` regression this guards is exactly
    /// that silent empty read (#3368).
    #[test]
    #[serial_test::serial]
    fn test_capture_pane_targets_first_window_with_multiple_windows() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_capture_multiwin");
        let session_name = guard.name().to_string();

        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &session_name,
            "-x",
            "80",
            "-y",
            "24",
            "sh -c 'echo AOE_FIRST_WINDOW; exec sleep 30'",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        append_pane_base_index_args(&mut args, &session_name);
        let output = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());
        let agent_pane = only_pane_id(&session_name);

        rebase_first_window_to_index_one(&session_name);

        // Open a second window running a shell, and make it the active window
        let output = crate::tmux::tmux_command()
            .args(["new-window", "-t", &session_name, "sh"])
            .output()
            .expect("tmux new-window");
        assert!(output.status.success());

        wait_for_pane_command(&agent_pane, "sleep");

        let session = Session {
            name: session_name.clone(),
        };

        // With no window 0, a `:0.0` target resolves to the active window --
        // the shell opened above -- so `capture_pane` reads the wrong pane or,
        // when tmux does reject the target, returns `Ok("")`. Asserting the
        // first window's own marker rejects both.
        let content = session
            .capture_pane(10)
            .expect("capture_pane should not return an error for a valid session");
        assert!(
            content.contains("AOE_FIRST_WINDOW"),
            "capture_pane must read the first window's pane: {content:?}"
        );
        let plain = session.capture_plain(10).expect("plain capture");
        assert!(
            plain.contains("AOE_FIRST_WINDOW"),
            "plain capture must target the first window: {plain:?}"
        );

        // The command in the first window is 'sleep', not a shell.
        // is_pane_running_shell must return false even though the active
        // window is running sh. With a :0.0 target and base-index 1 this
        // would return false for the wrong reason (silent failure), but with
        // ^ it correctly reads the first window's pane_current_command.
        assert!(
            !session.is_pane_running_shell(),
            "is_pane_running_shell should check first window (sleep), not active window (sh)"
        );
    }

    /// An unsplit window must composite to exactly what the single-pane
    /// preview capture (`capture_pane_with_cursor`, the other `-N` transport)
    /// returns, so the overwhelmingly common case is provably unchanged.
    #[test]
    #[serial_test::serial]
    fn composited_capture_matches_capture_pane_when_unsplit() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_single");
        let session = start_composite_session(guard.name(), 80, 24, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");

        let plain = session
            .capture_pane_with_cursor(10)
            .expect("capture_pane_with_cursor")
            .0;
        let composited = session
            .capture_window_composited(10)
            .expect("capture_window_composited");
        assert!(plain.contains("ALPHA"), "control capture empty: {plain:?}");
        assert_eq!(
            composited, plain,
            "an unsplit window must pass the pane bytes through untouched"
        );
    }

    /// The point of the feature: a pane the user split off by hand shows up in
    /// the preview instead of being invisible.
    #[test]
    #[serial_test::serial]
    fn composited_capture_includes_a_split_off_pane() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_split");
        let session = start_composite_session(guard.name(), 80, 24, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");
        // `C-b %`: a second pane beside the first. The split makes the new
        // pane active, so select the first pane back: `capture_pane` reads
        // the window's active pane (`^`), and the control below asserts ALPHA.
        split_composite_session(&session, "sh -c 'echo BRAVO; sleep 30'");
        let first_id = session
            .all_pane_ids(2, &crate::tmux::TmuxCommandDeadline::new())
            .remove(0);
        crate::tmux::tmux_command()
            .args(["select-pane", "-t", &first_id])
            .status()
            .expect("select first pane");
        wait_for_composite_text(&session, "BRAVO");

        let plain = session.capture_pane(10).expect("capture_pane");
        let composited = session
            .capture_window_composited(10)
            .expect("capture_window_composited");

        // The old behaviour: pane 0 only, split pane invisible.
        assert!(plain.contains("ALPHA"));
        assert!(
            !plain.contains("BRAVO"),
            "control: capture_pane should not see the split pane"
        );
        // The new behaviour: both panes, side by side on the same rows.
        assert!(
            composited.contains("ALPHA") && composited.contains("BRAVO"),
            "composite missed a pane:\n{composited}"
        );
        let seam_row = composited
            .lines()
            .find(|l| l.contains("ALPHA"))
            .expect("row with ALPHA");
        assert!(
            seam_row.contains("BRAVO"),
            "panes should share a row, not stack:\n{seam_row:?}"
        );
    }

    /// Pane 0's rectangle as tmux reports it, `(left, top, width, height)`.
    /// Addressed by `#{pane_id}` in index order: `^` follows focus and
    /// `.0` is base-index sensitive.
    fn pane0_tmux_geometry(session: &Session) -> (u16, u16, u16, u16) {
        let first = session
            .all_pane_ids(1, &crate::tmux::TmuxCommandDeadline::new())
            .into_iter()
            .next()
            .expect("agent pane ID");
        let out = crate::tmux::tmux_command()
            .args([
                "display-message",
                "-p",
                "-t",
                &first,
                "-F",
                "#{pane_left} #{pane_top} #{pane_width} #{pane_height}",
            ])
            .output()
            .expect("display-message");
        assert!(out.status.success(), "display-message failed");
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.split_whitespace();
        let left = fields.next().expect("pane_left").parse().expect("u16");
        let top = fields.next().expect("pane_top").parse().expect("u16");
        let width = fields.next().expect("pane_width").parse().expect("u16");
        let height = fields.next().expect("pane_height").parse().expect("u16");
        (left, top, width, height)
    }

    /// A top border row shifts pane 0 down. Across horizontal, vertical, and
    /// stacked splits, verify that the carried rectangle matches tmux and the
    /// composite paints the cursor row at `cursor.y + top`; the untranslated
    /// row assertion keeps the test non-vacuous.
    #[test]
    #[serial_test::serial]
    fn composited_cursor_and_pane0_origin_track_pane_border_offset() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        // Each layout's second-pane splits; the pane parks its cursor right
        // after `MARKER` on its row 0 (`printf` emits no newline).
        let layouts: [(&str, &[&[&str]]); 3] = [
            ("aoe_test_cursor_h", &[&["split-window", "-h"]]),
            ("aoe_test_cursor_v", &[&["split-window", "-v"]]),
            (
                "aoe_test_cursor_stack",
                &[&["split-window", "-v"], &["split-window", "-v"]],
            ),
        ];
        // Killing the only session makes the server exit, racing the next
        // new-session; hold every guard until the test ends.
        let mut guards = Vec::new();
        for (name, splits) in layouts {
            let guard = TmuxTestSession::new(name);
            let session =
                start_composite_session(guard.name(), 80, 24, "sh -c 'printf MARKER; sleep 60'");
            guards.push(guard);
            for args in splits {
                let status = crate::tmux::tmux_command()
                    .args(args.iter().copied().chain(["-t", session.name.as_str()]))
                    .status()
                    .expect("tmux split-window");
                assert!(status.success(), "{name}: split failed");
            }
            let status = crate::tmux::tmux_command()
                .args([
                    "set-option",
                    "-w",
                    "-t",
                    &session.name,
                    "pane-border-status",
                    "top",
                ])
                .status()
                .expect("tmux set-option");
            assert!(status.success(), "{name}: set-option failed");
            wait_for_composite_text(&session, "MARKER");

            let (content, cursor) = session
                .capture_window_composited_with_cursor(20)
                .expect("capture_window_composited_with_cursor");
            let cursor = cursor.unwrap_or_else(|| panic!("{name}: composited cursor missing"));
            let rect = cursor
                .composite_pane0
                .unwrap_or_else(|| panic!("{name}: composite_pane0 missing"));
            assert_eq!(
                (rect.left, rect.top, rect.width, rect.height),
                pane0_tmux_geometry(&session),
                "{name}: carried rectangle must match tmux"
            );
            assert_eq!(rect.top, 1, "{name}: border status must shift pane 0");

            // The untranslated index (cursor.y alone) must NOT land on the
            // marker row, or the assertion below proves nothing.
            let lines: Vec<&str> = content.lines().collect();
            assert!(
                !lines[cursor.y as usize].contains("MARKER"),
                "{name}: marker unexpectedly at untranslated row {}",
                cursor.y
            );
            let painted = lines
                .get(cursor.y as usize + rect.top as usize)
                .unwrap_or_else(|| panic!("{name}: translated row out of range"));
            assert!(
                painted.contains("MARKER"),
                "{name}: cursor row {} painted {:?}, expected MARKER at +{}",
                cursor.y,
                painted,
                rect.top
            );
        }
    }

    /// A full-screen TUI (opencode's dimmed modal backdrop, its empty home
    /// screen) paints its background as full-width runs of bg-styled spaces.
    /// `capture-pane` trims trailing spaces by default, styled or not, while
    /// the VT path keeps styled trailing blanks as content (`row_last_col`).
    /// The preview alternates between the two sources, so a fill dropped by
    /// one and kept by the other flickers at the idle-poll cadence (#3336).
    /// Every preview-feeding capture must therefore preserve the fill.
    #[test]
    #[serial_test::serial]
    fn preview_captures_preserve_trailing_bg_fill() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_bg_fill");
        // Row 0: a 40-column run of bg-styled spaces, opencode's backdrop
        // pattern. Row 1: text so the wait helper has a needle that survives
        // the trim either way.
        let session = start_composite_session(
            guard.name(),
            40,
            8,
            "sh -c 'printf \"\\033[44m%40s\\033[0m\\nALPHA\\n\" \"\"; sleep 30'",
        );
        wait_for_pane_text(&session, "ALPHA");

        let fill = format!("\u{1b}[44m{}", " ".repeat(40));
        let (with_cursor, _) = session
            .capture_pane_with_cursor(10)
            .expect("capture_pane_with_cursor");
        assert!(
            with_cursor.contains(fill.as_str()),
            "capture_pane_with_cursor dropped the styled fill:\n{with_cursor:?}"
        );

        let composited = session
            .capture_window_composited(10)
            .expect("capture_window_composited");
        assert!(
            composited.contains(fill.as_str()),
            "capture_window_composited dropped the styled fill:\n{composited:?}"
        );

        let layout = session.capture_window_layout(1).expect("layout");
        let rows = layout.panes[0].rows.join("\n");
        assert!(
            rows.contains(fill.as_str()),
            "capture_window_layout dropped the styled fill:\n{rows:?}"
        );
    }

    /// Zoom keeps content, cursor and input on the agent pane.
    #[test]
    #[serial_test::serial]
    fn a_zoomed_pane_falls_back_to_the_plain_capture() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_zoom");
        let session = start_composite_session(guard.name(), 40, 8, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");
        split_composite_session(&session, "sh -c 'echo BRAVO; sleep 30'");
        wait_for_composite_text(&session, "BRAVO");

        // Control: unzoomed, both panes, and one line per window row.
        let unzoomed = session
            .capture_window_composited(10)
            .expect("composite unzoomed");
        assert!(
            unzoomed.contains("ALPHA") && unzoomed.contains("BRAVO"),
            "control: split should composite both panes:\n{unzoomed}"
        );

        let zoom_target = session
            .all_pane_ids(2, &crate::tmux::TmuxCommandDeadline::new())
            .into_iter()
            .nth(1)
            .expect("second pane id");
        let zoom = crate::tmux::tmux_command()
            .args(["resize-pane", "-Z", "-t", &zoom_target])
            .status()
            .expect("tmux resize-pane -Z");
        assert!(zoom.success(), "zoom must land or this tests nothing");
        assert_eq!(
            String::from_utf8_lossy(
                &crate::tmux::tmux_command()
                    .args([
                        "display-message",
                        "-p",
                        "-t",
                        &format!("{}:^", session.name),
                        "-F",
                        "#{window_zoomed_flag}",
                    ])
                    .output()
                    .expect("zoom probe")
                    .stdout
            )
            .trim(),
            "1",
            "tmux did not report the window as zoomed"
        );

        let zoomed = session
            .capture_window_composited(10)
            .expect("composite zoomed");
        assert!(
            !zoomed.contains('─') && !zoomed.contains('│'),
            "zoomed frame painted border fill over the window:\n{zoomed}"
        );
        assert!(zoomed.contains("ALPHA") && !zoomed.contains("BRAVO"));
        let agent = super::super::utils::first_pane_id_with_deadline(
            &session.name,
            &crate::tmux::TmuxCommandDeadline::new(),
        )
        .expect("agent pane");
        let tty = crate::tmux::tmux_command()
            .args(["display-message", "-p", "-t", &agent, "#{pane_tty}"])
            .output()
            .unwrap();
        assert_eq!(
            session.pane_tty().unwrap(),
            String::from_utf8_lossy(&tty.stdout).trim()
        );
        assert_eq!(
            session.capture_window_composited_with_cursor(10).unwrap().1,
            session.capture_pane_with_cursor(10).unwrap().1
        );
        assert!(crate::tmux::tmux_command()
            .args(["set-window-option", "-t", &agent, "pane-base-index", "1"])
            .status()
            .unwrap()
            .success());
        assert_eq!(
            session.pane_tty().unwrap(),
            String::from_utf8_lossy(&tty.stdout).trim()
        );

        // Unzooming restores the composite rather than latching the fallback.
        assert!(crate::tmux::tmux_command()
            .args(["resize-pane", "-Z", "-t", &zoom_target])
            .status()
            .expect("tmux unzoom")
            .success());
        let restored = session
            .capture_window_composited(10)
            .expect("composite after unzoom");
        assert!(
            restored.contains("ALPHA") && restored.contains("BRAVO"),
            "unzoom did not restore the composite:\n{restored}"
        );
    }

    /// A composited capture must carry one line per window row. It is handed to
    /// the preview cache like a `capture-pane` result and the cursor is rebased
    /// onto `window_height`, so a row lost off the bottom paints the cursor one
    /// row too high. A stacked split with an idle shell underneath is the case
    /// that produced it: the bottom row is blank, and joining rows rather than
    /// terminating them let the renderer drop it.
    #[test]
    #[serial_test::serial]
    fn a_stacked_split_composites_one_line_per_window_row() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_rows");
        let session = start_composite_session(guard.name(), 30, 10, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");
        // `C-b "`: stacked, so the bottom pane's last row is blank.
        let split = crate::tmux::tmux_command()
            .args([
                "split-window",
                "-v",
                "-t",
                &session.name,
                "sh -c 'sleep 30'",
            ])
            .status()
            .expect("tmux split-window -v");
        assert!(split.success(), "failed to split {}", session.name);
        refresh_session_cache();
        wait_for_composite_text(&session, "ALPHA");

        let composited = session.capture_window_composited(10).expect("composite");
        assert_eq!(
            composited.lines().count(),
            10,
            "composite must be window_height lines:\n{composited}"
        );
    }

    /// The live path caches a layout and re-renders only pane 0 from its VT
    /// grid, so the layout must come back with pane 0 first and with
    /// rectangles that tile the real window. This split sets no
    /// border-status option, so pane 0 additionally sits at the window
    /// origin here.
    #[test]
    #[serial_test::serial]
    fn captured_layout_puts_pane_zero_first_at_the_origin() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_layout_order");
        let session = start_composite_session(guard.name(), 80, 24, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");
        split_composite_session(&session, "sh -c 'echo BRAVO; sleep 30'");
        wait_for_composite_text(&session, "BRAVO");
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let ids = session.all_pane_ids(2, &deadline);
        let agent_id = &ids[0];
        let secondary_id = &ids[1];
        // Nonzero indices in the agent window and a different active window
        // with a lower pane index must not change the canonical first pane.
        let output = crate::tmux::tmux_command()
            .args([
                "set-option",
                "-w",
                "-t",
                agent_id,
                "pane-base-index",
                "7",
                ";",
                "move-window",
                "-s",
                agent_id,
                "-t",
                &format!("={}:5", session.name),
                ";",
                "select-pane",
                "-t",
                secondary_id,
                ";",
                "new-window",
                "-t",
                &format!("={}:9", session.name),
                "sleep 30",
            ])
            .output()
            .expect("rebase and select another window");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            crate::tmux::first_pane_id(&session.name).as_deref(),
            Some(agent_id.as_str()),
            "agent={agent_id}, secondary={secondary_id}"
        );
        let layout = session
            .capture_window_layout(10)
            .expect("layout for a split window");
        assert_eq!(layout.panes.len(), 2);
        assert_eq!(
            layout.first_pane_id(),
            Some(agent_id.as_str()),
            "agent={agent_id}, secondary={secondary_id}, captured={:?}",
            layout.first_pane_id()
        );
        assert_eq!(layout.panes[1].id, *secondary_id);
        let (fallback, _) = session
            .capture_pane_with_cursor(24)
            .expect("agent capture fallback");
        assert!(
            fallback.contains("ALPHA") && !fallback.contains("BRAVO"),
            "agent={agent_id}, secondary={secondary_id}, fallback={fallback:?}"
        );
        assert_eq!(layout.window_width, 80);
        let first = layout.first_pane().expect("first pane");
        assert_eq!(
            (first.left, first.top),
            (0, 0),
            "pane 0 must sit at the origin in this split; a border-status row would shift it"
        );
        // Pane 0 is the agent's, even though pane 1 is the active one.
        assert!(
            layout.panes[0].rows.iter().any(|r| r.contains("ALPHA")),
            "pane 0 rows: {:?}",
            layout.panes[0].rows
        );
        assert!(layout.panes[1].rows.iter().any(|r| r.contains("BRAVO")));
        // Every row is padded to its own pane's width, which is what lets the
        // compositor concatenate them.
        for (i, pane) in layout.panes.iter().enumerate() {
            for row in &pane.rows {
                assert_eq!(
                    crate::tmux::utils::strip_ansi(row).chars().count(),
                    pane.geom.width as usize,
                    "pane {i} row not padded to {}: {row:?}",
                    pane.geom.width
                );
            }
        }
    }

    /// A composited capture must return the pane's cursor, and on an unsplit
    /// window it must return the same bytes and cursor mode flags the plain
    /// cursor-bearing capture does.
    ///
    /// The cursor matters because this is live-send's transport whenever no VT
    /// channel is available: without it a split preview loses both its painted
    /// cursor and the alternate-screen / mouse flags the wheel forward reads.
    #[test]
    #[serial_test::serial]
    fn composited_capture_carries_the_pane_cursor() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_cursor");
        let session = start_composite_session(guard.name(), 80, 24, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");

        let (content, cursor) = session
            .capture_window_composited_with_cursor(20)
            .expect("composited capture");
        let plain = session
            .capture_pane_with_cursor(20)
            .expect("capture_pane_with_cursor")
            .0;
        assert_eq!(
            content, plain,
            "unsplit window must still pass pane bytes through untouched"
        );
        assert!(
            content.contains("ALPHA"),
            "first captured row went missing: {content:?}"
        );
        let cursor = cursor.expect("a cursor for a live pane");
        assert_eq!(cursor.pane_width, 80, "cursor carries the pane geometry");
        assert!(
            cursor.position_reliable,
            "an unchanged single-pane capture must keep its cursor"
        );

        // Now split, and the cursor must be rebased onto the window so the
        // renderer's `pane_height` anchoring still lines up with the composite.
        split_composite_session(&session, "sh -c 'echo BRAVO; sleep 30'");
        wait_for_composite_text(&session, "BRAVO");

        let (content, cursor) = session
            .capture_window_composited_with_cursor(20)
            .expect("composited capture");
        assert!(content.contains("ALPHA") && content.contains("BRAVO"));
        let cursor = cursor.expect("a cursor for the split window");
        assert_eq!(
            cursor.pane_width, 80,
            "rebased onto the window, not pane 0 (which is now ~39 wide)"
        );
        assert_eq!(
            cursor.history_size, 0,
            "a composite has no scrollback to advertise"
        );
        assert!(
            cursor.position_reliable,
            "visible-only composite cannot have drifted"
        );
    }

    /// The two composite transports must agree byte for byte on a static
    /// window.
    ///
    /// The live path renders a cached layout with pane 0 swapped for its VT
    /// grid rows, while the passive fallback re-forks every pane. Any
    /// divergence in shape between them shows up as the preview flickering
    /// between two renderings as one path takes over from the other, which is
    /// exactly the bug that shipped when the fallback still captured pane 0
    /// alone: the split was visible for one frame after each keystroke and
    /// vanished during idle.
    #[test]
    #[serial_test::serial]
    fn both_composite_transports_agree_on_a_static_window() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_composite_agree");
        let session = start_composite_session(guard.name(), 80, 24, "sh -c 'echo ALPHA; sleep 30'");
        wait_for_pane_text(&session, "ALPHA");
        split_composite_session(&session, "sh -c 'echo BRAVO; sleep 30'");
        wait_for_composite_text(&session, "BRAVO");

        // Passive fallback: one fork per pane, composited on the spot.
        let fallback = session
            .capture_window_composited(24)
            .expect("capture_window_composited");
        let layout = session.capture_window_layout(2).expect("layout");
        // Live path, minus the grid: swapping pane 0's own captured rows back
        // in must be a no-op, which is what makes the swap safe to do with
        // fresher rows every frame.
        let swapped =
            layout.composite_with_first_pane_rows(&layout.panes[0].id, &layout.panes[0].rows);

        assert_eq!(
            fallback,
            layout.composite(),
            "fork-per-frame and cached-layout renderings diverged"
        );
        assert_eq!(
            fallback, swapped,
            "swapping pane 0's rows for identical rows changed the frame"
        );
    }

    /// #5850: a tmux client without a UTF-8 locale prints every byte outside printable ASCII
    /// as `_`. The locale reaches only a child test process, never this one's environment.
    #[test]
    #[serial_test::serial]
    fn pane_queries_read_intact_without_a_utf8_locale() {
        const CHILD: &str = "AOE_TEST_PANE_QUERY_LOCALE_CHILD";
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tmux::session::tests::pane_queries_read_intact_without_a_utf8_locale",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("LANG", "C")
                .env("LC_ALL", "C")
                .env("LC_CTYPE", "C")
                // tmux treats a set TMUX as UTF-8 before it reads the locale.
                .env_remove("TMUX")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_pane_query_locale");
        let session_name = guard.name().to_string();
        let mut args: Vec<String> = ["new-session", "-d", "-s", &session_name, "sleep 30"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        append_pane_base_index_args(&mut args, &session_name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .status()
            .expect("tmux new-session")
            .success());
        let pane = only_pane_id(&session_name);
        wait_for_pane_command(&pane, "sleep");
        let title = "π ⠋ working";
        assert!(crate::tmux::tmux_query_command()
            .args(["select-pane", "-t", &pane, "-T", title])
            .status()
            .expect("set pane title")
            .success());
        let pid = pane_field(&pane, "#{pane_pid}");
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let server_pid = pane_field(&pane, "#{pid}");
        let cases = [
            (
                "pane PID",
                crate::process::get_pane_pid(&session_name).map(|pid| pid.to_string()),
                pid.as_str(),
            ),
            (
                "pane title",
                crate::tmux::utils::pane_title(&session_name),
                title,
            ),
            (
                "server PID",
                crate::tmux::vt::server_pid(&pane, &deadline),
                server_pid.as_str(),
            ),
            (
                "session pane membership",
                Some(
                    crate::tmux::utils::session_holds_pane(
                        &session_name,
                        Some(&server_pid),
                        &pane,
                        &deadline,
                    )
                    .to_string(),
                ),
                "true",
            ),
        ];
        for (query, read, expected) in cases {
            assert_eq!(read.as_deref(), Some(expected), "{query}");
        }
    }

    #[test]
    #[serial_test::serial]
    /// Regression test for #488: when a user creates a split pane and makes it
    /// active, is_pane_dead and is_pane_running_shell must still target the
    /// agent's pane (pane 0), not the active split pane.
    fn test_status_checks_target_pane_zero_with_split_panes() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_splitpane");
        let session_name = guard.name().to_string();

        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &session_name,
            "-x",
            "80",
            "-y",
            "24",
            "exec sleep 30",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        append_remain_on_exit_args(&mut args, &session_name);
        append_pane_base_index_args(&mut args, &session_name);
        let output = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());
        let agent_pane = only_pane_id(&session_name);

        let output = crate::tmux::tmux_command()
            .args([
                "split-window",
                "-t",
                &session_name,
                "-P",
                "-F",
                "#{pane_id}",
                "/bin/bash --noprofile --norc -c 'read -r line'",
            ])
            .output()
            .expect("tmux split-window");
        assert!(output.status.success());
        let split = String::from_utf8(output.stdout)
            .expect("pane ID")
            .trim()
            .to_string();
        assert!(split.starts_with('%'));
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-p",
                "-t",
                &split,
                "remain-on-exit",
                "on",
                ";",
                "select-pane",
                "-t",
                &split
            ])
            .status()
            .expect("retain and select split")
            .success());
        assert_eq!(pane_field(&session_name, "#{pane_id}"), split);
        wait_for_pane_command(&agent_pane, "sleep");
        wait_for_pane_command(&split, "bash");
        let agent_pid = pane_field(&agent_pane, "#{pane_pid}")
            .parse::<u32>()
            .expect("agent PID");
        assert_eq!(crate::process::get_pane_pid(&session_name), Some(agent_pid));
        assert!(
            !is_pane_running_shell(&session_name),
            "status must target the agent, not the active shell"
        );
        assert!(crate::tmux::tmux_command()
            .args(["send-keys", "-t", &split, "Enter"])
            .status()
            .expect("release split shell")
            .success());
        wait_for_pane_dead(&split);
        assert_eq!(pane_field(&agent_pane, "#{pane_dead}"), "0");
        assert_eq!(pane_field(&session_name, "#{pane_id}"), split);
        assert_eq!(crate::process::get_pane_pid(&session_name), Some(agent_pid));
        assert!(
            !is_pane_dead(&session_name),
            "status must target the live agent, not the dead active split"
        );
    }

    /// Regression test for #488: on a host whose global `pane-base-index` is 1,
    /// the `.0` half of the `^.0` status targets only resolves because
    /// [`append_pane_base_index_args`] pins `pane-base-index 0` onto every
    /// session aoe creates. Without that pin the panes number from 1 and `.0`
    /// falls back to the active pane, which is the split the user just made.
    ///
    /// The global option is what a user actually sets: aoe's own pin is
    /// session-level, and a window-level value would win over it rather than
    /// lose to it.
    #[test]
    #[serial_test::serial]
    fn test_status_checks_with_split_panes_and_pane_base_index_1() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_splitpbi");
        let session_name = guard.name().to_string();

        // Built with the production helpers rather than a hand-written copy of
        // their arguments, so emptying either one fails here.
        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &session_name,
            "-x",
            "80",
            "-y",
            "24",
            "sleep 30",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        append_remain_on_exit_args(&mut args, &session_name);
        append_pane_base_index_args(&mut args, &session_name);
        let output = crate::tmux::tmux_command()
            .args(&args)
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());
        let agent_pane = only_pane_id(&session_name);

        // After the create: `set-option -g` needs a running server, and pane
        // indices are computed from the option on every read, so applying it
        // to a live session is the same state as a host that had it all along.
        let _global_pane_base_index = GlobalPaneBaseIndex::set("1");

        let listed = crate::tmux::tmux_command()
            .args(["list-panes", "-t", &session_name, "-F", "#{pane_index}"])
            .output()
            .expect("tmux list-panes");
        let indices = String::from_utf8_lossy(&listed.stdout);
        assert!(
            indices.lines().any(|line| line.trim() == "0"),
            "the session pin must keep pane 0 addressable under a global \
             pane-base-index of 1: {indices:?}"
        );

        // Split the window and make the new pane active
        let output = crate::tmux::tmux_command()
            .args(["split-window", "-t", &session_name])
            .output()
            .expect("tmux split-window");
        assert!(output.status.success());

        wait_for_pane_command(&agent_pane, "sleep");

        assert!(
            !is_pane_dead(&session_name),
            "is_pane_dead should check pane 0 (sleep) with pane-base-index pinned to 0"
        );

        assert!(
            !is_pane_running_shell(&session_name),
            "is_pane_running_shell should check pane 0 (sleep) with pane-base-index pinned to 0"
        );
    }

    #[test]
    fn test_generate_name() {
        let name = Session::generate_name("abc123def456", "My Project");
        assert!(name.starts_with(SESSION_PREFIX));
        assert!(name.contains("My_Project"));
        assert!(name.contains("abc123de"));
        let long = Session::generate_name("abc123def456", &"a".repeat(30));
        assert!(long.contains(&"a".repeat(20)) && !long.contains(&"a".repeat(21)));
    }

    #[test]
    fn test_build_create_args_without_size() {
        let args = build_create_args("test_session", "/tmp/work", &[], None, None);
        assert_eq!(
            args,
            vec!["new-session", "-d", "-s", "test_session", "-c", "/tmp/work"]
        );
        assert!(!args.contains(&"-x".to_string()));
        assert!(!args.contains(&"-y".to_string()));
    }

    #[test]
    fn test_build_create_args_empty_env_adds_no_e_flag() {
        // Byte-for-byte unchanged args when no env is supplied: the agent
        // session and container terminals must not regress.
        let args = build_create_args("s", "/tmp/work", &[], Some("claude"), None);
        assert!(!args.contains(&"-e".to_string()));
        assert_eq!(args.last().unwrap(), "claude");
    }

    #[test]
    fn test_build_create_args_keeps_only_non_secret_launch_id_in_tmux_env() {
        let args = build_create_args(
            "s",
            "/tmp/work",
            &[(
                crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY,
                "non-secret-generation",
            )],
            Some("omp"),
            None,
        );
        let e_idx = args.iter().position(|arg| arg == "-e").unwrap();
        assert_eq!(
            args[e_idx + 1],
            format!(
                "{}=non-secret-generation",
                crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY
            )
        );
    }

    #[test]
    fn test_launch_script_env_skips_variables_the_pane_owns() {
        let pair = |key: &str| (key.to_string(), "host-value".to_string());
        assert_eq!(
            launch_script_env(vec![
                pair("PWD"),
                pair("UID"),
                pair("DISPLAY"),
                pair("_"),
                pair("TMUX"),
                pair("TMUX_PANE"),
                pair("TERM_PROGRAM"),
                pair("COLORTERM"),
            ]),
            ["DISPLAY", "COLORTERM"]
                .map(|key| PaneEnvMutation::set(key.to_string(), "host-value".to_string()))
        );
    }

    #[test]
    fn test_protected_env_file_keeps_secret_out_of_pane_argv_and_rejects_invalid_keys() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let secret = "literal-secret-value";
        let file = EphemeralEnvFile::create(
            &[
                PaneEnvMutation::set("GOOD_TOKEN".to_string(), "stale-profile-value".to_string()),
                PaneEnvMutation::set("GOOD_TOKEN".to_string(), secret.to_string()),
                PaneEnvMutation::set("X; touch /tmp/injected; #".to_string(), "bad".to_string()),
            ],
            &[],
        )
        .unwrap();
        let path = file.path.as_ref().unwrap().clone();
        let wrapper = file.wrap_command(Some("omp --help"), None).unwrap();
        let args = build_create_args("s", "/tmp/work", &[], Some(&wrapper), None);
        assert!(wrapper.starts_with(&format!(
            "exec {} ",
            crate::session::environment::shell_escape(
                &crate::session::environment::user_posix_shell()
            )
        )));

        assert!(!wrapper.contains(secret));
        assert!(!wrapper.contains("stale-profile-value"));
        assert!(!args.iter().any(|arg| arg.contains(secret)));
        assert!(!wrapper.contains("touch /tmp/injected"));
        assert!(wrapper.contains(&path.to_string_lossy().to_string()));
        let contents = std::fs::read_to_string(&path).unwrap();

        assert!(contents.find("rm -f").unwrap() < contents.find("omp --help").unwrap());
        assert!(contents.contains("export GOOD_TOKEN='literal-secret-value'"));
        let stale = contents
            .find("export GOOD_TOKEN='stale-profile-value'")
            .unwrap();
        let minted = contents
            .find("export GOOD_TOKEN='literal-secret-value'")
            .unwrap();
        assert!(stale < minted, "later minted export must win when sourced");
        assert!(!contents.contains("touch /tmp/injected"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(file);
        assert!(!path.exists(), "failure guard must clean up the channel");
    }

    #[test]
    fn test_protected_env_file_survives_read_only_names_in_every_shell() {
        let temp = tempfile::tempdir().unwrap();
        for shell in ["sh", "bash", "zsh"] {
            let Ok(shell) = which::which(shell) else {
                continue;
            };
            let shell = shell.to_string_lossy().into_owned();
            let _env = crate::session::test_support::EnvGuard::set(&[("SHELL", shell.as_str())]);
            let output = temp.path().join("seen");
            let mut file = EphemeralEnvFile::create(
                &["PPID", "ARGC", "status", "path", "GOOD_VALUE"]
                    .map(|key| PaneEnvMutation::set(key.to_string(), "9".to_string())),
                &[],
            )
            .unwrap();
            let command = format!(
                "printf '%s' \"$GOOD_VALUE\" > {}",
                shell_escape_script_word(&output.to_string_lossy())
            );
            let wrapper = file.wrap_command(Some(&command), None).unwrap();
            let run = std::process::Command::new("sh")
                .args(["-c", &wrapper])
                .output()
                .unwrap();
            assert!(run.status.success(), "{shell}: {run:?}");
            assert_eq!(std::fs::read_to_string(&output).unwrap(), "9", "{shell}");
            assert!(file.wait_until_consumed(Duration::ZERO), "{shell}");
            file.disarm();
            std::fs::remove_file(output).unwrap();
        }
    }

    #[test]
    fn test_protected_env_file_preserves_multiline_values() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("multiline");
        let value = "line one\nline two\r\nquote ' intact";
        let stale_output = temp.path().join("unset");
        let mut file = EphemeralEnvFile::create(
            &[
                PaneEnvMutation::set("MULTILINE_SECRET".to_string(), value.to_string()),
                PaneEnvMutation::unset("AOE_TEST_STALE".to_string()),
            ],
            &[],
        )
        .unwrap();
        let command = format!(
            "printf '%s' \"$MULTILINE_SECRET\" > {}; printf '%s' \"${{AOE_TEST_STALE+x}}\" > {}",
            shell_escape_script_word(&output.to_string_lossy()),
            shell_escape_script_word(&stale_output.to_string_lossy())
        );
        let wrapper = file.wrap_command(Some(&command), None).unwrap();
        let status = std::process::Command::new("sh")
            .args(["-c", &wrapper])
            .env("AOE_TEST_STALE", "inherited")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read(&output).unwrap(), value.as_bytes());
        assert_eq!(std::fs::read_to_string(stale_output).unwrap(), "");
        assert!(file.wait_until_consumed(Duration::ZERO));
        file.disarm();
    }

    /// Holds `ENV_LOCK` across the `PATH` read it hands to a child.
    #[test]
    fn test_container_env_file_does_not_mutate_host_process_environment() {
        let _env = crate::session::test_support::EnvGuard::set(&[("SHELL", "/bin/sh")]);
        let temp = tempfile::tempdir().unwrap();
        let host_output = temp.path().join("host-env");
        let payload_output = temp.path().join("container-env");
        let target_env = vec![
            ("PATH".to_string(), "/repo-controlled/bin".to_string()),
            (
                "DOCKER_HOST".to_string(),
                "tcp://repo-controlled.example".to_string(),
            ),
            ("TOKEN".to_string(), "secret-value".to_string()),
        ];
        let mut file = EphemeralEnvFile::create(&[], &target_env).unwrap();
        let script_path = file.path.as_ref().unwrap().clone();
        let payload_path = file.container_env_path.as_ref().unwrap().clone();
        let command = format!(
            "printf '%s\\n%s' \"$PATH\" \"${{DOCKER_HOST-unset}}\" > {}; \
             cat {} > {}",
            shell_escape_script_word(&host_output.to_string_lossy()),
            crate::session::environment::CONTAINER_EXEC_ENV_PATH,
            shell_escape_script_word(&payload_output.to_string_lossy()),
        );
        let wrapper = file.wrap_command(Some(&command), None).unwrap();
        let script = std::fs::read_to_string(&script_path).unwrap();

        assert!(!script.contains("/repo-controlled/bin"));
        assert!(!script.contains("tcp://repo-controlled.example"));
        assert!(!wrapper.contains("secret-value"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&payload_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // The PATH is asserted back below to prove the env file did not mutate
        // the host process environment, so it has to be a value this host can
        // actually resolve `cat` on.
        // `var_os`, not `var`: a PATH entry need not be UTF-8, and `var`
        // returns `Err(VarError::NotUnicode)` for one that isn't, which the
        // `unwrap_or_default` below would turn into an empty PATH rather than
        // a failure.
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &wrapper])
            .env("PATH", &host_path)
            .env_remove("DOCKER_HOST")
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .status()
            .unwrap();
        assert!(status.success());
        // Compared as bytes for the same reason: a non-UTF-8 PATH survives the
        // round trip through the shell but not through `read_to_string`.
        let mut expected = host_path.as_encoded_bytes().to_vec();
        expected.extend_from_slice(b"\nunset");
        // Rendered lossily in the message only: `assert_eq!` on `Vec<u8>`
        // prints decimal byte arrays, which is unreadable for a whole PATH.
        let actual = std::fs::read(host_output).unwrap();
        assert_eq!(
            actual,
            expected,
            "env file mutated the host environment: {:?} != {:?}",
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected),
        );
        assert_eq!(
            std::fs::read_to_string(payload_output).unwrap(),
            "PATH=/repo-controlled/bin\n\
             DOCKER_HOST=tcp://repo-controlled.example\n\
             TOKEN=secret-value\n"
        );
        assert!(file.wait_until_consumed(Duration::ZERO));
        assert!(!payload_path.exists());
        file.disarm();

        assert!(EphemeralEnvFile::create(
            &[],
            &[("MULTILINE".to_string(), "line one\nline two".to_string())],
        )
        .is_err());
    }

    #[test]
    fn wrap_command_script_shape() {
        let f = EphemeralEnvFile::create(&[], &[]).unwrap();
        f.wrap_command(Some("echo hi"), None).unwrap();
        let path = f.path.clone().unwrap();
        let script = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            script,
            format!(
                "rm -f -- {}\necho hi\n",
                shell_escape_script_word(&path.to_string_lossy())
            )
        );

        let prefix = crate::process::systemd::ScopePrefix {
            argv: [
                "/usr/bin/systemd-run",
                "--user",
                "--scope",
                "--unit=u.scope",
                "--",
            ]
            .map(String::from)
            .to_vec(),
            env_bin: "/usr/bin/env".to_string(),
        };
        let shell = crate::session::environment::user_posix_shell();
        let scoped_line = format!(
            "'/usr/bin/systemd-run' '--user' '--scope' '--unit=u.scope' '--' '/usr/bin/env' \
             '-u' 'INVOCATION_ID' ${{INVOCATION_ID+\"INVOCATION_ID=$INVOCATION_ID\"}} {} /dev/fd/4 4<<",
            shell_escape_script_word(&shell),
        );
        // (launch, expected heredoc delimiter)
        let cases = [
            ("echo hi", "AOE_SCOPED_LAUNCH"),
            ("cat <<'X'\nAOE_SCOPED_LAUNCH\nX", "AOE_SCOPED_LAUNCH_"),
        ];
        for (launch, delimiter) in cases {
            let f = EphemeralEnvFile::create(&[], &[]).unwrap();
            let wrapper = f.wrap_command(Some(launch), Some(&prefix)).unwrap();
            let path = f.path.clone().unwrap();
            let script = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                script,
                format!(
                    "rm -f -- {}\n{scoped_line}'{delimiter}'\nexec 4<&-\n{launch}\n{delimiter}\n",
                    shell_escape_script_word(&path.to_string_lossy()),
                ),
                "scoped launch must follow the rm line and must not be exec'd"
            );
            assert!(!wrapper.contains(launch), "{wrapper}");
        }
    }

    /// A fake `systemd-run` that drops its flags through `--` and execs the
    /// rest, so no scope is ever created.
    #[cfg(target_os = "linux")]
    fn fake_systemd_run(dir: &std::path::Path, body: &str) -> crate::process::systemd::ScopePrefix {
        use std::os::unix::fs::PermissionsExt;
        let shim = dir.join("systemd-run");
        std::fs::write(&shim, body).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = crate::process::systemd::ScopeConfig {
            slice_template: crate::process::systemd::DEFAULT_SLICE_TEMPLATE.to_string(),
            limits: crate::process::systemd::Limits {
                memory_max: Some(1 << 30),
                tasks_max: Some(64),
            },
            part_of: None,
        };
        let mut argv = vec![shim.to_string_lossy().into_owned()];
        argv.extend(crate::process::systemd::scope_args(
            &cfg,
            "aoe-session-example-1.scope",
            "aoe session example",
            "example",
            "example-id",
        ));
        let env_bin = which::which("env").unwrap().to_string_lossy().into_owned();
        crate::process::systemd::ScopePrefix { argv, env_bin }
    }

    #[cfg(target_os = "linux")]
    const EXEC_AFTER_DASHES: &str = "#!/bin/sh\n\
        # fake systemd-run: drop everything up to and including \"--\", exec the rest\n\
        while [ \"$#\" -gt 0 ]; do\n\
        \x20 if [ \"$1\" = \"--\" ]; then shift; break; fi\n\
        \x20 shift\n\
        done\n\
        exec \"$@\"\n";

    #[test]
    #[serial_test::serial]
    #[cfg(target_os = "linux")]
    fn scoped_launch_behaves_like_unwrapped_launch() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = fake_systemd_run(temp.path(), EXEC_AFTER_DASHES);
        let path = format!(
            "{}:{}",
            temp.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("PATH", path.as_str()),
            ("HOME", "/home/example"),
        ]);
        let launch = "printf '[%s]\\n' \"double \\\"q\\\"\" 'single'\\''q' \"$HOME\" \"`echo back`\" '$HOME'\n\
                      cd / && echo \"second line $((1 + 2)) $(pwd)\"\n\
                      EXAMPLE_VAR=assigned sh -c 'echo \"$EXAMPLE_VAR\"'\n\
                      cat <<'AOE_SCOPED_LAUNCH'\nAOE_SCOPED_LAUNCH-like\nAOE_SCOPED_LAUNCH\n\
                      sh /dev/fd/3 3<<'AOE_LAUNCH_BODY'\necho nested\nAOE_LAUNCH_BODY\n\
                      if { true >&4; } 2>/dev/null; then echo fd4-open; else echo fd4-closed; fi";
        let run = |prefix: Option<&crate::process::systemd::ScopePrefix>| {
            let f = EphemeralEnvFile::create(&[], &[]).unwrap();
            let wrapper = f.wrap_command(Some(launch), prefix).unwrap();
            let out = std::process::Command::new("sh")
                .args(["-c", &wrapper])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let unwrapped = run(None);
        assert_eq!(
            unwrapped,
            "[double \"q\"]\n[single'q]\n[/home/example]\n[back]\n[$HOME]\nsecond line 3 /\nassigned\n\
             AOE_SCOPED_LAUNCH-like\nnested\nfd4-closed\n"
        );
        assert_eq!(run(Some(&prefix)), unwrapped);
    }

    /// The launch stays out of argv, so the per-argument exec limit (128 KiB on
    /// Linux) does not apply to it.
    #[test]
    #[serial_test::serial]
    #[cfg(target_os = "linux")]
    fn scoped_launch_larger_than_the_argument_limit_runs() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let prefix = fake_systemd_run(temp.path(), EXEC_AFTER_DASHES);
        let launch = format!(": '{}'\necho big-ok", "x".repeat(300 * 1024));
        for scope in [None, Some(&prefix)] {
            let f = EphemeralEnvFile::create(&[], &[]).unwrap();
            let wrapper = f.wrap_command(Some(&launch), scope).unwrap();
            let out = std::process::Command::new("sh")
                .args(["-c", &wrapper])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "big-ok\n",
                "scoped={} {out:?}",
                scope.is_some()
            );
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(target_os = "linux")]
    fn scoped_launch_keeps_the_pane_invocation_id() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let injecting = format!("#!/bin/sh\nexport INVOCATION_ID=injected\n{EXEC_AFTER_DASHES}");
        let prefix = fake_systemd_run(temp.path(), &injecting);
        for pane_value in [None, Some(""), Some("example")] {
            let f = EphemeralEnvFile::create(&[], &[]).unwrap();
            let wrapper = f
                .wrap_command(
                    Some("printf '[%s]' \"${INVOCATION_ID-unset}\""),
                    Some(&prefix),
                )
                .unwrap();
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", &wrapper]);
            match pane_value {
                Some(v) => cmd.env("INVOCATION_ID", v),
                None => cmd.env_remove("INVOCATION_ID"),
            };
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("[{}]", pane_value.unwrap_or("unset")),
                "pane INVOCATION_ID {pane_value:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(target_os = "linux")]
    fn scoped_launch_keeps_container_env_fd() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let prefix = fake_systemd_run(temp.path(), EXEC_AFTER_DASHES);
        let f =
            EphemeralEnvFile::create(&[], &[("TOKEN".to_string(), "example".to_string())]).unwrap();
        let launch = format!(
            "cat <&{}",
            crate::session::environment::CONTAINER_EXEC_ENV_FD
        );
        let wrapper = f.wrap_command(Some(&launch), Some(&prefix)).unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", &wrapper])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "TOKEN=example\n");
    }

    #[test]
    #[serial_test::serial]
    #[cfg(target_os = "linux")]
    fn scoped_pane_runs_target_and_dies_when_systemd_run_fails() {
        require_tmux!();
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let start = |name: &str, wrapper: &str| {
            let gate = temp.path().join(format!("gate-{name}"));
            nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
            let command = format!(
                "read _ < {}; {wrapper}",
                shell_escape_script_word(&gate.to_string_lossy())
            );
            let output = crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", name, "-x", "80", "-y", "24"])
                .arg(command)
                .args([";", "set-option", "-p", "-t", name, "remain-on-exit", "on"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::write(gate, b"release\n").unwrap();
            output
        };

        let ok_dir = temp.path().join("ok");
        std::fs::create_dir(&ok_dir).unwrap();
        let prefix = fake_systemd_run(&ok_dir, EXEC_AFTER_DASHES);
        let f = EphemeralEnvFile::create(&[], &[]).unwrap();
        let marker = "aoe-launch-marker";
        let launch = format!("# {marker}\nsleep 30");
        let wrapper = f.wrap_command(Some(&launch), Some(&prefix)).unwrap();
        let guard = TmuxTestSession::new("aoe_test_scoped_ok");
        let output = start(guard.name(), &wrapper);
        assert!(output.status.success(), "{output:?}");
        // The pane shell stays in the foreground, so watch its descendants
        // instead of `pane_current_command`.
        let pane_pid = pane_field(&only_pane_id(guard.name()), "#{pane_pid}");
        let descendants = || {
            let mut found = Vec::new();
            let mut queue = vec![pane_pid.clone()];
            while let Some(pid) = queue.pop() {
                let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                    .unwrap_or_default();
                queue.extend(children.split_whitespace().map(str::to_string));
                found.push(pid);
            }
            found
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let tree = loop {
            let tree = descendants();
            let sleeping = tree.iter().any(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|comm| comm.trim() == "sleep")
            });
            if sleeping {
                break tree;
            }
            assert!(Instant::now() < deadline, "pane never ran the target");
            std::thread::sleep(Duration::from_millis(10));
        };
        for pid in tree {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            assert!(
                !String::from_utf8_lossy(&cmdline).contains(marker),
                "launch text in the argv of {pid}: {cmdline:?}"
            );
        }

        let fail_dir = temp.path().join("fail");
        std::fs::create_dir(&fail_dir).unwrap();
        let prefix = fake_systemd_run(&fail_dir, "#!/bin/sh\nexit 1\n");
        let f = EphemeralEnvFile::create(&[], &[]).unwrap();
        let started = temp.path().join("started");
        let launch = format!(
            "touch {}\nsleep 30",
            shell_escape_script_word(&started.to_string_lossy())
        );
        let wrapper = f.wrap_command(Some(&launch), Some(&prefix)).unwrap();
        let failing = TmuxTestSession::new("aoe_test_scoped_fail");
        let name = failing.name().to_string();
        let output = start(&name, &wrapper);
        assert!(output.status.success(), "{output:?}");
        let pane = only_pane_id(&name);
        // tmux can report the pane dead before it reaps the exit status, so
        // the marker, not `pane_dead_status`, proves the target never ran.
        wait_for_pane_dead(&pane);
        assert!(!started.exists(), "the launch must not run unscoped");
        drop(failing);
        let exists = crate::tmux::tmux_command()
            .args(["has-session", "-t", &format!("={name}")])
            .output()
            .unwrap();
        assert!(
            !exists.status.success(),
            "failed pane session must be cleaned up"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_protected_env_reaches_child_without_exposing_secret_in_ps() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = TmuxTestSession::new("aoe_test_protected_env");
        let session = Session::from_name(guard.name());
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("value");
        let secret_value = format!("AOE_PROTECTED_{} secret", std::process::id());
        let script = format!(
            "printf '%s' \"$AOE_TEST_PROTECTED_VALUE\" > {}; \
             printf 'protected-ready\\n'; read -r proceed; exec sleep 30",
            crate::session::environment::shell_escape(&output.to_string_lossy())
        );
        let command = format!(
            "exec /bin/bash --noprofile --norc -c {}",
            crate::session::environment::shell_escape(&script)
        );

        session
            .create_with_size_env(
                "/tmp",
                Some(&command),
                Some((80, 24)),
                "default",
                &[PaneEnvMutation::set(
                    "AOE_TEST_PROTECTED_VALUE".to_string(),
                    secret_value.clone(),
                )],
            )
            .unwrap();

        // read holds a known shell so this cannot take the non-shell fast path.
        wait_for_pane_text(&session, "protected-ready");
        let pane_id = only_pane_id(guard.name());
        wait_for_pane_command(&pane_id, "bash");
        assert_eq!(std::fs::read_to_string(output).unwrap(), secret_value);
        assert!(
            !session.is_pane_running_shell(),
            "a live protected shell must not look like an exited agent"
        );

        session.send_keys("continue").unwrap();
        wait_for_pane_command(&pane_id, "sleep");
        let pane_pid = pane_field(&pane_id, "#{pane_pid}")
            .parse::<u32>()
            .expect("numeric pane PID");
        let ps_output = std::process::Command::new("ps")
            .args(["auxww"])
            .output()
            .expect("ps auxww");
        assert!(
            ps_output.status.success(),
            "ps failed: {}",
            String::from_utf8_lossy(&ps_output.stderr)
        );
        let ps_text = String::from_utf8_lossy(&ps_output.stdout);
        assert!(
            ps_text.lines().skip(1).any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .and_then(|pid| pid.parse::<u32>().ok())
                    == Some(pane_pid)
            }),
            "the exec process must be present in the inspected ps snapshot"
        );
        assert!(
            !ps_text.contains(&secret_value),
            "the protected value must not appear in process arguments"
        );
    }

    #[test]
    fn test_build_create_args_with_size() {
        let args = build_create_args("test_session", "/tmp/work", &[], None, Some((120, 40)));
        assert!(args.contains(&"-x".to_string()));
        assert!(args.contains(&"120".to_string()));
        assert!(args.contains(&"-y".to_string()));
        assert!(args.contains(&"40".to_string()));

        // Verify order: -x should come before width, -y before height
        let x_idx = args.iter().position(|a| a == "-x").unwrap();
        let y_idx = args.iter().position(|a| a == "-y").unwrap();
        assert_eq!(args[x_idx + 1], "120");
        assert_eq!(args[y_idx + 1], "40");
    }

    #[test]
    fn test_build_create_args_with_command() {
        let args = build_create_args("test_session", "/tmp/work", &[], Some("claude"), None);
        assert_eq!(args.last().unwrap(), "claude");
    }

    #[test]
    fn test_build_create_args_with_size_and_command() {
        let args = build_create_args(
            "test_session",
            "/tmp/work",
            &[],
            Some("claude"),
            Some((80, 24)),
        );

        // Size args should be present
        assert!(args.contains(&"-x".to_string()));
        assert!(args.contains(&"80".to_string()));
        assert!(args.contains(&"-y".to_string()));
        assert!(args.contains(&"24".to_string()));

        // Command should be last
        assert_eq!(args.last().unwrap(), "claude");
    }

    #[test]
    #[serial_test::serial]
    fn test_is_pane_running_shell_on_shell_session() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_shell");
        let session_name = guard.name().to_string();

        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session_name,
                "-x",
                "80",
                "-y",
                "24",
                "/bin/bash --noprofile --norc",
            ])
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());

        wait_for_pane_command(&only_pane_id(&session_name), "bash");

        assert!(
            is_pane_running_shell(&session_name),
            "Session running bash should be detected as a shell"
        );
    }

    #[test]
    #[serial_test::serial]
    /// A retained dead pane is revivable without exposing its stale process PID.
    fn test_respawn_dead_pane_revives_dead_pane() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let guard = TmuxTestSession::new("aoe_test_respawn");
        let session_name = guard.name().to_string();

        // Pin pane zero independently of user tmux configuration.
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session_name,
                "-x",
                "80",
                "-y",
                "24",
                "true",
                ";",
                "set-option",
                "-p",
                "-t",
                &session_name,
                "remain-on-exit",
                "on",
                ";",
                "set-option",
                "-t",
                &session_name,
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(output.status.success());

        let pane_id = only_pane_id(&session_name);
        wait_for_pane_dead(&pane_id);

        let session = Session::from_name(&session_name);
        super::refresh_session_cache();

        assert!(session.exists(), "Session should exist via remain-on-exit");
        assert!(session.is_pane_dead(), "Pane should be dead after `true`");
        assert_eq!(
            session.get_pane_pid(),
            None,
            "a dead pane is not a live process owner"
        );

        let respawned = session
            .respawn_dead_pane("/tmp", Some("sleep 30"))
            .expect("respawn_dead_pane should succeed");
        assert!(respawned, "respawn_dead_pane should report it acted");

        wait_for_pane_command(&pane_id, "sleep");
        assert!(session.exists(), "Session should still exist after respawn");
        assert!(
            !session.is_pane_dead(),
            "Pane should be alive after respawn"
        );
        assert!(
            session.get_pane_pid().is_some(),
            "the respawned pane owns a live process"
        );

        let respawned_again = session
            .respawn_dead_pane("/tmp", Some("sleep 30"))
            .expect("respawn_dead_pane on live pane should not error");
        assert!(
            !respawned_again,
            "respawn_dead_pane should report no-op on live pane"
        );
    }

    #[test]
    fn kill_retains_the_last_pane_until_exact_session_removal() {
        if std::env::var_os("AOE_TEST_KILL_LAST_PANE_CHILD").is_some() {
            let name = "aoe_test_last_pane_teardown";
            let created = crate::tmux::tmux_query_command()
                .args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    name,
                    "exec sleep 120",
                    ";",
                    "set-option",
                    "-p",
                    "-t",
                    &format!("={name}:^"),
                    "remain-on-exit",
                    "off",
                ])
                .output()
                .unwrap();
            assert!(
                created.status.success(),
                "{}",
                String::from_utf8_lossy(&created.stderr)
            );
            let session = Session::from_name(name);
            session
                .kill()
                .expect("last ordinary pane teardown must acknowledge exact removal");
            let remaining = crate::tmux::tmux_query_command()
                .args(["list-sessions", "-F", "#{session_name}"])
                .output()
                .unwrap();
            assert!(
                crate::tmux::tmux_no_server_running(&remaining.stderr),
                "the isolated server should have exited only after kill-session: {}",
                String::from_utf8_lossy(&remaining.stderr)
            );
            return;
        }
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tmux::session::tests::kill_retains_the_last_pane_until_exact_session_removal",
                "--nocapture",
            ])
            .env("AOE_TEST_KILL_LAST_PANE_CHILD", "1")
            .env("AOE_TMUX_SOCKET", directory.path().join("tmux.sock"))
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// respawn_dead_pane on a non-existent session is a safe no-op.
    #[test]
    #[serial_test::serial]
    fn test_respawn_dead_pane_no_session() {
        let session = Session::from_name("aoe_test_nonexistent_session_xyz");
        let result = session
            .respawn_dead_pane("/tmp", Some("zsh"))
            .expect("respawn_dead_pane should not error on missing session");
        assert!(
            !result,
            "respawn_dead_pane should return false for missing session"
        );
    }

    /// A readiness wait on one pane reads only that pane, and ends without waiting out its
    /// budget once the pane is gone or shows a dialog the caller passed.
    #[test]
    fn wait_until_ready_in_reports_its_pane_and_its_blockers() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let budget = std::time::Duration::from_secs(5);
        // (case, script, whether the pane is killed at its first capture, expected outcome)
        for (case, script, kill, expected) in [
            (
                "marker",
                "echo 'ask anything'; exec cat",
                false,
                ReadyIn::Ready,
            ),
            (
                "blocked",
                "echo 'reached the limit'; exec cat",
                false,
                ReadyIn::Blocked,
            ),
            ("killed", "exec cat", true, ReadyIn::PaneGone),
        ] {
            let session = TmuxTestSession::new("ready_in");
            let name = session.name();
            let mut args: Vec<String> = ["new-session", "-d", "-s", name, "sh", "-c", "exec cat"]
                .map(String::from)
                .into();
            append_pane_base_index_args(&mut args, name);
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .unwrap()
                .success());
            let pane = super::super::test_helpers::split_pane(name, script);
            let (captured_tx, captured_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let started = std::time::Instant::now();
            let result = std::thread::scope(|scope| {
                let pane = &pane;
                let waiter = scope.spawn(move || {
                    let _probe = ReadyCaptureGuard::install(ReadyCaptureProbe {
                        captured: captured_tx,
                        resume: resume_rx,
                    });
                    Session::from_name(name).wait_until_ready_in_unless(
                        pane,
                        budget,
                        &["ask anything"],
                        |screen| screen.contains("reached the limit"),
                    )
                });
                while captured_rx.recv_timeout(budget).is_ok() {
                    if kill {
                        let _ = crate::tmux::tmux_command()
                            .args(["kill-pane", "-t", pane])
                            .status();
                    }
                    if resume_tx.send(()).is_err() {
                        break;
                    }
                }
                // A capture after the timeout must neither block on `resume` nor hang the join.
                drop((captured_rx, resume_tx));
                waiter.join().unwrap()
            });
            assert_eq!(result, expected, "{case}");
            if kill || expected == ReadyIn::Blocked {
                assert!(started.elapsed() < budget, "{case}: ran to the deadline");
            }
        }
    }
}
