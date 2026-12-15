//! Native ratatui rendering of a structured view session.
//!
//! Consumes the same daemon HTTP / WebSocket surface as the web frontend; the
//! per-frame reducer mirrors the activity semantics of `web/src/hooks/useAcp.ts`.

mod dashboard_href;
pub mod embedded;
pub mod input;
pub mod mention;
pub mod queue;
pub mod reducer;
pub mod render;
mod retained;
pub mod slash;
pub mod state;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    Event as CrosstermEvent, EventStream, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::Instant;

use self::dashboard_href::resolve_href;
use self::input::{Focus, InputContext, Intent};
use self::state::{
    ChoicePicker, ChoicePurpose, FileIndex, MentionSession, PickerKind, StructuredViewState,
    ToastBanner, ToastKind,
};
use crate::acp::client::{
    ensure_daemon, ws_connect_with, HttpClient, HttpError, ManagerError, PluginCommandView,
    WsMessage, REPLAY_PAGE_SIZE,
};
use crate::acp::elicitations::ElicitationResolution;
use crate::acp::protocol::ApprovalDecisionWire;
use crate::acp::state::ConfigOptionSwitchFailure;
use crate::acp::transcript::TranscriptRow;
use crate::daemon::{DaemonEndpoint, QueuedPromptView, WsError};
use crate::plugin::ui_state::{Tone, UiSnapshot};
use crate::session::config::{resolve_theme_name, resolve_theme_palette_mode};
use crate::tui::styles::Theme;
use crate::tui::terminal_output::Output;
use crate::util::open_url::open_url;

#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct PromptDraft {
    pub text: String,
    pub id: Option<String>,
}

impl PromptDraft {
    pub(in crate::tui) fn append(&mut self, other: Self, separator: &str) {
        if other.text.is_empty() {
            return;
        }
        if self.text.is_empty() {
            *self = other;
        } else {
            self.text.push_str(separator);
            self.text.push_str(&other.text);
            self.id = None;
        }
    }
}

/// Toasts auto-clear after this long.
const TOAST_TTL: Duration = Duration::from_secs(4);
/// Plugin UI-state poll cadence (#2402). The fetch runs on its own task so a
/// slow or unreachable daemon never blocks the event loop.
const PLUGIN_UI_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Set up an alternate-screen terminal, run the structured view against the
/// given session, and tear it down on exit. Used by `aoe acp attach <id>`;
/// pair with `AOE_DAEMON_URL` to attach to another machine's daemon.
pub async fn run_standalone(session_id: &str) -> anyhow::Result<()> {
    use crossterm::event::EventStream;
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() {
        anyhow::bail!("stdin is not a terminal; `aoe acp attach` requires an interactive TTY");
    }

    // The guard drops before this executor, restoring input before its worker joins.
    let clipboard = super::clipboard::Executor::new()?;
    let mut guard = super::TerminalGuard::<CrosstermBackend<Output>>::enter(true, false)?;
    guard.clipboard = Some(clipboard.stop_handle());
    guard.terminal = Some(crate::tui::terminal_output::Terminal::new(
        CrosstermBackend::new(Output::default()),
    )?);
    let mut event_stream = EventStream::new();
    let theme_name = resolve_theme_name();
    let palette_mode = resolve_theme_palette_mode();
    let theme = crate::tui::styles::load_theme_with_mode(&theme_name, palette_mode);

    run(
        guard
            .terminal
            .as_mut()
            .expect("standalone terminal initialized"),
        &mut event_stream,
        &theme,
        session_id,
    )
    .await
}

/// Open the full-screen structured view for `session_id` and run its event loop
/// until the user exits with `Esc` or the daemon becomes unrecoverable. The home
/// screen embeds the view in its preview pane instead (see [`embedded`]).
pub async fn run(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    event_stream: &mut EventStream,
    theme: &Theme,
    session_id: &str,
) -> Result<()> {
    let endpoint = match ensure_daemon().await {
        Ok((e, _)) => e,
        Err(ManagerError::EnvOverrideUnreachable) => {
            wait_for_dismiss(terminal, theme,
                "AOE_DAEMON_URL is set but the daemon at that URL is unreachable.\n\nCheck the URL, or unset the env var to use a local daemon.",
                event_stream).await?;
            return Ok(());
        }
        Err(ManagerError::EnvOverrideUnauthorized) => {
            wait_for_dismiss(terminal, theme,
                "AOE_DAEMON_URL is set but the daemon rejected the bearer token.\n\nCheck AOE_DAEMON_TOKEN.",
                event_stream).await?;
            return Ok(());
        }
        Err(e @ (ManagerError::NoDaemonRunning(_) | ManagerError::AutostartFailed(_))) => {
            wait_for_dismiss(
                terminal,
                theme,
                &format!("{e}\n\nPress any key to return to the session list."),
                event_stream,
            )
            .await?;
            return Ok(());
        }
    };
    run_for_endpoint(terminal, event_stream, theme, endpoint, session_id).await
}

/// Same as [`run`] but for a caller that already located the daemon endpoint,
/// so discovery and the health check are not re-run.
/// Everything a structured-view surface needs after connecting: hydrated state,
/// the folded startup error, and the side-channel receivers. Shared by the
/// full-screen loop and the embedded variant so the two cannot drift.
/// One plugin poll tick from the daemon: the UI-state snapshot plus, when the
/// fetch succeeded, the active command list. `commands` is `None` on a transient
/// command-fetch failure so the last-good set is kept rather than wiped.
pub(crate) struct PluginPoll {
    snapshot: UiSnapshot,
    commands: Option<Vec<PluginCommandView>>,
}

struct ViewSetup {
    state: StructuredViewState,
    startup_toast: Option<String>,
    plugin_rx: tokio::sync::mpsc::Receiver<PluginPoll>,
    session_info_rx: tokio::sync::mpsc::Receiver<ViewSideInfo>,
}

/// One-shot daemon reads the view wants at open but must not block on. A failed
/// fetch degrades to the fallback header or a disabled reminder, never to a
/// startup error.
pub(crate) struct ViewSideInfo {
    session: Result<crate::acp::session_paths::SessionViewInfo, String>,
    compaction_reminder: Option<u8>,
    notice_policy: crate::session::config::NoticePolicy,
    /// Initial daemon-owned prompt-queue snapshot, so the queue strip and
    /// ArrowUp recall reflect prompts queued elsewhere. Empty on a fetch error.
    queued: Vec<QueuedPromptView>,
}

/// Hydrate the transcript via /replay, open the WebSocket, and spawn the
/// side-channel tasks. Both exit once their receiver is dropped.
async fn setup_view(endpoint: DaemonEndpoint, session_id: &str) -> Result<ViewSetup> {
    let http = HttpClient::new(endpoint.clone()).context("build structured view HTTP client")?;

    // `frames=0`: this view renders the server's folded projections, so the
    // daemon skips forwarding the session's whole event history on open.
    let ws_result = ws_connect_projections_only(&endpoint, session_id, 0).await;

    let (ws, ws_err) = match ws_result {
        Ok(handle) => (Some(handle), None),
        Err(e) => (None, Some(e)),
    };

    let mut state = StructuredViewState::new(session_id.to_string(), endpoint, http, ws);
    // Land in the composer so the user can type immediately; reading history
    // is scroll, not a focus switch.
    state.focus = Focus::Composer;

    let (session_info_tx, session_info_rx) = tokio::sync::mpsc::channel(1);
    {
        let http = state.http.clone();
        let session_id = state.session_id.clone();
        tokio::spawn(async move {
            let session = http
                .session_view_info(&session_id)
                .await
                .map_err(|e| e.to_string());
            let compaction_reminder = match http.compaction_reminder().await {
                Ok(pct) => pct,
                Err(e) => {
                    tracing::warn!(target: "acp.tui", "compaction-reminder config fetch failed; reminder stays off: {e}");
                    None
                }
            };
            let notice_policy = match http.notice_policy().await {
                Ok(policy) => policy,
                Err(e) => {
                    tracing::warn!(target: "acp.tui", "notice policy fetch failed; notices stay until dismissed: {e}");
                    Default::default()
                }
            };
            let queued = match http.queue_list(&session_id).await {
                Ok(entries) => entries,
                Err(e) => {
                    tracing::warn!(target: "acp.tui", "initial prompt-queue fetch failed; queue starts empty until the next refresh: {e}");
                    Vec::new()
                }
            };
            let _ = session_info_tx
                .send(ViewSideInfo {
                    session,
                    compaction_reminder,
                    notice_policy,
                    queued,
                })
                .await;
        });
    }

    // Seed the newest server-owned transcript rows via `?view=rows` so the pane
    // paints history instead of blank; the WS snapshot reconciles by id. Capture
    // the error rather than toasting, so a shared root cause folds into one
    // message with the WS error below.
    let replay_err = load_tail_rows(&mut state).await;
    // `reconcile_selection` also focus-grabs a pending approval (modal). A
    // pending elicitation is auto-presented by the caller.
    state.reconcile_selection();
    state.reconcile_slash_selection();

    let ws_err_text = ws_err.map(|e| {
        tracing::warn!(target: "acp.tui.ws", "initial ws connect failed: {e}");
        e.to_string()
    });

    let startup_toast = match (replay_err, ws_err_text) {
        (Some(r), Some(w)) => Some(format!("startup failed: replay={r}; ws={w}")),
        (Some(r), None) => Some(format!("replay failed: {r}")),
        (None, Some(w)) => Some(format!("ws connect failed: {w}")),
        (None, None) => None,
    };

    // Poll the daemon's plugin UI-state on its own task so a slow daemon stalls
    // neither input nor render. The task exits once the receiver is dropped.
    let (plugin_tx, plugin_rx) = tokio::sync::mpsc::channel::<PluginPoll>(8);
    {
        let http = state.http.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PLUGIN_UI_POLL_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                // Checked before the poll so a view nobody holds stops here even
                // while every poll keeps failing.
                if plugin_tx.is_closed() {
                    break;
                }
                let snapshot = match http.plugin_ui_state().await {
                    Ok(snapshot) => snapshot,
                    // A fixed env credential cannot recover inside this view.
                    // Stop rather than turn the 3-second poll into repeated
                    // IP-wide lockouts.
                    Err(e) if !should_retry_plugin_ui_poll(&e) => {
                        tracing::warn!(
                            target: "acp.tui",
                            "plugin ui-state poll stopped after authentication failure: {e}"
                        );
                        break;
                    }
                    // Transient, or an older daemon without the endpoint: keep
                    // the last good snapshot and retry on the next tick.
                    Err(e) => {
                        tracing::debug!(target: "acp.tui", "plugin ui-state poll failed: {e}");
                        continue;
                    }
                };
                // Command metadata comes from the daemon so a remote session
                // resolves plugins it lacks locally; a failed fetch keeps the
                // last-good set.
                let commands = match http.plugin_commands().await {
                    Ok(commands) => Some(commands),
                    Err(e) => {
                        tracing::debug!(target: "acp.tui", "plugin commands poll failed: {e}");
                        None
                    }
                };
                if plugin_tx
                    .send(PluginPoll { snapshot, commands })
                    .await
                    .is_err()
                {
                    break; // view exited; receiver gone.
                }
            }
        });
    }

    Ok(ViewSetup {
        state,
        startup_toast,
        plugin_rx,
        session_info_rx,
    })
}

fn should_retry_plugin_ui_poll(error: &HttpError) -> bool {
    !matches!(error, HttpError::Unauthorized)
}

pub async fn run_for_endpoint(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    event_stream: &mut EventStream,
    theme: &Theme,
    endpoint: DaemonEndpoint,
    session_id: &str,
) -> Result<()> {
    let ViewSetup {
        mut state,
        startup_toast,
        mut plugin_rx,
        mut session_info_rx,
    } = setup_view(endpoint, session_id).await?;

    let mut toast_deadline: Option<Instant> = None;
    if let Some(text) = startup_toast {
        set_toast(&mut state, &mut toast_deadline, text, ToastKind::Error);
    }
    // A question already pending in the replay presents its menu now.
    auto_present_elicitation(&mut state, &mut toast_deadline);

    #[cfg(feature = "e2e-tests")]
    crate::tui::app::e2e_render_ack(true)?;
    redraw(terminal, theme, &mut state)?;

    let mut prev_wake: Option<Instant> = None;
    let mut output_retry = tokio::time::interval(Duration::from_millis(120));
    output_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // Expire before waking: input or WS frames can starve the sleep arm.
        let expired = expire_toast(&mut state, &mut toast_deadline);
        let wake = next_wake(&state, toast_deadline);
        if expired || repaint_due(prev_wake, Instant::now()) {
            redraw(terminal, theme, &mut state)?;
        }
        prev_wake = wake;
        tokio::select! {
            biased;
            evt = event_stream.next() => {
                let Some(evt) = evt else {
                            // EventStream closed; bail out for the parent
                            // App's cleanup.
                    return Ok(());
                };
                let evt = evt.context("read terminal event")?;
                #[cfg(feature = "e2e-tests")]
                if matches!(evt, CrosstermEvent::Key(key) if key.code == crossterm::event::KeyCode::F(12))
                    && std::env::var_os("AOE_E2E_INPUT_BARRIER").is_some() {
                    crate::tui::app::e2e_render_ack(false)?;
                    redraw(terminal, theme, &mut state)?;
                    continue;
                }
                if let CrosstermEvent::Mouse(m) = &evt {
                    if m.kind == MouseEventKind::Moved {
                        if handle_hover(&mut state, m.column, m.row) {
                            redraw(terminal, theme, &mut state)?;
                        }
                        continue;
                    }
                }
                let should_exit = handle_terminal_event(&mut state, evt, &mut toast_deadline).await?;
                if should_exit {
                    return Ok(());
                }
                redraw(terminal, theme, &mut state)?;
            }
            ws_msg = recv_ws(&mut state) => {
                match ws_msg {
                    Some(msg) => {
                        apply_ws_burst(&mut state, &mut toast_deadline, msg).await;
                        redraw(terminal, theme, &mut state)?;
                    }
                    // The channel closed: drop the handle so the arm pends. Turn
                    // boundaries are unobservable now, so drop the lock too.
                    None => {
                        state.ws = None;
                        state.snapshot_fresh = false;
                        state.in_flight = false;
                        redraw(terminal, theme, &mut state)?;
                    }
                }
            }
            Some(poll) = plugin_rx.recv() => {
                if let Some(commands) = poll.commands {
                    state.plugin_commands = commands;
                }
                state.ingest_plugin_ui(poll.snapshot);
                drain_plugin_toast(&mut state, &mut toast_deadline);
                redraw(terminal, theme, &mut state)?;
            }
            Some(side) = session_info_rx.recv() => {
                apply_side_info(&mut state, side);
                redraw(terminal, theme, &mut state)?;
            }
            _ = output_retry.tick(), if crate::tui::terminal_output::needs_redraw() => {
                redraw(terminal, theme, &mut state)?;
            }
            _ = async {
                match wake {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                expire_toast(&mut state, &mut toast_deadline);
                // A deadline that elapses during this redraw repaints next pass.
                prev_wake = next_wake(&state, toast_deadline);
                redraw(terminal, theme, &mut state)?;
            }
        }
    }
}

fn apply_session_info(
    state: &mut StructuredViewState,
    info: crate::acp::session_paths::SessionViewInfo,
) {
    state.transcript.session_title = Some(info.title.clone());
    state.transcript.agent_name = Some(info.agent_label());
    state.path_roots = Some(info.paths);
}

/// Fold the one-shot side-channel payload into the view. Shared by the
/// full-screen loop and the embedded preview.
pub(crate) fn apply_side_info(state: &mut StructuredViewState, side: ViewSideInfo) {
    state.interaction_changed();
    state.compaction_reminder_percent = side.compaction_reminder;
    state.notice_policy = side.notice_policy;
    state.set_queue_snapshot(side.queued);
    match side.session {
        Ok(info) => apply_session_info(state, info),
        Err(e) => {
            tracing::warn!(target: "acp.tui", "session info fetch failed; rendering fallback header and raw paths: {e}");
        }
    }
}

/// Apply one WebSocket message to the view state: reduce a frame (with turn-edge
/// queue draining), rehydrate from /replay on Lagged, or run the bounded-backoff
/// reconnect. Shared with the embedded variant; callers redraw afterwards.
/// Returns true when the message ended a turn.
async fn apply_ws_message(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    msg: Result<WsMessage, WsError>,
) -> bool {
    let mut turn_ended = false;
    match msg {
        // Raw frames still stream (they feed `aoe acp tail`); the view renders
        // the two server-folded projections instead.
        Ok(WsMessage::Frame(_)) => {}
        Ok(WsMessage::ReducedState {
            seq,
            state: reduced,
            unchanged,
        }) => {
            state.snapshot_fresh = true;
            let was_active = state.transcript.turn_active;
            let prior_failure = state.transcript.config_option_switch_failed.clone();
            state
                .transcript
                .apply_reduced_state(seq, *reduced, &unchanged);
            toast_new_switch_failure(state, toast_deadline, prior_failure);
            state.reconcile_selection();
            state.prune_dismissed_notices();
            auto_present_elicitation(state, toast_deadline);
            state.reconcile_slash_selection();
            let now_active = state.transcript.turn_active;
            if !was_active && now_active {
                // Turn started; the optimistic lock has served its purpose.
                state.in_flight = false;
            } else if was_active && !now_active {
                // Turn ended: release the lock and pull the post-drain queue
                // snapshot, since the daemon drains server-side at this edge.
                state.in_flight = false;
                turn_ended = true;
                refresh_queue(state).await;
            }
        }
        Ok(WsMessage::TranscriptSnapshot {
            rows,
            seq,
            base_seq,
            has_more_history,
        }) => {
            // Server-folded rows on connect, reconnect or lag rebuild, reconciled
            // by id. A snapshot starting below the held rows brings older rows,
            // which go in front. A bounded reset the held rows do not run
            // through is rebuilt from the tail, since they may leave a gap.
            let t = &mut state.transcript;
            let covers = t.oldest_seq != 0
                && t.oldest_seq <= base_seq + 1
                && t.rows_seq >= base_seq
                && rows
                    .last()
                    .is_none_or(|last| t.rows().iter().any(|r| r.id == last.id));
            if !has_more_history {
                reconcile_snapshot_rows(t, rows, seq, base_seq);
            } else if covers {
                t.merge_server_rows(rows);
            } else {
                state.transcript.drop_rows();
                match load_tail_rows(state).await {
                    None => reconcile_snapshot_rows(&mut state.transcript, rows, seq, base_seq),
                    Some(e) => {
                        set_toast(
                            state,
                            toast_deadline,
                            format!("replay failed: {e}"),
                            ToastKind::Error,
                        );
                        // Without the tail, `base_seq` is the only hint of where
                        // older history ends.
                        state.transcript.merge_server_rows(rows);
                        state.transcript.oldest_seq = base_seq + 1;
                        state.transcript.has_more_older = true;
                    }
                }
            }
            // The snapshot runs through the seq of the `reduced_state` before it.
            state.transcript.rows_seq = state.transcript.rows_seq.max(state.transcript.last_seq);
        }
        Ok(WsMessage::TranscriptDelta { seq, delta }) => {
            // One incremental row change folded from a live event.
            state.transcript.apply_transcript_delta(seq, *delta);
        }
        Ok(WsMessage::CursorOutsideRetainedHistory) => {
            state.transcript.reset_for_resync();
        }
        Ok(WsMessage::Lagged) => {
            // The daemon evicted events we never saw. It repairs its control
            // fold at the source, but the row buffer still needs rebuilding and
            // no reconnect happens on a lag.
            state.snapshot_fresh = false;
            state.transcript.drop_rows();
            if let Some(e) = load_tail_rows(state).await {
                set_toast(
                    state,
                    toast_deadline,
                    format!("replay failed: {e}"),
                    ToastKind::Error,
                );
            }
            state.reconcile_selection();
            auto_present_elicitation(state, toast_deadline);
            state.reconcile_slash_selection();
            // The optimistic lock no longer reflects anything observable.
            // Resync the queue mirror too.
            state.in_flight = false;
            refresh_queue(state).await;
        }
        Err(e) => {
            // WS dropped; show a banner and reconnect from the last seq with
            // bounded backoff, so a brief daemon bounce survives without paging
            // the user and a dead daemon doesn't pin a worker retrying.
            tracing::warn!(target: "acp.tui.ws", "ws disconnect: {e}");
            set_toast(
                state,
                toast_deadline,
                format!("ws disconnected: {e}; reconnecting…"),
                ToastKind::Error,
            );
            state.ws = None;
            state.snapshot_fresh = false;
            // Turn boundaries are unobservable while the socket is down: drop
            // the lock so a stuck send doesn't wedge the composer, and queue new
            // prompts (is_busy() is true while ws is None).
            state.in_flight = false;
            let since = state.transcript.last_seq;
            match reconnect_with_backoff(&state.endpoint, &state.session_id, since).await {
                Ok(handle) => {
                    state.ws = Some(handle);
                    set_toast(
                        state,
                        toast_deadline,
                        "ws reconnected".into(),
                        ToastKind::Info,
                    );
                    // Resync the queue after the gap: the daemon may have
                    // drained entries while the socket was down.
                    refresh_queue(state).await;
                }
                Err(e) => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("ws reconnect failed: {e}"),
                        ToastKind::Error,
                    );
                }
            }
        }
    }
    turn_ended
}

/// Show the next buffered plugin notification as a toast, but only when no toast
/// is up, so app toasts are not pre-empted and queued ones show one at a time.
fn drain_plugin_toast(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    if state.toast.is_some() {
        return;
    }
    let Some(n) = state.next_plugin_toast() else {
        return;
    };
    let kind = match n.tone {
        Tone::Warn | Tone::Danger => ToastKind::Error,
        _ => ToastKind::Info,
    };
    // A notification carrying an href is a worker `ui.open_url`; the seq dedupe
    // in `next_plugin_toast` guarantees one open per notification.
    if let Some(href) = &n.href {
        let url = match resolve_href(state.endpoint.dashboard_url(), href) {
            Ok(url) => url,
            Err(error) => {
                set_toast(
                    state,
                    toast_deadline,
                    format!("open failed: {error}"),
                    ToastKind::Error,
                );
                return;
            }
        };
        if let Err(error) = open_url(&url) {
            set_toast(
                state,
                toast_deadline,
                format!("open failed: {error}"),
                ToastKind::Error,
            );
            return;
        }
    }
    let text = match &n.body {
        Some(body) => format!("{}: {body}", n.title),
        None => n.title.clone(),
    };
    set_toast(state, toast_deadline, text, kind);
}

async fn handle_terminal_event(
    state: &mut StructuredViewState,
    evt: CrosstermEvent,
    toast_deadline: &mut Option<Instant>,
) -> Result<bool> {
    state.reconcile_interaction_authority();
    if matches!(evt, CrosstermEvent::Mouse(_)) && !state.interaction_presented() {
        return Ok(false);
    }
    let has_pending = !state.transcript.pending_approvals.is_empty();
    let intent = match evt {
        CrosstermEvent::Key(key) => {
            // Skip key-release events on terminals that emit them; otherwise
            // every keypress triggers two handle_key calls.
            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                return Ok(false);
            }
            let ctx = InputContext {
                has_pending_approval: has_pending,
                has_pending_elicitation: !state.transcript.pending_elicitations.is_empty(),
                slash_picker_open: state.slash_picker_open(),
                mention_picker_open: state.mention.is_some(),
                caret_at_origin: state.caret_at_origin(),
                browsing_queue: state.browsing_queue(),
                queue_len: state.queue.len(),
                choice_picker_open: state.choice.is_some(),
                choice_numbered: matches!(
                    state.choice.as_ref().map(|c| &c.purpose),
                    Some(ChoicePurpose::OpenLink)
                ),
                has_modes: !state.transcript.available_modes.is_empty(),
                has_toggles: state.transcript.toggles().next().is_some(),
                has_notices: state.visible_notices().next().is_some(),
                // Esc-to-cancel and other action gates read this: it must
                // track only the main turn, not a display-only background
                // sub-agent signal (see `AcpTranscript.background_agent_active`),
                // or Esc stops being inert while the main turn is genuinely
                // idle (#4001).
                agent_busy: state.transcript.turn_active || state.in_flight,
            };
            let intent = input::dispatch(state.focus, &key, ctx);
            // Plugin keybinds are a fallback: consulted only for a key the view
            // did not claim (`Ignore`), or a Ctrl chord the composer would
            // swallow as text. Chords resolve against the daemon's command list,
            // so a remote session can drive plugins installed only there.
            let try_plugin = matches!(intent, Intent::Ignore)
                || matches!(&intent, Intent::Compose(k) if k.modifiers.contains(KeyModifiers::CONTROL));
            if try_plugin {
                if let Some(cmd) = state
                    .plugin_commands
                    .iter()
                    .find(|c| {
                        c.keybinds
                            .iter()
                            .any(|kb| crate::tui::home::bindings::keybind_matches(kb, &key))
                    })
                    .cloned()
                {
                    if !state.interaction_presented() {
                        return Ok(false);
                    }
                    state.interaction_changed();
                    handle_plugin_command(state, cmd, toast_deadline).await;
                    return Ok(false);
                }
            }
            intent
        }
        // Bracketed paste goes into the composer whichever pane is focused,
        // pulling focus there so the result is visible.
        CrosstermEvent::Paste(text) => {
            state.interaction_changed();
            state.restored_prompt = None;
            paste_into_composer(state, &text);
            ensure_files_loaded(state, toast_deadline).await;
            return Ok(false);
        }
        CrosstermEvent::Mouse(mouse) => input::dispatch_mouse(
            &mouse,
            state.focus,
            state.layout.as_ref(),
            &state.mouse_targets.borrow(),
        ),
        // Resize needs no bookkeeping: the next frame recomputes the layout.
        _ => return Ok(false),
    };
    if matches!(
        intent,
        Intent::ResolveApproval(_)
            | Intent::SkipElicitation
            | Intent::CancelElicitation
            | Intent::AnswerElicitation
            | Intent::ChoicePick(_)
            | Intent::ChoiceAccept
            | Intent::SubmitPrompt
            | Intent::StopSubagent
            | Intent::OpenModePicker
    ) && !state.interaction_presented()
    {
        set_toast(
            state,
            toast_deadline,
            "View changed; wait for its screen before confirming.".into(),
            ToastKind::Info,
        );
        return Ok(false);
    }
    if !matches!(intent, Intent::Ignore) {
        state.interaction_changed();
    }
    match intent {
        Intent::Ignore => Ok(false),
        Intent::Exit => Ok(true),
        Intent::SetFocus(focus) => {
            // Approval focus needs an approval to select; otherwise fall
            // through to transcript.
            state.focus = if matches!(focus, Focus::Approval) && !has_pending {
                Focus::Transcript
            } else {
                focus
            };
            // Opening the pane panel starts from the top each time.
            if matches!(state.focus, Focus::Pane) {
                state.pane_scroll = 0;
            }
            // Leaving the composer ends any queue-recall browse; the text stays
            // put as a draft.
            if state.focus != Focus::Composer {
                state.cancel_recall();
            }
            state.reconcile_selection();
            Ok(false)
        }
        Intent::Compose(k) => {
            // ratatui_textarea consumes raw crossterm KeyEvent. Snapshot the
            // slash query first to detect a text change (vs. cursor motion) and
            // reset the picker highlight only then.
            let before = state.slash_query();
            if state.composer.input(k) {
                state.restored_prompt = None;
            }
            if state.slash_query() != before {
                state.slash_selected = 0;
            }
            state.reconcile_slash_selection();
            // The typed text may have opened, narrowed, or closed an
            // `@`-mention; recompute and fetch the file list on first open.
            refresh_mention(state);
            ensure_files_loaded(state, toast_deadline).await;
            Ok(false)
        }
        Intent::SlashMove(delta) => {
            state.move_slash_selection(delta);
            Ok(false)
        }
        Intent::SlashAccept => {
            state.accept_selected_slash();
            Ok(false)
        }
        Intent::SlashPick(idx) => {
            state.slash_selected = idx;
            state.accept_selected_slash();
            Ok(false)
        }
        Intent::SlashDismiss => {
            state.dismiss_slash();
            Ok(false)
        }
        Intent::MentionNavigate(delta) => {
            navigate_mention(state, delta);
            Ok(false)
        }
        Intent::MentionAccept => {
            accept_mention(state);
            Ok(false)
        }
        Intent::MentionPick(idx) => {
            if let Some(session) = state.mention.as_mut() {
                session.selected = idx;
            }
            accept_mention(state);
            Ok(false)
        }
        Intent::MentionClose => {
            // Remember the dismissed anchor so the picker stays shut while
            // the user keeps typing in this same token.
            state.dismissed_mention =
                mention::active_mention(state.composer.lines(), composer_cursor(state))
                    .map(|m| (m.row, m.start_col));
            state.mention = None;
            Ok(false)
        }
        Intent::SubmitPrompt => {
            // Capture the browse target before take_composer_text resets
            // the recall state.
            let recall = state.recall.take();
            let text = state.take_composer_text();
            // Submitting while browsing edits that queued entry in place. If it
            // drained between recall and now the index is stale, so fall through
            // to the normal send / queue path and never lose the edited text.
            if !text.is_empty() {
                if let Some(r) = recall {
                    // Edit the queued entry in place on the daemon by its stable
                    // id; if it drained, fall through to send / queue.
                    if let Some(id) = state.queue.id_at(r.index).map(str::to_string) {
                        return Ok(edit_queued_prompt(state, toast_deadline, &id, &text).await);
                    }
                }
            }
            if text.is_empty() {
                // Empty Enter is a manual resync now that the daemon owns the
                // drain: pull a fresh snapshot. Nothing to send.
                if !state.is_busy() && !state.queue.is_empty() {
                    refresh_queue(state).await;
                } else {
                    set_toast(
                        state,
                        toast_deadline,
                        "composer is empty".into(),
                        ToastKind::Info,
                    );
                }
                return Ok(false);
            }
            // Double-submit lock covering only the window between our POST and
            // its response; the daemon decides send vs. steer vs. queue.
            if state.in_flight {
                state.set_composer_text(&text);
                return Ok(false);
            }
            send_prompt_now(state, toast_deadline, &text).await;
            Ok(false)
        }
        Intent::DismissNotice(id) => {
            let id = id.or_else(|| state.visible_notices().next().map(|n| n.id.clone()));
            if let Some(id) = id {
                state.dismissed_notices.insert(id);
            }
            Ok(false)
        }
        Intent::ClearQueue => {
            if state.queue.is_empty() {
                return Ok(false);
            }
            clear_queue(state, toast_deadline).await;
            Ok(false)
        }
        Intent::RecallQueued(delta) => {
            state.recall_step(delta);
            Ok(false)
        }
        Intent::RecallCancel => {
            state.recall_cancel_restore();
            Ok(false)
        }
        Intent::Scroll(delta) => {
            // The pane panel and the transcript share the scroll keys; route by
            // which one is focused.
            if matches!(state.focus, Focus::Pane) {
                apply_pane_scroll(state, delta);
            } else {
                apply_scroll(state, delta);
                if delta < 0 && state.scroll_offset.get() == 0 && state.transcript.has_more_older {
                    load_older_rows(state, toast_deadline).await;
                }
            }
            Ok(false)
        }
        Intent::ResolveApproval(decision) => {
            let Some(nonce) = state.selected_approval.as_deref() else {
                return Ok(false);
            };
            let Some(pending) = state
                .transcript
                .pending_approvals
                .iter()
                .find(|pending| pending.nonce == nonce)
                .cloned()
            else {
                return Ok(false);
            };
            let decision = match approval_key_outcome(&pending, decision) {
                ApprovalKeyOutcome::Resolve(decision) => decision,
                ApprovalKeyOutcome::OpenPicker => {
                    state.choice = Some(approval_option_picker(&pending));
                    return Ok(false);
                }
            };
            match state
                .http
                .resolve_approval(&state.session_id, &pending.nonce, decision, None)
                .await
            {
                Ok(()) => {
                    let label = match decision {
                        ApprovalDecisionWire::Allow => "allowed",
                        ApprovalDecisionWire::AllowAlways => "allow-always",
                        ApprovalDecisionWire::Deny => "denied",
                        ApprovalDecisionWire::Cancelled => "cancelled",
                    };
                    // Clear the card now rather than wait on the
                    // ApprovalResolved broadcast, which the seq dedupe can drop
                    // and leave the card stuck (#1821).
                    state.transcript.resolve_approval_locally(&pending.nonce);
                    // The selected/last approval may have just disappeared;
                    // re-anchor focus like the replay/live-frame paths do.
                    state.reconcile_selection();
                    set_toast(
                        state,
                        toast_deadline,
                        format!("approval {label}"),
                        ToastKind::Info,
                    );
                }
                // The nonce is already gone: the approval resolved server-side.
                // Clear the card without an error toast (#1821).
                Err(HttpError::ApprovalGone) => {
                    state.transcript.resolve_approval_locally(&pending.nonce);
                    state.reconcile_selection();
                    set_toast(
                        state,
                        toast_deadline,
                        "approval already resolved".into(),
                        ToastKind::Info,
                    );
                }
                Err(e) => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("approval failed: {e}"),
                        ToastKind::Error,
                    );
                }
            }
            Ok(false)
        }
        Intent::SkipElicitation | Intent::CancelElicitation => {
            let Some(pending) = state.transcript.pending_elicitations.first().cloned() else {
                return Ok(false);
            };
            let (resolution, label) = if matches!(intent, Intent::SkipElicitation) {
                (ElicitationResolution::Decline, "question skipped")
            } else {
                (ElicitationResolution::Cancel, "question cancelled")
            };
            match state
                .http
                .resolve_elicitation(&state.session_id, &pending.nonce, &resolution)
                .await
            {
                Ok(()) | Err(HttpError::ApprovalGone) => {
                    // Clear locally now; the ElicitationResolved broadcast
                    // also clears it, but the seq dedupe can swallow that.
                    state.transcript.resolve_elicitation_locally(&pending.nonce);
                    set_toast(state, toast_deadline, label.into(), ToastKind::Info);
                }
                Err(e) => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("elicitation resolve failed: {e}"),
                        ToastKind::Error,
                    );
                }
            }
            Ok(false)
        }
        Intent::CancelInFlight => {
            match state.http.cancel(&state.session_id, None).await {
                Ok(_) => set_toast(state, toast_deadline, "cancel sent".into(), ToastKind::Info),
                Err(e) => set_toast(
                    state,
                    toast_deadline,
                    format!("cancel failed: {e}"),
                    ToastKind::Error,
                ),
            }
            Ok(false)
        }
        Intent::StopSubagent => {
            let Some(target) = state.transcript.stoppable_subagent() else {
                set_toast(
                    state,
                    toast_deadline,
                    "no stoppable subagent".into(),
                    ToastKind::Info,
                );
                return Ok(false);
            };
            let child_id = target.session_id.clone();
            let label = target
                .title
                .clone()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| child_id.chars().take(8).collect());
            match state
                .http
                .cancel_subagent(&state.session_id, &child_id)
                .await
            {
                Ok(()) => set_toast(
                    state,
                    toast_deadline,
                    format!("stop sent to subagent: {label}"),
                    ToastKind::Info,
                ),
                Err(e) => set_toast(
                    state,
                    toast_deadline,
                    format!("stop subagent failed: {e}"),
                    ToastKind::Error,
                ),
            }
            Ok(false)
        }
        Intent::OpenModePicker => {
            open_mode_picker(state);
            Ok(false)
        }
        Intent::OpenToggles => {
            open_toggle_picker(state);
            Ok(false)
        }
        Intent::ToggleThinking => {
            // Expanding a thought above the reader would push their row down, so
            // hold onto the one at the top and let the next frame find it again.
            if state.scroll_offset.get() != u16::MAX {
                state.anchor_scroll_to_top_line();
            }
            state.show_full_thinking = !state.show_full_thinking;
            let message = if state.show_full_thinking {
                "showing full thinking"
            } else {
                "thinking collapsed to a preview"
            };
            set_toast(state, toast_deadline, message.into(), ToastKind::Info);
            Ok(false)
        }
        Intent::AnswerElicitation => {
            start_elicitation_answer(state, toast_deadline);
            Ok(false)
        }
        Intent::ChoiceNavigate(delta) => {
            if let Some(picker) = state.choice.as_mut() {
                picker.navigate(delta);
            }
            Ok(false)
        }
        Intent::ChoicePick(idx) => {
            match state.choice.as_mut() {
                Some(picker) if idx < picker.options.len() => picker.selected = idx,
                // A digit past the last row is a no-op, not a mis-pick.
                _ => return Ok(false),
            }
            accept_choice(state, toast_deadline).await;
            Ok(false)
        }
        Intent::ChoiceCancel => {
            state.choice = None;
            Ok(false)
        }
        Intent::ChoiceAccept => {
            accept_choice(state, toast_deadline).await;
            Ok(false)
        }
        Intent::OpenInBrowser => {
            let href = format!("/sessions/{}/acp", state.session_id);
            let url = match resolve_href(state.endpoint.dashboard_url(), &href) {
                Ok(url) => url,
                Err(error) => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("open failed: {error}"),
                        ToastKind::Error,
                    );
                    return Ok(false);
                }
            };
            if let Err(e) = open_url(&url) {
                set_toast(
                    state,
                    toast_deadline,
                    format!("open failed: {e}"),
                    ToastKind::Error,
                );
            } else {
                set_toast(
                    state,
                    toast_deadline,
                    "opened in browser".into(),
                    ToastKind::Info,
                );
            }
            Ok(false)
        }
    }
}

/// Track the pointer over the last frame's mouse targets: a picker row takes
/// the highlight, as the arrow keys would, while a button only gets painted.
/// Returns whether anything visible changed, so callers redraw only then.
pub(super) fn handle_hover(state: &mut StructuredViewState, col: u16, row: u16) -> bool {
    if !state.interaction_presented() {
        return false;
    }
    let pos = ratatui::layout::Position::new(col, row);
    let (picker_row, buttons) = {
        let targets = state.mouse_targets.borrow();
        // The picker covers any button drawn under it.
        let buttons: Vec<_> = if input::over_picker(&targets, pos) {
            Vec::new()
        } else {
            targets.buttons.iter().map(|(rect, _)| *rect).collect()
        };
        (input::picker_row_at(&targets, pos), buttons)
    };
    let mut changed = state.hover.update(col, row, &buttons);
    let hovered = picker_row.map(|(_, idx)| idx);
    changed |= match picker_row.map(|(kind, _)| kind) {
        Some(PickerKind::Choice) => state
            .choice
            .as_mut()
            .is_some_and(|picker| crate::tui::dialogs::hover_select(&mut picker.selected, hovered)),
        Some(PickerKind::Slash) => {
            crate::tui::dialogs::hover_select(&mut state.slash_selected, hovered)
        }
        Some(PickerKind::Mention) => state.mention.as_mut().is_some_and(|session| {
            crate::tui::dialogs::hover_select(&mut session.selected, hovered)
        }),
        None => false,
    };
    changed
}

/// Repaint interval while the working banner animates. Shorter than the frame
/// itself, so no frame is skipped; the home list's spinners tick at the same
/// cadence.
pub(crate) const WORKING_FRAME: Duration = Duration::from_millis(120);

/// Frame boundaries are counted from one origin so a pass that paints nothing,
/// such as pointer motion over an unchanged target, hands on the boundary it
/// found instead of scheduling one further out.
static FRAME_ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The next working frame after `now`.
fn next_working_frame(now: Instant) -> Instant {
    let windows =
        now.saturating_duration_since(*FRAME_ORIGIN).as_millis() / WORKING_FRAME.as_millis();
    let frames = u32::try_from(windows).unwrap_or(u32::MAX);
    *FRAME_ORIGIN + WORKING_FRAME.saturating_mul(frames) + WORKING_FRAME
}

/// The earliest instant the view changes without an event: the toast clearing,
/// a notice timing out, a wakeup badge changing, or the next working frame.
/// Shared with the embedded variant.
fn next_wake(state: &StructuredViewState, toast_deadline: Option<Instant>) -> Option<Instant> {
    let notice = state.next_notice_deadline().map(Instant::from_std);
    let wakeup = state.next_wakeup_deadline().map(Instant::from_std);
    let working = state
        .is_working()
        .then(|| next_working_frame(Instant::now()));
    [toast_deadline, notice, wakeup, working]
        .into_iter()
        .flatten()
        .min()
}

/// Clear an elapsed toast, then let the next buffered plugin notification take
/// the freed slot. Shared with the embedded variant. True when the toast
/// changed.
pub(crate) fn expire_toast(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
) -> bool {
    let had_toast = state.toast.is_some();
    let expired = toast_deadline.is_some_and(|deadline| Instant::now() >= deadline);
    if expired {
        state.toast = None;
        *toast_deadline = None;
    }
    drain_plugin_toast(state, toast_deadline);
    expired || had_toast != state.toast.is_some()
}

/// True when the previous wake deadline elapsed without a redraw.
fn repaint_due(prev: Option<Instant>, now: Instant) -> bool {
    prev.is_some_and(|at| at <= now)
}

/// Messages applied per redraw after the one that woke the loop.
const WS_COALESCE_MAX: usize = 64;

/// Apply the message that woke the loop, then the queued ones unless it ended
/// a turn. Shared with the embedded variant.
async fn apply_ws_burst(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    first: Result<WsMessage, WsError>,
) {
    if !apply_ws_message(state, toast_deadline, first).await {
        apply_ready_ws_messages(state, toast_deadline).await;
    }
}

/// Apply the WS messages already queued, up to [`WS_COALESCE_MAX`], so a burst
/// costs one redraw. Stops after a turn end, whose queue refresh awaits the
/// daemon, so input is serviced before the rest. Returns true when the queue
/// was seen empty or the channel closed, false when it stopped early.
async fn apply_ready_ws_messages(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
) -> bool {
    for _ in 0..WS_COALESCE_MAX {
        let Some(ws) = state.ws.as_mut() else {
            return true;
        };
        let msg = match ws.try_recv() {
            Ok(msg) => msg,
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => {
                state.ws = None;
                state.snapshot_fresh = false;
                state.in_flight = false;
                return true;
            }
        };
        if apply_ws_message(state, toast_deadline, msg).await {
            return false;
        }
    }
    false
}

/// Async pull from the structured view WebSocket. Pends forever with no ws
/// handle attached, so only the other select arms wake the loop.
async fn recv_ws(state: &mut StructuredViewState) -> Option<Result<WsMessage, WsError>> {
    match state.ws.as_mut() {
        Some(ws) => ws.recv().await,
        None => std::future::pending().await,
    }
}

/// Reconnect with three attempts and 250ms / 500ms / 1000ms backoff: enough for
/// a local daemon restart, not enough to pin a worker on a dead remote one.
async fn reconnect_with_backoff(
    endpoint: &DaemonEndpoint,
    session_id: &str,
    since: u64,
) -> Result<crate::acp::client::WsHandle, WsError> {
    const BACKOFFS_MS: &[u64] = &[250, 500, 1000];
    let mut last_err: Option<WsError> = None;
    for (i, &delay) in BACKOFFS_MS.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        match ws_connect_projections_only(endpoint, session_id, since).await {
            Ok(handle) => return Ok(handle),
            Err(e) => {
                tracing::debug!(
                    target: "acp.tui.ws",
                    attempt = i + 1,
                    "ws reconnect attempt failed: {e}"
                );
                last_err = Some(e);
            }
        }
    }
    Err(last_err.expect("at least one attempt"))
}

/// Open the permission-mode picker over the modes the agent advertised,
/// preselecting the current one. No-op when none were announced.
fn open_mode_picker(state: &mut StructuredViewState) {
    let modes = &state.transcript.available_modes;
    if modes.is_empty() {
        return;
    }
    let current = state.transcript.current_mode.as_deref();
    let selected = modes
        .iter()
        .position(|m| Some(m.id.as_str()) == current)
        .unwrap_or(0);
    let options = modes
        .iter()
        .map(|m| (m.id.clone(), m.name.clone()))
        .collect();
    state.choice = Some(ChoicePicker {
        title: " Mode (Enter=set · Esc=close) ".to_string(),
        context: None,
        details: Vec::new(),
        options,
        selected,
        purpose: ChoicePurpose::Mode,
    });
}

/// One row per Fast mode / Ultracode toggle; accepting flips it. A row's value
/// is `<config_id>=<new value>`.
fn open_toggle_picker(state: &mut StructuredViewState) {
    let options: Vec<(String, String)> = state
        .transcript
        .toggles()
        .map(|t| {
            let (now, next) = if t.current_value == "on" {
                ("on", "off")
            } else {
                ("off", "on")
            };
            (
                format!("{}={next}", t.id),
                format!("{}: {now} (Enter turns {next})", t.name),
            )
        })
        .collect();
    if options.is_empty() {
        return;
    }
    state.choice = Some(ChoicePicker {
        title: " Toggles (Enter=flip · Esc=close) ".to_string(),
        context: None,
        details: Vec::new(),
        options,
        selected: 0,
        purpose: ChoicePurpose::Toggle,
    });
}

/// Start the native answer flow for the oldest pending elicitation when every
/// required question is a single-select with options (the AskUserQuestion
/// shape). Richer forms punt to the web with a toast rather than half-answering.
/// Present a pending single-select question as its answer menu, once per
/// question. Approvals take priority; a menu the user has open is left alone.
fn auto_present_elicitation(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    if state.choice.is_some() || !state.transcript.pending_approvals.is_empty() {
        return;
    }
    let Some(nonce) = state
        .transcript
        .pending_elicitations
        .first()
        .map(|e| e.nonce.clone())
    else {
        state.auto_presented_elicitation = None;
        return;
    };
    if state.auto_presented_elicitation.as_deref() == Some(nonce.as_str()) {
        return;
    }
    state.auto_presented_elicitation = Some(nonce);
    if matches!(
        state
            .transcript
            .pending_elicitations
            .first()
            .map(|e| &e.kind),
        Some(crate::acp::elicitations::ElicitationKind::Url { .. })
    ) {
        set_toast(
            state,
            toast_deadline,
            "link request pending, press a to review".into(),
            ToastKind::Info,
        );
        return;
    }
    start_elicitation_answer(state, toast_deadline);
}

fn start_elicitation_answer(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    use crate::acp::elicitations::{ElicitationFieldKind, ElicitationKind};

    let Some(pending) = state.transcript.pending_elicitations.first().cloned() else {
        return;
    };
    let questions = match &pending.kind {
        ElicitationKind::Form { questions } => questions,
        ElicitationKind::Url { url, .. } => {
            state.choice = Some(url_picker(pending.nonce.clone(), &pending.message, url));
            return;
        }
    };
    let is_select = |q: &crate::acp::elicitations::ElicitationQuestion| {
        matches!(q.kind, ElicitationFieldKind::SingleSelect) && !q.options.is_empty()
    };
    let mut selects: Vec<_> = questions.iter().filter(|q| is_select(q)).cloned().collect();
    let has_unanswerable_required = questions.iter().any(|q| q.required && !is_select(q));
    if selects.is_empty() || has_unanswerable_required {
        set_toast(
            state,
            toast_deadline,
            "this question needs the web form; press o to open it".into(),
            ToastKind::Info,
        );
        return;
    }
    let first = selects.remove(0);
    state.choice = Some(question_picker(
        pending.nonce,
        &pending.message,
        first,
        selects,
        std::collections::BTreeMap::new(),
    ));
}

const URL_OPEN: &str = "open";

/// Never opens on its own: the user reads the full URL and picks.
fn url_picker(nonce: String, message: &str, url: &str) -> ChoicePicker {
    let message = message.trim();
    ChoicePicker {
        title: " Open this link? (Enter=pick · Esc=dismiss) ".to_string(),
        context: (!message.is_empty()).then(|| message.to_string()),
        details: Vec::new(),
        options: vec![
            (URL_OPEN.into(), "Open link".into()),
            ("decline".into(), "Decline".into()),
        ],
        selected: 0,
        purpose: ChoicePurpose::ElicitationUrl {
            nonce,
            url: url.to_string(),
        },
    }
}

/// The open picker is a URL request with its Open row selected.
fn url_open_selected(state: &StructuredViewState) -> bool {
    state.choice.as_ref().is_some_and(|picker| {
        matches!(picker.purpose, ChoicePurpose::ElicitationUrl { .. })
            && picker
                .options
                .get(picker.selected)
                .is_some_and(|(value, _)| value == URL_OPEN)
    })
}

/// The Open row is selected while its link is cut off on screen.
fn open_withheld(state: &StructuredViewState) -> bool {
    state.link_clipped.get() && url_open_selected(state)
}

/// `url_resolution`, unless the elicitation was answered while the picker was open.
fn pending_url_resolution(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    nonce: &str,
    value: &str,
    url: &str,
) -> Option<ElicitationResolution> {
    if !state
        .transcript
        .pending_elicitations
        .iter()
        .any(|e| e.nonce == nonce)
    {
        state.choice = None;
        set_toast(
            state,
            toast_deadline,
            "request already answered".into(),
            ToastKind::Info,
        );
        return None;
    }
    url_resolution(state, toast_deadline, nonce, value, url)
}

/// The answer to a URL picker row. Open only follows a successful open, so
/// a failed open toasts and returns `None`, leaving the elicitation pending.
/// A link already launched for `nonce` is not launched again on a retry.
fn url_resolution(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    nonce: &str,
    value: &str,
    url: &str,
) -> Option<ElicitationResolution> {
    if value != URL_OPEN {
        return Some(ElicitationResolution::Decline);
    }
    if state.opened_link_nonce.as_deref() == Some(nonce) {
        return Some(ElicitationResolution::Open);
    }
    let opened = if crate::acp::elicitations::is_http_url(url) {
        crate::util::open_url::open_url(url)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not an http(s) link",
        ))
    };
    match opened {
        Ok(()) => {
            state.opened_link_nonce = Some(nonce.to_string());
            Some(ElicitationResolution::Open)
        }
        Err(e) => {
            set_toast(
                state,
                toast_deadline,
                format!("open failed: {e}"),
                ToastKind::Error,
            );
            None
        }
    }
}

/// Build the answer picker for one single-select question, carrying the
/// not-yet-asked questions and the answers accumulated so far.
fn question_picker(
    nonce: String,
    message: &str,
    question: crate::acp::elicitations::ElicitationQuestion,
    remaining: Vec<crate::acp::elicitations::ElicitationQuestion>,
    answers: std::collections::BTreeMap<String, crate::acp::elicitations::AnswerValue>,
) -> ChoicePicker {
    let titled = question.title.as_deref().filter(|t| !t.trim().is_empty());
    let prompt = match (titled, message.trim()) {
        (Some(title), _) => title.to_string(),
        // Later questions advance with an empty lead-in; never a blank title.
        (None, "") => "Answer".to_string(),
        (None, lead_in) => lead_in.to_string(),
    };
    // The title holds the question; the lead-in and the question's own detail
    // are what tell the user how to read the options. Some agents send the lead-in
    // as the title too, so skip a repeat rather than print it twice.
    let context: Vec<String> = [
        titled.map(|_| message.trim()),
        question.description.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.is_empty() && Some(*text) != titled)
    .map(str::to_string)
    .collect();
    ChoicePicker {
        title: format!(" {prompt} (Enter=pick · Esc=dismiss) "),
        context: (!context.is_empty()).then(|| context.join("\n")),
        details: question
            .options
            .iter()
            .map(|o| o.description.clone().filter(|d| !d.trim().is_empty()))
            .collect(),
        options: question
            .options
            .iter()
            .map(|o| (o.value.clone(), o.label.clone()))
            .collect(),
        selected: 0,
        purpose: ChoicePurpose::Elicitation {
            nonce,
            field_key: question.field_key,
            remaining,
            answers,
        },
    }
}

/// What a decision key means for the selected approval.
enum ApprovalKeyOutcome {
    Resolve(ApprovalDecisionWire),
    /// Ask which option the user meant before resolving anything.
    OpenPicker,
}

/// Map a decision key onto what it can actually mean for this approval.
///
/// An answer list has no permission vocabulary, so an allow-shaped key opens the
/// picker instead of guessing an option and `d` dismisses without answering.
/// Dismissal must be `Cancelled`, not `Deny`, or the daemon would send the first
/// reject-kind option as the user's answer (#3741).
fn approval_key_outcome(
    pending: &reducer::PendingApproval,
    decision: ApprovalDecisionWire,
) -> ApprovalKeyOutcome {
    if !pending.choice || pending.options.is_empty() {
        return ApprovalKeyOutcome::Resolve(decision);
    }
    match decision {
        ApprovalDecisionWire::Deny => ApprovalKeyOutcome::Resolve(ApprovalDecisionWire::Cancelled),
        ApprovalDecisionWire::Cancelled => ApprovalKeyOutcome::Resolve(decision),
        ApprovalDecisionWire::Allow | ApprovalDecisionWire::AllowAlways => {
            ApprovalKeyOutcome::OpenPicker
        }
    }
}

/// Build the option picker for a permission request whose options carry
/// a question. Rows are `(option_id, name)`; accepting POSTs the chosen
/// `option_id`. See #3741.
fn approval_option_picker(pending: &reducer::PendingApproval) -> ChoicePicker {
    ChoicePicker {
        title: format!(" {} (Enter=pick · Esc=dismiss) ", pending.title),
        context: None,
        details: Vec::new(),
        options: pending
            .options
            .iter()
            .map(|o| (o.option_id.clone(), o.name.clone()))
            .collect(),
        selected: 0,
        purpose: ChoicePurpose::Approval {
            nonce: pending.nonce.clone(),
        },
    }
}

/// Accept the open choice picker's highlighted option: set the mode,
/// answer a permission question, or record the answer and advance the
/// elicitation flow (POSTing the accumulated answers once the last
/// question is picked).
async fn accept_choice(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    use crate::acp::elicitations::AnswerValue;

    if open_withheld(state) {
        set_toast(
            state,
            toast_deadline,
            render::LINK_CLIPPED_HINT.into(),
            ToastKind::Info,
        );
        return;
    }
    if url_open_selected(state) {
        // The biased loop handles input before queued WS messages, so a
        // pending disconnect or lag must land before Open is trusted.
        let settled = apply_ready_ws_messages(state, toast_deadline).await;
        if !url_open_selected(state) {
            return;
        }
        if !settled || !state.snapshot_fresh {
            set_toast(
                state,
                toast_deadline,
                "waiting for session state, try again".into(),
                ToastKind::Info,
            );
            return;
        }
    }
    let Some(picker) = state.choice.take() else {
        return;
    };
    let Some((value, label)) = picker.options.get(picker.selected).cloned() else {
        return;
    };
    match picker.purpose {
        // The plugin-link picker: `value` is the chosen URL.
        ChoicePurpose::OpenLink => open_link(state, toast_deadline, &value),
        ChoicePurpose::Mode => match state.http.set_mode(&state.session_id, &value).await {
            Ok(()) => {
                // Pessimistic like the web: the title chip updates when the
                // adapter echoes CurrentModeChanged, so no local mutation.
                set_toast(
                    state,
                    toast_deadline,
                    format!("mode set to {label}"),
                    ToastKind::Info,
                );
            }
            Err(e) => {
                set_toast(
                    state,
                    toast_deadline,
                    format!("mode switch failed: {e}"),
                    ToastKind::Error,
                );
            }
        },
        ChoicePurpose::Toggle => {
            let Some((config_id, next)) = value.split_once('=') else {
                return;
            };
            // Pessimistic: the status line follows the adapter's reported value.
            if let Err(e) = state
                .http
                .set_config_option(&state.session_id, config_id, next)
                .await
            {
                set_toast(
                    state,
                    toast_deadline,
                    format!("toggle failed: {e}"),
                    ToastKind::Error,
                );
            }
        }
        // `value` is the option_id the agent offered; the server checks
        // it still belongs to the pending request.
        ChoicePurpose::Approval { nonce } => {
            match state
                .http
                .resolve_approval(
                    &state.session_id,
                    &nonce,
                    ApprovalDecisionWire::Allow,
                    Some(value),
                )
                .await
            {
                // Clear locally now; the ApprovalResolved broadcast also
                // clears it, but the seq dedupe can swallow that.
                Ok(()) => {
                    state.transcript.resolve_approval_locally(&nonce);
                    state.reconcile_selection();
                    set_toast(
                        state,
                        toast_deadline,
                        format!("answered {label}"),
                        ToastKind::Info,
                    );
                }
                Err(HttpError::ApprovalGone) => {
                    state.transcript.resolve_approval_locally(&nonce);
                    state.reconcile_selection();
                    set_toast(
                        state,
                        toast_deadline,
                        "question already answered".into(),
                        ToastKind::Info,
                    );
                }
                Err(e) => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("approval failed: {e}"),
                        ToastKind::Error,
                    );
                }
            }
        }
        ChoicePurpose::Elicitation {
            nonce,
            field_key,
            mut remaining,
            mut answers,
        } => {
            answers.insert(field_key, AnswerValue::Text(value));
            if !remaining.is_empty() {
                let next = remaining.remove(0);
                // The lead-in message only matters for the title fallback;
                // later questions in a multi-question form carry titles.
                state.choice = Some(question_picker(nonce, "", next, remaining, answers));
                return;
            }
            let resolution = ElicitationResolution::Accept { answers };
            send_picked_elicitation(state, toast_deadline, &nonce, &resolution).await;
        }
        ChoicePurpose::ElicitationUrl { nonce, url } => {
            if let Some(resolution) =
                pending_url_resolution(state, toast_deadline, &nonce, &value, &url)
            {
                send_picked_elicitation(state, toast_deadline, &nonce, &resolution).await;
            }
        }
    }
}

async fn send_picked_elicitation(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    nonce: &str,
    resolution: &ElicitationResolution,
) {
    match state
        .http
        .resolve_elicitation(&state.session_id, nonce, resolution)
        .await
    {
        Ok(()) | Err(HttpError::ApprovalGone) => {
            // Clear locally now; the ElicitationResolved broadcast
            // also clears it, but the seq dedupe can swallow that.
            state.transcript.resolve_elicitation_locally(nonce);
            set_toast(state, toast_deadline, "answer sent".into(), ToastKind::Info);
        }
        Err(e) => {
            set_toast(
                state,
                toast_deadline,
                format!("answer failed: {e}"),
                ToastKind::Error,
            );
        }
    }
}

/// Execute a plugin command the structured view resolved from a keybind against
/// the daemon's command list. An `open-ui-link` command opens the active
/// session's link(s) from the plugin UI snapshot: one link opens directly,
/// several open a numbered picker. An action-less command dispatches a
/// fire-and-forget `plugin.command.invoke` to the worker over the daemon.
async fn handle_plugin_command(
    state: &mut StructuredViewState,
    cmd: PluginCommandView,
    toast_deadline: &mut Option<Instant>,
) {
    match cmd.action {
        Some(aoe_plugin_api::ClientAction::OpenUiLink { slot, id }) => {
            let links = state
                .plugin_ui
                .links_for(&cmd.plugin_id, slot, &id, &state.session_id);
            match links.len() {
                0 => set_toast(
                    state,
                    toast_deadline,
                    "no link for this session yet".into(),
                    ToastKind::Info,
                ),
                1 => {
                    let href = links[0].0.clone();
                    open_link(state, toast_deadline, &href);
                }
                _ => open_link_picker(state, links),
            }
        }
        None => {
            if let Err(e) = state
                .http
                .invoke_plugin_command(&cmd.fqid, &state.session_id)
                .await
            {
                set_toast(
                    state,
                    toast_deadline,
                    format!("command failed: {e}"),
                    ToastKind::Error,
                );
            }
        }
    }
}

/// Open one resolved plugin link in the browser (through the test seam) and
/// toast the outcome.
fn open_link(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>, href: &str) {
    let url = match resolve_href(state.endpoint.dashboard_url(), href) {
        Ok(url) => url,
        Err(error) => {
            set_toast(
                state,
                toast_deadline,
                format!("open failed: {error}"),
                ToastKind::Error,
            );
            return;
        }
    };
    if let Err(e) = open_url(&url) {
        set_toast(
            state,
            toast_deadline,
            format!("open failed: {e}"),
            ToastKind::Error,
        );
    } else {
        set_toast(
            state,
            toast_deadline,
            "opened in browser".into(),
            ToastKind::Info,
        );
    }
}

/// Open the numbered picker for a plugin command that resolved to several links
/// (a multi-repo workspace with more than one open PR). `1`-`9` or Enter opens
/// the chosen link; Esc closes.
fn open_link_picker(state: &mut StructuredViewState, links: Vec<(String, String)>) {
    let options = links
        .into_iter()
        .enumerate()
        .map(|(i, (href, label))| (href, format!("{}. {}", i + 1, label)))
        .collect();
    state.choice = Some(ChoicePicker {
        title: " Open link (1-9=open · Esc=close) ".to_string(),
        context: None,
        details: Vec::new(),
        options,
        selected: 0,
        purpose: ChoicePurpose::OpenLink,
    });
}

/// Insert pasted text into the composer at the caret, normalizing CRLF /
/// CR line endings to the `\n` the textarea expects, and run the same
/// post-edit bookkeeping as typed input (slash-picker highlight reset,
/// `@`-mention recompute). A modal approval or choice keeps focus while
/// the paste is safely retained as a composer draft.
pub(super) fn paste_into_composer(state: &mut StructuredViewState, text: &str) {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if state.focus != Focus::Composer
        && state.choice.is_none()
        && state.transcript.pending_approvals.is_empty()
    {
        state.focus = Focus::Composer;
    }
    let before = state.slash_query();
    state.composer.insert_str(text);
    if state.slash_query() != before {
        state.slash_selected = 0;
    }
    state.reconcile_slash_selection();
    refresh_mention(state);
}

/// The composer cursor as a plain `(row, col)` char-index tuple, the
/// shape [`mention::active_mention`] expects.
fn composer_cursor(state: &StructuredViewState) -> (usize, usize) {
    let c = state.composer.cursor();
    (c.0, c.1)
}

/// Recompute the `@`-mention picker from the composer's current text.
/// Opens the picker when the cursor sits in a fresh `@`-token, keeps it
/// open while the token narrows, and closes it when the token goes away
/// or was dismissed with Esc. The query itself is never stored; it is
/// always derived from the textarea so there is one source of truth.
fn refresh_mention(state: &mut StructuredViewState) {
    let active = mention::active_mention(state.composer.lines(), composer_cursor(state));
    match active {
        None => {
            state.mention = None;
            state.dismissed_mention = None;
        }
        Some(m) => {
            let anchor = (m.row, m.start_col);
            if state.dismissed_mention == Some(anchor) {
                // Still inside the token the user dismissed; stay shut.
                state.mention = None;
            } else {
                state.dismissed_mention = None;
                let selected = state.mention.as_ref().map(|s| s.selected).unwrap_or(0);
                state.mention = Some(MentionSession { selected });
            }
        }
    }
}

/// Files currently matching the open mention's query, capped for the
/// picker. Empty when the picker is closed or the index is not loaded.
pub(super) fn filtered_mention_files(state: &StructuredViewState) -> Vec<String> {
    if state.mention.is_none() {
        return Vec::new();
    }
    let FileIndex::Loaded { files, .. } = &state.file_index else {
        return Vec::new();
    };
    let query = mention::active_mention(state.composer.lines(), composer_cursor(state))
        .map(|m| m.query)
        .unwrap_or_default();
    mention::fuzzy_filter(files, &query, mention::PICKER_LIMIT)
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Fetch the workspace file list the first time the picker opens, then
/// cache it for the session. No-op once loaded, loading, or failed, and
/// while the picker is closed.
async fn ensure_files_loaded(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
) {
    if state.mention.is_none() || !matches!(state.file_index, FileIndex::Unloaded) {
        return;
    }
    state.file_index = FileIndex::Loading;
    match state.http.files(&state.session_id).await {
        Ok(resp) => {
            state.file_index = FileIndex::Loaded {
                files: resp.files,
                truncated: resp.truncated,
            };
        }
        Err(e) => {
            tracing::warn!(target: "acp.tui", "file list fetch failed: {e}");
            let msg = e.to_string();
            state.file_index = FileIndex::Failed(msg.clone());
            set_toast(
                state,
                toast_deadline,
                format!("file list failed: {msg}"),
                ToastKind::Error,
            );
        }
    }
}

/// Move the picker highlight, clamped to the filtered result count.
fn navigate_mention(state: &mut StructuredViewState, delta: i32) {
    let len = filtered_mention_files(state).len();
    let Some(session) = state.mention.as_mut() else {
        return;
    };
    if len == 0 {
        session.selected = 0;
        return;
    }
    let cur = session.selected.min(len - 1) as i64;
    let next = (cur + delta as i64).rem_euclid(len as i64);
    session.selected = next as usize;
}

/// Insert the highlighted file and close the picker.
fn accept_mention(state: &mut StructuredViewState) {
    let files = filtered_mention_files(state);
    let Some(session) = state.mention.as_ref() else {
        return;
    };
    let Some(path) = files.get(session.selected.min(files.len().saturating_sub(1))) else {
        // Nothing to insert (empty filter); just close.
        state.mention = None;
        return;
    };
    let path = path.clone();
    if let Some(m) = mention::active_mention(state.composer.lines(), composer_cursor(state)) {
        mention::apply_selection(&mut state.composer, &m, &path);
    }
    state.mention = None;
    state.dismissed_mention = None;
}

fn apply_scroll(state: &mut StructuredViewState, delta: i32) {
    if delta == i32::MIN {
        state.scroll_offset.set(0);
        return;
    }
    if delta == i32::MAX {
        state.scroll_offset.set(u16::MAX);
        return;
    }
    // Resolve the current position first: `scroll_offset == u16::MAX`
    // means "stuck to bottom", which is really the last-rendered max.
    // Without this, a wheel-up from the bottom computes `MAX - 3`, which
    // still clamps to the bottom, so scrollback never moves (the
    // reported "wheel scroll does nothing").
    let max = state.last_scroll_max.get();
    let current = state.scroll_offset.get().min(max);
    if delta < 0 {
        state
            .scroll_offset
            .set(current.saturating_sub((-delta) as u16));
    } else {
        let next = current.saturating_add(delta as u16);
        // Scrolling back down to the bottom re-arms auto-follow so new
        // streaming content keeps the view pinned to the latest row.
        state
            .scroll_offset
            .set(if next >= max { u16::MAX } else { next });
    }
}

/// Scroll the plugin pane panel. `u16::MAX` is the bottom sentinel (the
/// renderer clamps it to the content height), mirroring the transcript's
/// stick-to-bottom convention.
fn apply_pane_scroll(state: &mut StructuredViewState, delta: i32) {
    if delta == i32::MIN {
        state.pane_scroll = 0;
        return;
    }
    if delta == i32::MAX {
        state.pane_scroll = u16::MAX;
        return;
    }
    // Resolve the current position first, exactly as `apply_scroll` does:
    // `pane_scroll == u16::MAX` means "stuck to bottom", which is really the
    // last-rendered max. Without this, a `k` from the bottom computes
    // `MAX - 1`, which the renderer clamps straight back to the bottom, so the
    // pane looks frozen until the key is pressed some 65k times.
    let max = state.last_pane_scroll_max.get();
    let current = state.pane_scroll.min(max);
    if delta < 0 {
        state.pane_scroll = current.saturating_sub((-delta) as u16);
    } else {
        let next = current.saturating_add(delta as u16);
        state.pane_scroll = if next >= max { u16::MAX } else { next };
    }
}

/// Surface an adapter rejection of a pick once; the 202 the daemon answers
/// with hides it from the request that caused it.
fn toast_new_switch_failure(
    state: &mut StructuredViewState,
    deadline: &mut Option<Instant>,
    prior: Option<ConfigOptionSwitchFailure>,
) {
    let Some(failure) = state
        .transcript
        .config_option_switch_failed
        .clone()
        .filter(|f| prior.as_ref() != Some(f))
    else {
        return;
    };
    let option = state
        .transcript
        .config_options
        .iter()
        .find(|o| o.id == failure.config_id);
    let name = option.map_or(failure.config_id.as_str(), |o| o.name.as_str());
    let value = option
        .and_then(|o| o.options.iter().find(|c| c.value == failure.value))
        .map_or(failure.value.as_str(), |c| c.name.as_str());
    let text = format!("{name} could not switch to {value}: {}", failure.reason);
    set_toast(state, deadline, text, ToastKind::Error);
}

fn set_toast(
    state: &mut StructuredViewState,
    deadline: &mut Option<Instant>,
    text: String,
    kind: ToastKind,
) {
    state.toast = Some(ToastBanner { text, kind });
    *deadline = Some(Instant::now() + TOAST_TTL);
}

/// Submit a draft and keep its ID if the composer restores it for a retry.
async fn send_prompt_now(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    text: &str,
) {
    use crate::acp::client::http::{PromptDispositionWire, PromptReplayOutcome};
    // A test submit stands in for a `Sent` response: accepted, with the submit
    // lock still held until the turn-start echo arrives.
    #[cfg(test)]
    if state.accept_submits_for_test > 0 {
        state.accept_submits_for_test -= 1;
        state.submitted_prompts.push(text.to_owned());
        state.accepted_submits += 1;
        state.submit_rejected = false;
        state.restored_prompt = None;
        state.in_flight = true;
        return;
    }
    #[cfg(test)]
    state.submitted_prompts.push(text.to_owned());
    let prompt_id = state
        .take_retry_id(text)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    state.in_flight = true;
    match state
        .http
        .prompt(
            &state.session_id,
            text,
            Some(&prompt_id),
            false,
            crate::daemon::PromptOrigin::Tui,
        )
        .await
    {
        Ok(dispatch) => {
            state.accepted_submits += 1;
            state.submit_rejected = false;
            state.restored_prompt = None;
            match dispatch.disposition {
                PromptDispositionWire::Queued => {
                    // A queued prompt starts no turn, so nothing will clear the
                    // submit lock for us.
                    state.in_flight = false;
                    refresh_queue(state).await;
                    set_toast(
                        state,
                        toast_deadline,
                        format!("queued ({} waiting)", state.queue.len()),
                        ToastKind::Info,
                    );
                }
                PromptDispositionWire::Sent | PromptDispositionWire::Steered => {
                    set_toast(
                        state,
                        toast_deadline,
                        format!("prompt sent ({} bytes)", text.len()),
                        ToastKind::Info,
                    );
                }
                PromptDispositionWire::Replayed => {
                    state.in_flight = false;
                    refresh_queue(state).await;
                    let (message, kind) = match dispatch.outcome {
                        Some(PromptReplayOutcome::Cleared) => {
                            ("prompt was cleared", ToastKind::Info)
                        }
                        Some(PromptReplayOutcome::DeliveryUnknown) => {
                            ("prompt delivery could not be confirmed", ToastKind::Error)
                        }
                        _ => ("prompt already accepted", ToastKind::Info),
                    };
                    set_toast(state, toast_deadline, message.into(), kind);
                }
            }
        }
        Err(e) => {
            state.in_flight = false;
            state.submit_rejected = true;
            state.restored_prompt = Some(PromptDraft {
                text: text.to_owned(),
                id: Some(prompt_id),
            });
            state.set_composer_text(text);
            set_toast(
                state,
                toast_deadline,
                format!("send failed: {e}"),
                ToastKind::Error,
            );
        }
    }
}

/// Edit a queued prompt's text on the daemon in place (by its stable id), then
/// mirror the change locally. Always returns `false` (the dispatcher's
/// should-exit flag). On failure the edited text is restored to the composer so
/// it is not lost.
async fn edit_queued_prompt(
    state: &mut StructuredViewState,
    toast_deadline: &mut Option<Instant>,
    id: &str,
    text: &str,
) -> bool {
    let http = state.http.clone();
    let session_id = state.session_id.clone();
    match http.queue_edit(&session_id, id, text).await {
        Ok(()) => {
            state.queue.set_text(id, text);
            set_toast(
                state,
                toast_deadline,
                format!("edited queued prompt ({} waiting)", state.queue.len()),
                ToastKind::Info,
            );
        }
        Err(e) => {
            state.set_composer_text(text);
            set_toast(
                state,
                toast_deadline,
                format!("edit failed: {e}"),
                ToastKind::Error,
            );
        }
    }
    false
}

async fn clear_queue(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    let ids: Vec<_> = state
        .queue
        .entries()
        .iter()
        .map(|row| row.entry.id.as_str())
        .collect();
    let result = state.http.queue_clear(&state.session_id, &ids).await;
    if result.is_ok() {
        state.queue.clear();
        state.cancel_recall();
    }
    refresh_queue(state).await;
    match result {
        Ok(()) => {
            set_toast(
                state,
                toast_deadline,
                "shown prompts cleared".into(),
                ToastKind::Info,
            );
        }
        Err(e) => {
            set_toast(
                state,
                toast_deadline,
                format!("clear failed: {e}"),
                ToastKind::Error,
            );
        }
    }
}

/// Open the session WebSocket for a view that reads only the folded
/// projections, so the daemon skips forwarding the raw event frames.
async fn ws_connect_projections_only(
    endpoint: &DaemonEndpoint,
    session_id: &str,
    since: u64,
) -> Result<crate::acp::client::WsHandle, WsError> {
    ws_connect_with(endpoint, session_id, since, false).await
}

/// Fold snapshot rows into the held ones. Rows before the held rows go in
/// front, so a snapshot reaching further back extends the history; the rest
/// merge by id, which leaves the held rows' place and keeps a real tool start
/// over the placeholder the snapshot synthesizes for a start below its base.
fn reconcile_snapshot_rows(
    t: &mut reducer::AcpTranscript,
    mut rows: Vec<TranscriptRow>,
    seq: u64,
    base_seq: u64,
) {
    // Held rows starting above the snapshot head leave a gap the snapshot cannot
    // fill: both are older history for paging.
    if t.oldest_seq > seq + 1 {
        t.has_more_older = true;
        return;
    }
    if t.oldest_seq <= base_seq + 1 {
        // No rows and no cursor after a failed reload: older history sits below the base.
        let lost_cursor = t.oldest_seq == 0 && base_seq > 0 && t.rows().is_empty();
        t.merge_server_rows(rows);
        if lost_cursor {
            t.oldest_seq = base_seq + 1;
            t.has_more_older = true;
        }
        return;
    }
    // Rows after the last held one are newer than the held rows.
    let held: std::collections::HashSet<&str> = t.rows().iter().map(|r| r.id.as_str()).collect();
    let split = rows
        .iter()
        .rposition(|r| held.contains(r.id.as_str()))
        .map_or(rows.len(), |last| last + 1);
    let newer = rows.split_off(split);
    t.prepend_older_rows(rows);
    t.merge_server_rows(newer);
    t.oldest_seq = base_seq + 1;
    t.has_more_older = base_seq > 0;
}

/// Load the newest page of server-folded rows via `?view=rows&before=` and
/// reconcile it into the row buffer; older rows page in on scroll. Used on
/// open, after a lag and on a bounded reset.
/// Best-effort: a transient failure leaves the buffer for the WS snapshot or
/// the next load to fill, and is returned so the caller can surface it.
async fn load_tail_rows(state: &mut StructuredViewState) -> Option<String> {
    match state
        .http
        .replay_rows_before(&state.session_id, u64::MAX, REPLAY_PAGE_SIZE)
        .await
    {
        Ok(page) => {
            state
                .transcript
                .merge_server_rows(page.rows.unwrap_or_default());
            state.transcript.oldest_seq = page.next_cursor.unwrap_or(0);
            // Read in one snapshot with the rows, so they run through it.
            state.transcript.rows_seq = page.highest_seq;
            state.transcript.has_more_older = page.has_more;
            None
        }
        Err(e) => {
            tracing::warn!(
                target: "acp.tui",
                "transcript rows replay failed; waiting for the WS snapshot: {e}"
            );
            Some(e.to_string())
        }
    }
}

/// Page the next older batch of rows in front of the ones held. The row at the
/// top of the pane is anchored first, so the next frame keeps the reader on it
/// instead of letting the new rows push it down.
async fn load_older_rows(state: &mut StructuredViewState, toast_deadline: &mut Option<Instant>) {
    let before = state.transcript.oldest_seq;
    match state
        .http
        .replay_rows_before(&state.session_id, before, REPLAY_PAGE_SIZE)
        .await
    {
        Ok(page) => {
            let next = page.next_cursor.unwrap_or(before);
            if state.scroll_offset.get() != u16::MAX {
                state.anchor_scroll_to_top_line();
            }
            state
                .transcript
                .prepend_older_rows(page.rows.unwrap_or_default());
            state.transcript.oldest_seq = next;
            state.transcript.has_more_older = page.has_more && next < before;
        }
        Err(e) => set_toast(
            state,
            toast_deadline,
            format!("older history failed: {e}"),
            ToastKind::Error,
        ),
    }
}

/// Pull a fresh daemon queue snapshot into the mirror, preserving an active
/// recall browse. Best-effort: a transient failure keeps the last snapshot
/// rather than blanking the strip.
async fn refresh_queue(state: &mut StructuredViewState) {
    let http = state.http.clone();
    let session_id = state.session_id.clone();
    match http.queue_list(&session_id).await {
        Ok(entries) => state.set_queue_snapshot(entries),
        Err(e) => {
            tracing::warn!(target: "acp.tui", "queue refresh failed; keeping last snapshot: {e}")
        }
    }
}

fn redraw(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    theme: &Theme,
    state: &mut StructuredViewState,
) -> Result<()> {
    let outcome = crate::tui::terminal_output::frame(|redraw| {
        crate::tui::draw_rate::note_draw();
        if redraw {
            crate::tui::clear_terminal(terminal)?;
        }
        state.reconcile_interaction_authority();
        terminal.draw(|f| {
            // Stash the pane geometry this frame draws with so mouse events
            // hit-test against what is actually on screen. The full-screen
            // attach view always has the keyboard, so `active` is true.
            state.layout = Some(render::compute_layout(f.area(), state));
            // The geometry return only matters to the embedded caller.
            let _ = render::render(f, f.area(), theme, state, true);
        })?;
        Ok(())
    })?;
    if let Some(frame) = outcome.captured {
        state.pending_presentation = Some((frame, state.interaction_revision));
    }
    let presented = state
        .pending_presentation
        .filter(|(pending, _)| outcome.presented == Some(*pending));
    state.presentation_ready = false;
    if let Some((_, revision)) = presented {
        state.pending_presentation = None;
        state.confirm_presentation(revision);
    }
    Ok(())
}

fn render_error_screen(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    _theme: &Theme,
    message: &str,
) -> Result<()> {
    use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
    crate::tui::terminal_output::frame(|redraw| {
        if redraw {
            crate::tui::clear_terminal(terminal)?;
        }
        terminal.draw(|f| {
            let area = f.area();
            let block = Block::default()
                .borders(Borders::ALL)
                .title(" Acp · error ");
            let para = Paragraph::new(message)
                .block(block)
                .wrap(Wrap { trim: false });
            f.render_widget(para, area);
        })?;
        Ok(())
    })?;
    Ok(())
}

async fn wait_for_dismiss<S>(
    terminal: &mut Terminal<CrosstermBackend<Output>>,
    theme: &Theme,
    message: &str,
    event_stream: &mut S,
) -> Result<()>
where
    S: futures_util::Stream<Item = std::io::Result<CrosstermEvent>> + Unpin,
{
    render_error_screen(terminal, theme, message)?;
    let mut refresh = tokio::time::interval(Duration::from_millis(30));
    loop {
        tokio::select! {
            event = event_stream.next() => match event {
                Some(Ok(CrosstermEvent::Key(_))) | Some(Err(_)) | None => return Ok(()),
                _ => {}
            },
            _ = refresh.tick() => {
                if crate::tui::terminal_output::needs_redraw() {
                    render_error_screen(terminal, theme, message)?;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn approval_update_for_test(nonce: &str, seq: u64) -> WsMessage {
    let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
    WsMessage::ReducedState {
        seq,
        unchanged: Vec::new(),
        state: Box::new(crate::acp::state::AcpState {
            pending_approvals: vec![crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce(nonce.into()),
                tool_call: crate::acp::state::ToolCall {
                    id: nonce.into(),
                    name: nonce.into(),
                    kind: "read".into(),
                    args_preview: "{}".into(),
                    prompt: None,
                    started_at: at,
                    parent_tool_call_id: None,
                    memory_recall: None,
                    diffs: Vec::new(),
                },
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: at,
                resolved: None,
            }],
            ..Default::default()
        }),
    }
}

#[cfg(test)]
pub(crate) async fn approval_sink_for_test() -> (
    DaemonEndpoint,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = calls.clone();
    let app = axum::Router::new().route(
        "/api/sessions/{id}/acp/approvals/{nonce}",
        axum::routing::post(
            move |axum::extract::Path((_, nonce)): axum::extract::Path<(String, String)>| {
                let sink = sink.clone();
                async move {
                    sink.lock().unwrap().push(nonce);
                    axum::http::StatusCode::NO_CONTENT
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = DaemonEndpoint::new(
        format!("http://{}", listener.local_addr().unwrap()),
        None,
        crate::daemon::Source::Env,
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, calls, server)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn pending_frame_receipt_cannot_authorize_replacement_approval() {
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, drain_terminal, private_terminal, resume_terminal},
        };
        let (endpoint, calls, server) = approval_sink_for_test().await;
        let mut state = StructuredViewState::new(
            "s-1".into(),
            endpoint.clone(),
            HttpClient::new(endpoint).unwrap(),
            None,
        );
        let mut toast = None;
        apply_ws_message(
            &mut state,
            &mut toast,
            Ok(approval_update_for_test("approval-A", 1)),
        )
        .await;
        let (mut master, slave) = private_terminal();
        let mut control = slave.try_clone().unwrap();
        let (_guard, _) = install_test_output(slave);
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(Output::default()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 30)),
            },
        )
        .unwrap();
        let mut emitted = Vec::new();
        let theme = Theme::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            drain_terminal(&mut master, &mut emitted);
            redraw(&mut terminal, &theme, &mut state).unwrap();
            if state.interaction_presented() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
        let allow = state
            .mouse_targets
            .borrow()
            .buttons
            .iter()
            .find(|(_, intent)| *intent == Intent::ResolveApproval(ApprovalDecisionWire::Allow))
            .unwrap()
            .0;
        block_terminal(&mut control);
        crate::tui::terminal_output::request_redraw();
        redraw(&mut terminal, &theme, &mut state).unwrap();
        assert!(state.pending_presentation.is_some());
        apply_ws_message(
            &mut state,
            &mut toast,
            Ok(approval_update_for_test("approval-B", 2)),
        )
        .await;
        resume_terminal(&control);
        while state.pending_presentation.is_some() {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            redraw(&mut terminal, &theme, &mut state).unwrap();
        }
        assert!(!state.interaction_presented());
        handle_terminal_event(&mut state, left_click(allow.x, allow.y), &mut toast)
            .await
            .unwrap();
        handle_terminal_event(
            &mut state,
            CrosstermEvent::Key(KeyEvent::from(KeyCode::Char('a'))),
            &mut toast,
        )
        .await
        .unwrap();
        assert!(calls.lock().unwrap().is_empty());
        loop {
            assert!(std::time::Instant::now() < deadline);
            drain_terminal(&mut master, &mut emitted);
            redraw(&mut terminal, &theme, &mut state).unwrap();
            if state.interaction_presented() {
                break;
            }
        }
        let allow = state
            .mouse_targets
            .borrow()
            .buttons
            .iter()
            .find(|(_, intent)| *intent == Intent::ResolveApproval(ApprovalDecisionWire::Allow))
            .unwrap()
            .0;
        handle_terminal_event(&mut state, left_click(allow.x, allow.y), &mut toast)
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), ["approval-B"]);
        assert!(state.transcript.pending_approvals.is_empty());
        server.abort();
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn stalled_error_screen_completes_without_a_dismiss_key() {
        use crate::tui::terminal_output::{
            install_test_output,
            tests::{block_terminal, private_terminal, resume_terminal, TerminalDrainer},
        };
        for osc_busy in [false, true] {
            let (master, slave) = private_terminal();
            let mut control = slave.try_clone().unwrap();
            let (_guard, output) = install_test_output(slave);
            let mut terminal = Terminal::with_options(
                CrosstermBackend::new(Output::default()),
                ratatui::TerminalOptions {
                    viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 12)),
                },
            )
            .unwrap();
            let mut release = None;
            let mut writer = None;
            if osc_busy {
                let (entered, observed) = std::sync::mpsc::sync_channel(1);
                let (finish, finished) = std::sync::mpsc::sync_channel(1);
                let output = output.clone();
                writer = Some(std::thread::spawn(move || {
                    output.osc52(
                        Duration::from_secs(5),
                        &tokio_util::sync::CancellationToken::new(),
                        |bytes| {
                            bytes.write_all(b"\x1b]52;c;")?;
                            entered.send(()).unwrap();
                            finished.recv_timeout(Duration::from_secs(5)).unwrap();
                            bytes.write_all(b"\x07")
                        },
                    )
                }));
                observed.recv_timeout(Duration::from_secs(2)).unwrap();
                release = Some(finish);
            } else {
                block_terminal(&mut control);
            }
            let (send, receive) = tokio::sync::mpsc::channel(1);
            let mut events = Box::pin(futures_util::stream::unfold(receive, |mut receive| async {
                receive.recv().await.map(|event| (event, receive))
            }));
            let theme = Theme::default();
            let waiting = wait_for_dismiss(
                &mut terminal,
                &theme,
                "ERROR-BEGIN\n\nERROR-COMPLETE",
                &mut events,
            );
            tokio::pin!(waiting);
            let observation_started = std::time::Instant::now();
            assert!(futures_util::poll!(&mut waiting).is_pending());
            let initial_poll_elapsed = observation_started.elapsed();
            if !osc_busy {
                assert!(
                    output.pending_frame_contains(b"ERROR-COMPLETE").unwrap(),
                    "error frame must retain an unwritten suffix before resume: {}",
                    output.diagnostic_snapshot()
                );
            }
            let drainer = TerminalDrainer::start(&master, Vec::new());
            if let Some(release) = release {
                release.send(()).unwrap();
                writer.take().unwrap().join().unwrap().unwrap();
            } else {
                resume_terminal(&control);
            }
            let completion_started = std::time::Instant::now();
            let completion_deadline = completion_started + Duration::from_secs(5);
            let mut last_gate = None;
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            let observation = tokio::time::timeout_at(
                tokio::time::Instant::from_std(completion_deadline),
                async {
                    loop {
                        poll.reset();
                        tokio::select! {
                            result = &mut waiting => panic!("dismissed without input: {result:?}"),
                            _ = poll.tick() => {
                                let marker = drainer.contains_bytes(b"ERROR-COMPLETE");
                                let redraw = crate::tui::terminal_output::needs_redraw();
                                let observed_at = std::time::Instant::now();
                                last_gate = Some((observed_at.duration_since(completion_started), marker, redraw));
                                if observed_at >= completion_deadline { break false; }
                                if marker && !redraw { break true; }
                            }
                        }
                    }
                },
            ).await;
            if !matches!(&observation, Ok(true)) {
                let owner = output.diagnostic_snapshot();
                let diagnostic_only_bytes_after_stop = drainer.finish();
                let question_mark_prefix = diagnostic_only_bytes_after_stop
                    .iter()
                    .take_while(|&&byte| byte == b'?')
                    .count();
                panic!(
                    "error frame incomplete or late: observation={observation:?}; osc_busy={osc_busy}, needs_redraw={}; initial_poll_elapsed={initial_poll_elapsed:?}; last_gate(elapsed,marker,redraw)={last_gate:?}; question_mark_prefix={question_mark_prefix} (prefix only, not total filler); owner_at_failure={owner}; bytes_collected_after_stop_DIAGNOSTIC_ONLY={diagnostic_only_bytes_after_stop:?}",
                    crate::tui::terminal_output::needs_redraw()
                );
            }
            let dismiss = if osc_busy {
                Err(std::io::Error::other("terminal input failed"))
            } else {
                Ok(CrosstermEvent::Key(KeyEvent::from(KeyCode::Char('x'))))
            };
            send.send(dismiss).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), &mut waiting)
                .await
                .unwrap()
                .unwrap();
            let _diagnostic_only_bytes_after_dismissal = drainer.finish();
        }
    }
    use crate::acp::state::{ConfigOptionCategory, ConfigOptionChoice, ConfigOptionDescriptor};
    use crate::daemon::Source;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use state::ScrollAnchor;

    fn test_state() -> StructuredViewState {
        let endpoint = DaemonEndpoint::new("http://127.0.0.1:8080".into(), None, Source::Env);
        let http = HttpClient::new(endpoint.clone()).unwrap();
        StructuredViewState::new("s-1".into(), endpoint, http, None)
    }

    fn composer_text(state: &StructuredViewState) -> String {
        state.composer.lines().join("\n")
    }

    #[tokio::test]
    async fn ctrl_x_sends_the_displayed_queue_ids_and_refreshes_the_mirror() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use crossterm::event::{KeyCode, KeyEvent};

        for (supports_scope, status) in [
            (true, StatusCode::NO_CONTENT),
            (true, StatusCode::INTERNAL_SERVER_ERROR),
            (false, StatusCode::NO_CONTENT),
        ] {
            let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let mut state = test_state();
            state.queue.push("shown".into());
            let mut remote = queue::QueueMirror::default();
            remote.push("shown".into());
            remote.push("from another client".into());
            let cleared = supports_scope && status.is_success();
            let rows = remote.entries()[usize::from(cleared)..].to_vec();
            let route = get(move || async move { Json(rows) })
                .head(|| async { [("aoe-queue-clear-scope", "ids")] });
            // Model a switch from a scope-aware reader to a legacy writer.
            let route = if supports_scope {
                route.patch(move |Json(body): Json<serde_json::Value>| async move {
                    sent.send(body).unwrap();
                    status
                })
            } else {
                route.delete(move || async move {
                    sent.send(serde_json::Value::Null).unwrap();
                    StatusCode::NO_CONTENT
                })
            };
            let app = Router::new().route("/api/sessions/s-1/queue", route);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            state.http = HttpClient::new(DaemonEndpoint::new(
                format!("http://{}", listener.local_addr().unwrap()),
                None,
                Source::Env,
            ))
            .unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            state.set_composer_text("keep this draft");
            let mut deadline = None;
            let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
            let result =
                handle_terminal_event(&mut state, CrosstermEvent::Key(key), &mut deadline).await;
            server.abort();
            let _ = server.await;

            assert!(!result.unwrap());
            if supports_scope {
                assert_eq!(
                    requests.try_recv().unwrap(),
                    serde_json::json!({"remove_ids":["test-0"]})
                );
            }
            assert!(requests.try_recv().is_err());
            let expected = if cleared {
                vec!["from another client"]
            } else {
                vec!["shown", "from another client"]
            };
            assert_eq!(
                state
                    .queue
                    .entries()
                    .iter()
                    .map(|row| row.entry.text.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(composer_text(&state), "keep this draft");
            let toast = state.toast.unwrap();
            assert_eq!(matches!(toast.kind, ToastKind::Error), !cleared);
            if !supports_scope {
                assert!(toast.text.contains("upgrade or restart"));
            }
        }
    }

    #[tokio::test]
    async fn a_restored_prompt_reuses_its_id_when_submitted_again() {
        use axum::response::IntoResponse;
        use axum::{body::Body, http::StatusCode, routing, Json, Router};
        use crossterm::event::{KeyCode, KeyEvent};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            Source::Env,
        );
        let http = HttpClient::new(endpoint.clone()).unwrap();
        let mut state = StructuredViewState::new("s-1".into(), endpoint, http, None);
        let (submissions, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post = move |Json(req): Json<crate::acp::protocol::PromptRequest>| {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            submissions.send(req).unwrap();
            async move {
                if attempt == 0 || attempt == 2 {
                    (
                        StatusCode::ACCEPTED,
                        Body::from_stream(futures_util::stream::once(async {
                            Err::<String, _>(std::io::Error::other("reply disconnected"))
                        })),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "disposition": "replayed", "outcome": "delivered",
                        })),
                    )
                        .into_response()
                }
            }
        };
        let app = Router::new()
            .route("/api/sessions/s-1/acp/prompt", routing::post(post))
            .route(
                "/api/sessions/s-1/queue",
                routing::get(|| async { Json(Vec::<QueuedPromptView>::new()) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let mut deadline = None;
        let key = |code| CrosstermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let enter = key(KeyCode::Enter);
        state.set_composer_text("retry this");
        handle_terminal_event(&mut state, enter.clone(), &mut deadline)
            .await
            .unwrap();
        assert_eq!(composer_text(&state), "retry this");
        let first = observed
            .try_recv()
            .unwrap()
            .prompt_id
            .expect("a submission carries an id");

        state.queue.push("queued prompt".into());
        for restore in [KeyCode::Esc, KeyCode::Down] {
            for (input, expected) in [
                (KeyCode::Home, "retry this"),
                (KeyCode::Up, "queued prompt"),
                (KeyCode::Char('!'), "queued prompt!"),
                (restore, "retry this"),
            ] {
                handle_terminal_event(&mut state, key(input), &mut deadline)
                    .await
                    .unwrap();
                assert_eq!(composer_text(&state), expected);
            }
        }

        assert!(state.confirm_presentation(state.interaction_revision));
        handle_terminal_event(&mut state, enter.clone(), &mut deadline)
            .await
            .unwrap();
        assert_eq!(
            observed.try_recv().unwrap().prompt_id.as_deref(),
            Some(first.as_str())
        );
        assert!(!state.in_flight);
        assert!(composer_text(&state).is_empty());

        state.set_composer_text("retry this");
        assert!(state.confirm_presentation(state.interaction_revision));
        handle_terminal_event(&mut state, enter.clone(), &mut deadline)
            .await
            .unwrap();
        let fresh = observed.try_recv().unwrap().prompt_id.unwrap();
        assert_ne!(fresh, first);
        assert_eq!(composer_text(&state), "retry this");

        for input in [KeyCode::Char('!'), KeyCode::Backspace, KeyCode::Enter] {
            assert!(state.confirm_presentation(state.interaction_revision));
            handle_terminal_event(&mut state, key(input), &mut deadline)
                .await
                .unwrap();
        }
        let edited = observed.try_recv().unwrap();
        assert_eq!(edited.text, "retry this");
        assert_ne!(edited.prompt_id.unwrap(), fresh);
        server.abort();
    }

    #[test]
    fn expire_toast_clears_an_elapsed_toast_without_the_sleep_arm() {
        let mut state = test_state();
        let mut deadline = None;
        set_toast(&mut state, &mut deadline, "old".into(), ToastKind::Error);
        assert!(!expire_toast(&mut state, &mut deadline), "not yet elapsed");
        assert!(state.toast.is_some());
        deadline = Some(Instant::now() - Duration::from_millis(1));
        assert!(expire_toast(&mut state, &mut deadline));
        assert!(state.toast.is_none());
        assert_eq!(deadline, None);
    }

    /// A state with a live socket, which the working animation requires.
    fn live_state() -> StructuredViewState {
        let mut state = test_state();
        state.ws = Some(crate::acp::client::WsHandle::for_test());
        state
    }

    #[tokio::test]
    async fn working_view_wakes_on_the_spinner_frame() {
        let mut state = live_state();
        assert_eq!(next_wake(&state, None), None, "an idle view never wakes");

        state.transcript.turn_active = true;
        let wake = next_wake(&state, None).expect("a working view repaints");
        assert!(
            wake.saturating_duration_since(Instant::now()) <= WORKING_FRAME,
            "the spinner frame is due within one interval"
        );

        state.transcript.turn_active = false;
        state.transcript.background_agent_active = true;
        assert!(
            next_wake(&state, None).is_some(),
            "a background sub-agent animates too"
        );
    }

    /// A disconnect leaves the transcript's turn flags set; the view must still
    /// stop repainting for an animation with nothing live behind it.
    #[tokio::test]
    async fn a_disconnect_stops_the_working_animation() {
        let mut state = live_state();
        state.transcript.turn_active = true;
        assert!(next_wake(&state, None).is_some(), "a live turn animates");

        state.ws = None;
        assert_eq!(
            next_wake(&state, None),
            None,
            "a dropped socket holds no frame"
        );
    }

    /// A pass that paints nothing must hand on the boundary it found. Parking
    /// the frame on `now` would let a stream of such passes starve the spinner.
    #[test]
    fn the_working_frame_stays_on_its_boundary() {
        let origin = *FRAME_ORIGIN;
        let boundary = origin + WORKING_FRAME * 10;
        assert_eq!(next_working_frame(boundary), origin + WORKING_FRAME * 11);
        assert_eq!(
            next_working_frame(boundary + Duration::from_millis(119)),
            origin + WORKING_FRAME * 11,
            "a pass inside the window keeps the boundary"
        );
        assert_eq!(
            next_working_frame(boundary + WORKING_FRAME),
            origin + WORKING_FRAME * 12,
            "an elapsed window moves to the next boundary"
        );
    }

    #[test]
    fn repaint_due_only_when_the_previous_deadline_elapsed() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert!(!repaint_due(None, now));
        assert!(!repaint_due(Some(later), now));
        assert!(repaint_due(Some(now), now));
        assert!(repaint_due(Some(now), later));
    }

    #[test]
    fn plugin_poll_stops_only_for_unauthorized() {
        assert!(!should_retry_plugin_ui_poll(&HttpError::Unauthorized));
        assert!(should_retry_plugin_ui_poll(&HttpError::Server {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            body: "locked".into(),
        }));
    }

    #[test]
    fn pane_scroll_up_from_the_bottom_sentinel_moves() {
        let mut state = test_state();
        // A render of 40 wrapped rows in a 10-row panel.
        state.last_pane_scroll_max.set(30);
        apply_pane_scroll(&mut state, i32::MAX);
        assert_eq!(state.pane_scroll, u16::MAX, "G sticks to the bottom");
        // One line up must land just above the bottom, not at `MAX - 1` (which
        // the renderer would clamp straight back to the bottom).
        apply_pane_scroll(&mut state, -1);
        assert_eq!(state.pane_scroll, 29);
        apply_pane_scroll(&mut state, -10);
        assert_eq!(state.pane_scroll, 19);
        // Scrolling back down past the max re-arms the stick-to-bottom sentinel.
        apply_pane_scroll(&mut state, 11);
        assert_eq!(state.pane_scroll, u16::MAX);
        apply_pane_scroll(&mut state, i32::MIN);
        assert_eq!(state.pane_scroll, 0, "g jumps to the top");
        apply_pane_scroll(&mut state, -5);
        assert_eq!(state.pane_scroll, 0, "saturates at the top");
    }

    #[test]
    fn leaving_the_view_closes_the_pane_overlay() {
        // Ctrl+Q out of an embedded view hands the keyboard back to the home
        // list, but the overlay is drawn on focus alone, so leaving it up
        // painted an unclosable modal over the preview.
        let mut state = test_state();
        state.focus = Focus::Pane;
        state.close_plugin_pane();
        assert_eq!(state.focus, Focus::Transcript);
        // Any other focus is left alone.
        state.focus = Focus::Composer;
        state.close_plugin_pane();
        assert_eq!(state.focus, Focus::Composer);
    }

    #[test]
    fn paste_inserts_at_caret_and_focuses_composer() {
        // (draft, pasted, composer text after, mention picker opens)
        for (draft, pasted, want, mention) in [
            ("", "hello world", "hello world", false),
            ("", "one\r\ntwo\rthree", "one\ntwo\nthree", false),
            (
                "fix this: ",
                "Error: thing broke",
                "fix this: Error: thing broke",
                false,
            ),
            ("", "look at @src", "look at @src", true),
        ] {
            let mut state = test_state();
            state.focus = Focus::Transcript;
            state.composer.insert_str(draft);
            paste_into_composer(&mut state, pasted);
            assert_eq!(composer_text(&state), want);
            assert_eq!(state.focus, Focus::Composer);
            assert_eq!(state.mention.is_some(), mention, "{pasted:?}");
        }
    }

    #[test]
    fn paste_keeps_modal_approval_focus_and_saves_draft() {
        let mut state = test_state();
        state
            .transcript
            .pending_approvals
            .push(reducer::PendingApproval {
                nonce: "approval-1".into(),
                title: "Read file".into(),
                kind: "read".into(),
                args: r#"{"path":"src/lib.rs"}"#.into(),
                destructive: false,
                options: Vec::new(),
                choice: false,
            });
        state.reconcile_selection();
        assert_eq!(state.focus, Focus::Approval);

        paste_into_composer(&mut state, "draft for later");

        assert_eq!(composer_text(&state), "draft for later");
        assert_eq!(state.focus, Focus::Approval);
    }

    use crate::acp::approvals::{ApprovalOption, ApprovalOptionKind};

    fn pending_approval(choice: bool, options: Vec<ApprovalOption>) -> reducer::PendingApproval {
        reducer::PendingApproval {
            nonce: "approval-1".into(),
            title: "Pick a plan".into(),
            kind: "other".into(),
            args: "{}".into(),
            destructive: false,
            options,
            choice,
        }
    }

    fn answer_options(kind: ApprovalOptionKind) -> Vec<ApprovalOption> {
        ["Alpha", "Bravo"]
            .iter()
            .enumerate()
            .map(|(i, name)| ApprovalOption {
                option_id: format!("choice-{i}"),
                name: (*name).into(),
                kind,
            })
            .collect()
    }

    /// Dismissing an answer list must cancel, never deny: a deny is
    /// resolved by kind server-side, so on a reject-kind answer list it
    /// would send the first option as the user's answer. See #3741.
    #[test]
    fn decision_keys_mean_different_things_on_an_answer_list() {
        let allow_list = pending_approval(true, answer_options(ApprovalOptionKind::AllowOnce));
        let reject_list = pending_approval(true, answer_options(ApprovalOptionKind::RejectOnce));
        let plain = pending_approval(false, Vec::new());
        // Flagged a choice, but with nothing to render: the trio stands.
        let empty = pending_approval(true, Vec::new());

        for list in [&allow_list, &reject_list] {
            assert!(matches!(
                approval_key_outcome(list, ApprovalDecisionWire::Deny),
                ApprovalKeyOutcome::Resolve(ApprovalDecisionWire::Cancelled)
            ));
            for key in [
                ApprovalDecisionWire::Allow,
                ApprovalDecisionWire::AllowAlways,
            ] {
                assert!(matches!(
                    approval_key_outcome(list, key),
                    ApprovalKeyOutcome::OpenPicker
                ));
            }
        }

        for approval in [&plain, &empty] {
            for key in [
                ApprovalDecisionWire::Allow,
                ApprovalDecisionWire::AllowAlways,
                ApprovalDecisionWire::Deny,
            ] {
                assert!(
                    matches!(
                        approval_key_outcome(approval, key),
                        ApprovalKeyOutcome::Resolve(resolved) if resolved == key
                    ),
                    "{key:?} must pass through unchanged"
                );
            }
        }
    }

    /// A question option list becomes a picker whose rows submit the
    /// agent's own `option_id`, not an allow-once guess. See #3741.
    #[test]
    fn approval_option_picker_submits_the_agents_option_ids() {
        let pending = pending_approval(true, answer_options(ApprovalOptionKind::AllowOnce));
        let picker = approval_option_picker(&pending);
        assert!(picker.title.contains("Pick a plan"));
        assert_eq!(
            picker.options,
            vec![
                ("choice-0".to_string(), "Alpha".to_string()),
                ("choice-1".to_string(), "Bravo".to_string()),
            ]
        );
        match picker.purpose {
            ChoicePurpose::Approval { nonce } => assert_eq!(nonce, "approval-1"),
            _ => panic!("expected approval purpose"),
        }
    }

    fn mode(id: &str, name: &str) -> crate::acp::state::ModeInfo {
        crate::acp::state::ModeInfo {
            id: id.into(),
            name: name.into(),
            description: None,
        }
    }

    fn config_option(
        id: &str,
        name: &str,
        category: ConfigOptionCategory,
        current: &str,
        values: &[&str],
    ) -> ConfigOptionDescriptor {
        ConfigOptionDescriptor {
            id: id.into(),
            name: name.into(),
            description: None,
            category,
            current_value: current.into(),
            options: values
                .iter()
                .map(|v| ConfigOptionChoice {
                    value: (*v).into(),
                    name: (*v).into(),
                    description: None,
                })
                .collect(),
        }
    }

    #[test]
    fn toggle_picker_rows_carry_the_flipped_value_for_on_off_model_config_options() {
        let mut state = test_state();
        open_toggle_picker(&mut state);
        assert!(state.choice.is_none(), "no advertised toggles: no-op");

        let model_config = || ConfigOptionCategory::Other("model_config".into());
        state.transcript.config_options = vec![
            config_option(
                "model",
                "Model",
                ConfigOptionCategory::Model,
                "a",
                &["a", "b"],
            ),
            config_option("fast", "Fast mode", model_config(), "off", &["on", "off"]),
            config_option(
                "ultracode",
                "Ultracode",
                model_config(),
                "on",
                &["off", "on"],
            ),
            config_option("tier", "Tier", model_config(), "std", &["std", "pro"]),
            config_option(
                "beta",
                "Beta",
                ConfigOptionCategory::Other("misc".into()),
                "off",
                &["on", "off"],
            ),
        ];
        open_toggle_picker(&mut state);
        let picker = state.choice.as_ref().expect("picker open");
        assert!(matches!(picker.purpose, ChoicePurpose::Toggle));
        assert_eq!(
            picker.options,
            vec![
                (
                    "fast=on".to_string(),
                    "Fast mode: off (Enter turns on)".to_string()
                ),
                (
                    "ultracode=off".to_string(),
                    "Ultracode: on (Enter turns off)".to_string()
                ),
            ]
        );
    }

    /// The daemon answers a pick with 202, so the adapter's rejection only
    /// arrives on a later frame: one error toast, value display untouched.
    #[tokio::test]
    async fn a_rejected_toggle_pick_toasts_once_and_keeps_the_confirmed_value() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName, Event};
        let model_config = ConfigOptionCategory::Other("model_config".into());
        let mut acp = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        acp.apply_event(
            1,
            Event::ConfigOptionsUpdated {
                options: vec![config_option(
                    "ultracode",
                    "Ultracode",
                    model_config,
                    "off",
                    &["on", "off"],
                )],
            },
        )
        .unwrap();
        let frame = |acp: &AcpState, seq| {
            Ok(WsMessage::ReducedState {
                seq,
                state: Box::new(acp.clone()),
                unchanged: Vec::new(),
            })
        };
        let mut state = test_state();
        let mut deadline = None;
        apply_ws_message(&mut state, &mut deadline, frame(&acp, 1)).await;
        assert!(state.toast.is_none());

        acp.apply_event(
            2,
            Event::ConfigOptionSwitchFailed {
                config_id: "ultracode".into(),
                value: "on".into(),
                reason: "not on this model".into(),
            },
        )
        .unwrap();
        apply_ws_message(&mut state, &mut deadline, frame(&acp, 2)).await;
        let toast = state.toast.take().expect("rejection toasted");
        assert!(matches!(toast.kind, ToastKind::Error));
        assert_eq!(
            toast.text,
            "Ultracode could not switch to on: not on this model"
        );
        assert_eq!(state.transcript.config_options[0].current_value, "off");

        apply_ws_message(&mut state, &mut deadline, frame(&acp, 3)).await;
        assert!(state.toast.is_none(), "the same failure is not re-toasted");
    }

    #[tokio::test]
    async fn apply_ws_message_reports_only_a_turn_end() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        let acp = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let frame = |seq| {
            Ok(WsMessage::ReducedState {
                seq,
                state: Box::new(acp.clone()),
                unchanged: Vec::new(),
            })
        };
        let mut state = test_state();
        let mut deadline = None;
        assert!(!apply_ws_message(&mut state, &mut deadline, frame(1)).await);
        state.transcript.turn_active = true;
        assert!(apply_ws_message(&mut state, &mut deadline, frame(2)).await);
        assert!(!apply_ws_message(&mut state, &mut deadline, frame(3)).await);
    }

    #[test]
    fn mode_picker_opens_preselecting_current_mode() {
        let mut state = test_state();
        state.transcript.available_modes = vec![mode("default", "Default"), mode("plan", "Plan")];
        state.transcript.current_mode = Some("plan".into());
        open_mode_picker(&mut state);
        let picker = state.choice.as_ref().expect("picker open");
        assert_eq!(picker.selected, 1, "current mode preselected");
        assert_eq!(picker.options[1].0, "plan");
        assert!(matches!(picker.purpose, ChoicePurpose::Mode));

        let mut state = test_state();
        open_mode_picker(&mut state);
        assert!(state.choice.is_none(), "no advertised modes: no-op");
    }

    fn select_question(
        field_key: &str,
        title: &str,
        required: bool,
        options: &[&str],
    ) -> crate::acp::elicitations::ElicitationQuestion {
        crate::acp::elicitations::ElicitationQuestion {
            field_key: field_key.into(),
            title: Some(title.into()),
            description: None,
            required,
            kind: crate::acp::elicitations::ElicitationFieldKind::SingleSelect,
            options: options
                .iter()
                .map(|o| crate::acp::elicitations::ElicitationOption {
                    value: o.to_string(),
                    label: o.to_string(),
                    description: None,
                    preview: None,
                })
                .collect(),
            min_items: None,
            max_items: None,
            min_length: None,
            max_length: None,
            pattern: None,
            format: None,
            minimum: None,
            maximum: None,
            default: None,
        }
    }

    fn free_text_question(
        field_key: &str,
        required: bool,
    ) -> crate::acp::elicitations::ElicitationQuestion {
        let mut q = select_question(field_key, "custom", required, &[]);
        q.kind = crate::acp::elicitations::ElicitationFieldKind::FreeText;
        q
    }

    /// Correlation-id fixture for the elicitation tests. The field is
    /// named `nonce` on the wire but is a server-generated correlation
    /// id, not cryptographic material; building it at runtime keeps
    /// CodeQL's hard-coded-crypto-nonce heuristic from flagging a test
    /// literal (same dodge as the approvals reducer test).
    fn test_nonce() -> String {
        format!("elicitation-correlation-{}", std::process::id())
    }

    fn pending(
        nonce: &str,
        questions: Vec<crate::acp::elicitations::ElicitationQuestion>,
    ) -> crate::tui::structured_view::reducer::PendingElicitation {
        crate::tui::structured_view::reducer::PendingElicitation {
            nonce: nonce.into(),
            message: "Pick one".into(),
            kind: crate::acp::elicitations::ElicitationKind::Form { questions },
        }
    }

    fn pending_url(nonce: &str) -> crate::tui::structured_view::reducer::PendingElicitation {
        crate::tui::structured_view::reducer::PendingElicitation {
            nonce: nonce.into(),
            message: "Sign in".into(),
            kind: crate::acp::elicitations::ElicitationKind::Url {
                url: "https://example.com/auth?x=1".into(),
                elicitation_id: "el-1".into(),
            },
        }
    }

    #[test]
    #[serial_test::serial]
    fn url_picker_never_opens_itself_and_resolves_by_choice() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("opened");
        std::env::set_var("AOE_OPEN_URL_TO", &log);
        let mut state = test_state();
        let mut deadline = None;
        state
            .transcript
            .pending_elicitations
            .push(pending_url("n-1"));
        start_elicitation_answer(&mut state, &mut deadline);
        assert!(!log.exists(), "showing the card must not open the link");
        let picker = state.choice.as_ref().expect("picker open");
        let ChoicePurpose::ElicitationUrl { url, .. } = &picker.purpose else {
            panic!("expected url purpose");
        };
        assert_eq!(url, "https://example.com/auth?x=1");
        let url = url.clone();

        let accept = url_resolution(&mut state, &mut deadline, "n-1", URL_OPEN, &url);
        assert!(matches!(accept, Some(ElicitationResolution::Open)));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("{url}\n"));

        let decline = url_resolution(&mut state, &mut deadline, "n-1", "decline", &url);
        assert!(matches!(decline, Some(ElicitationResolution::Decline)));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);

        // A non-http link is refused before any opener runs.
        let refused = url_resolution(
            &mut state,
            &mut deadline,
            "n-2",
            URL_OPEN,
            "file:///etc/passwd",
        );
        assert!(refused.is_none());
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        std::env::remove_var("AOE_OPEN_URL_TO");
    }

    #[test]
    #[serial_test::serial]
    fn failed_open_toasts_and_leaves_the_elicitation_pending() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be opened for append, so the open fails.
        std::env::set_var("AOE_OPEN_URL_TO", dir.path());
        let mut state = test_state();
        let mut deadline = None;
        state
            .transcript
            .pending_elicitations
            .push(pending_url("n-1"));
        let resolution = url_resolution(
            &mut state,
            &mut deadline,
            "n-1",
            URL_OPEN,
            "https://example.com",
        );
        std::env::remove_var("AOE_OPEN_URL_TO");
        assert!(resolution.is_none());
        assert_eq!(state.transcript.pending_elicitations.len(), 1);
        assert!(state
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("open failed")));
    }

    #[test]
    #[serial_test::serial]
    fn stale_url_picker_does_not_open_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        let mut state = test_state();
        let mut deadline = None;
        state
            .transcript
            .pending_elicitations
            .push(pending_url("n-1"));
        start_elicitation_answer(&mut state, &mut deadline);
        state.transcript.resolve_elicitation_locally("n-1");
        let resolution = pending_url_resolution(
            &mut state,
            &mut deadline,
            "n-1",
            URL_OPEN,
            "https://example.com",
        );
        assert!(resolution.is_none());
        assert_eq!(hook.opened(), 0);
        assert!(state.choice.is_none());
        assert!(state
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("already answered")));
    }

    /// Picker open on a pending URL request, as after pressing `a`.
    fn open_url_picker(state: &mut StructuredViewState) {
        state
            .transcript
            .pending_elicitations
            .push(pending_url("n-1"));
        start_elicitation_answer(state, &mut None);
        assert!(state.choice.is_some());
    }

    /// Nothing listens on the endpoint, so the HTTP the arms attempt fails at once.
    fn offline_state() -> StructuredViewState {
        let mut state = test_state();
        state.endpoint = DaemonEndpoint::new("http://127.0.0.1:1".into(), None, Source::Env);
        state
    }

    fn reduced_state_frame() -> Result<WsMessage, WsError> {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        Ok(WsMessage::ReducedState {
            seq: 1,
            state: Box::new(AcpState::new(
                AcpSessionId("s-1".into()),
                AgentName("claude".into()),
                None,
            )),
            unchanged: Vec::new(),
        })
    }

    /// Points the URL opener at a log file until dropped, so a regression
    /// that reaches the opener writes there instead of launching a browser.
    struct OpenHook(std::path::PathBuf);

    impl OpenHook {
        fn new(dir: &tempfile::TempDir) -> Self {
            let log = dir.path().join("opened");
            std::env::set_var("AOE_OPEN_URL_TO", &log);
            Self(log)
        }

        fn opened(&self) -> usize {
            std::fs::read_to_string(&self.0).map_or(0, |log| log.lines().count())
        }
    }

    impl Drop for OpenHook {
        fn drop(&mut self) {
            std::env::remove_var("AOE_OPEN_URL_TO");
        }
    }

    /// Spends tokio's per-poll budget without yielding, so a ready `recv()`
    /// polled once reports pending, as it can mid-burst.
    async fn exhaust_coop_budget() {
        use futures_util::FutureExt;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        // try_send spends no budget; the awaited recv does.
        tx.try_send(()).unwrap();
        while rx.recv().now_or_never().is_some() {
            tx.try_send(()).unwrap();
        }
    }

    /// Enter on the picker's Open row.
    async fn press_open(state: &mut StructuredViewState) {
        accept_choice(state, &mut None).await;
    }

    fn assert_open_refused(state: &StructuredViewState, hook: &OpenHook) {
        assert_eq!(hook.opened(), 0, "no open attempt while stale");
        assert!(state.choice.is_some(), "picker stays open");
        assert!(state
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("waiting for session state")));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_open_keeps_the_picker_while_stale_then_proceeds_when_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        let mut state = offline_state();
        let mut deadline = None;
        apply_ws_message(&mut state, &mut deadline, reduced_state_frame()).await;
        open_url_picker(&mut state);

        // A drop followed by a failed reconnect: stale, picker preserved.
        apply_ws_message(&mut state, &mut deadline, Err(WsError::Transport)).await;
        assert!(!state.snapshot_fresh);
        press_open(&mut state).await;
        assert_open_refused(&state, &hook);

        // A fresh reduced state lets the same Enter reach the opener.
        apply_ws_message(&mut state, &mut deadline, reduced_state_frame()).await;
        assert!(state.snapshot_fresh);
        state.choice = None;
        open_url_picker(&mut state);
        press_open(&mut state).await;
        assert_eq!(hook.opened(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_open_retry_after_a_failed_post_does_not_relaunch_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        let mut state = offline_state();
        apply_ws_message(&mut state, &mut None, reduced_state_frame()).await;
        open_url_picker(&mut state);
        press_open(&mut state).await;
        assert_eq!(hook.opened(), 1);
        assert!(state.choice.is_none(), "the picker closed before the POST");
        assert_eq!(state.transcript.pending_elicitations.len(), 1);

        start_elicitation_answer(&mut state, &mut None);
        assert!(state.choice.is_some());
        press_open(&mut state).await;
        assert_eq!(hook.opened(), 1, "the retry only repeats the POST");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_open_applies_a_queued_disconnect_or_lag_first() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        for queued in [Err(WsError::Transport), Ok(WsMessage::Lagged)] {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let mut state = offline_state();
            state.ws = Some(crate::acp::client::WsHandle::for_test_with(rx));
            apply_ws_message(&mut state, &mut None, reduced_state_frame()).await;
            assert!(state.snapshot_fresh);
            open_url_picker(&mut state);

            // Queued before Enter, as the biased loop leaves it.
            tx.send(queued).await.unwrap();
            exhaust_coop_budget().await;
            press_open(&mut state).await;
            assert!(!state.snapshot_fresh);
            assert_open_refused(&state, &hook);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_open_refuses_after_a_ready_eof() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut state = offline_state();
        state.ws = Some(crate::acp::client::WsHandle::for_test_with(rx));
        apply_ws_message(&mut state, &mut None, reduced_state_frame()).await;
        assert!(state.snapshot_fresh);
        open_url_picker(&mut state);

        drop(tx);
        exhaust_coop_budget().await;
        press_open(&mut state).await;
        assert!(state.ws.is_none());
        assert!(!state.snapshot_fresh);
        assert_open_refused(&state, &hook);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_open_defers_when_the_drain_stops_before_the_queue_is_empty() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        // Keeps the pending URL request, so the picker survives the frame.
        let turn_frame = |seq| {
            let mut acp =
                AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
            acp.pending_elicitations = vec![crate::acp::elicitations::Elicitation {
                nonce: crate::acp::approvals::Nonce("n-1".into()),
                message: "Sign in".into(),
                title: None,
                description: None,
                tool_call_id: None,
                kind: crate::acp::elicitations::ElicitationKind::Url {
                    url: "https://example.com/auth?x=1".into(),
                    elicitation_id: "el-1".into(),
                },
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            }];
            Ok(WsMessage::ReducedState {
                seq,
                state: Box::new(acp),
                unchanged: Vec::new(),
            })
        };
        // (frames queued before the invalidation, whether a turn ends on the first)
        for (harmless, turn_ends) in [(0, true), (WS_COALESCE_MAX, false)] {
            let (tx, rx) = tokio::sync::mpsc::channel(WS_COALESCE_MAX + 4);
            let mut state = offline_state();
            state.ws = Some(crate::acp::client::WsHandle::for_test_with(rx));
            apply_ws_message(&mut state, &mut None, reduced_state_frame()).await;
            open_url_picker(&mut state);
            state.transcript.turn_active = turn_ends;
            for seq in 0..harmless.max(1) {
                tx.send(turn_frame(seq as u64 + 2)).await.unwrap();
            }
            tx.send(Err(WsError::Transport)).await.unwrap();
            exhaust_coop_budget().await;
            press_open(&mut state).await;
            assert!(state.snapshot_fresh, "the invalidation is still queued");
            assert_open_refused(&state, &hook);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn url_decline_works_while_stale() {
        let dir = tempfile::tempdir().unwrap();
        let hook = OpenHook::new(&dir);
        let mut state = offline_state();
        apply_ws_message(&mut state, &mut None, Err(WsError::Transport)).await;
        assert!(!state.snapshot_fresh);
        open_url_picker(&mut state);
        let picker = state.choice.as_mut().unwrap();
        picker.selected = picker
            .options
            .iter()
            .position(|(v, _)| v == "decline")
            .unwrap();

        press_open(&mut state).await;
        assert!(state.choice.is_none(), "decline resolves the picker");
        assert!(!state
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("waiting for session state")));
        assert_eq!(hook.opened(), 0);
    }

    #[test]
    fn url_elicitation_is_not_auto_presented_but_a_opens_it() {
        let mut state = test_state();
        let mut deadline = None;
        state
            .transcript
            .pending_elicitations
            .push(pending_url("n-1"));
        auto_present_elicitation(&mut state, &mut deadline);
        assert!(state.choice.is_none());
        assert!(state
            .toast
            .as_ref()
            .is_some_and(|t| t.text.contains("press a to review")));
        start_elicitation_answer(&mut state, &mut deadline);
        assert!(matches!(
            state.choice.as_ref().map(|c| &c.purpose),
            Some(ChoicePurpose::ElicitationUrl { .. })
        ));
    }

    #[test]
    fn answer_flow_opens_picker_for_single_select_form() {
        let mut state = test_state();
        let mut deadline = None;
        let expected_nonce = test_nonce();
        state.transcript.pending_elicitations.push(pending(
            &expected_nonce,
            vec![
                select_question("question_0", "Proceed?", true, &["Yes", "No"]),
                // The AskUserQuestion optional custom-answer box is skipped.
                free_text_question("question_0_custom", false),
                select_question("question_1", "Second?", true, &["C", "D"]),
            ],
        ));
        start_elicitation_answer(&mut state, &mut deadline);
        let picker = state.choice.as_ref().expect("picker open");
        assert!(picker.title.contains("Proceed?"));
        assert_eq!(picker.options.len(), 2);
        match &picker.purpose {
            ChoicePurpose::Elicitation {
                nonce,
                field_key,
                remaining,
                answers,
            } => {
                assert_eq!(nonce, &expected_nonce);
                assert_eq!(field_key, "question_0");
                // Later questions are asked in sequence.
                assert_eq!(remaining.len(), 1);
                assert_eq!(remaining[0].field_key, "question_1");
                assert!(answers.is_empty());
            }
            ChoicePurpose::Mode
            | ChoicePurpose::Toggle
            | ChoicePurpose::OpenLink
            | ChoicePurpose::ElicitationUrl { .. }
            | ChoicePurpose::Approval { .. } => {
                panic!("expected elicitation purpose")
            }
        }
    }

    #[test]
    fn answer_flow_punts_required_free_text_to_the_web() {
        let mut state = test_state();
        let mut deadline = None;
        state.transcript.pending_elicitations.push(pending(
            &test_nonce(),
            vec![free_text_question("question_0", true)],
        ));
        start_elicitation_answer(&mut state, &mut deadline);
        assert!(state.choice.is_none(), "unanswerable form must not open");
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("web form")),
            "user pointed at the web form"
        );
    }

    #[test]
    fn untitled_followup_question_gets_a_fallback_title() {
        let mut q = select_question("question_1", "ignored", true, &["A", "B"]);
        q.title = None;
        // Advancing to a later question passes an empty lead-in message.
        let picker = question_picker(
            test_nonce(),
            "",
            q,
            Vec::new(),
            std::collections::BTreeMap::new(),
        );
        assert!(
            picker.title.contains("Answer"),
            "blank picker title: {:?}",
            picker.title
        );
    }

    /// A titled question keeps the form's lead-in and its own detail as context,
    /// and each option carries the description the highlighted row shows. An
    /// agent that repeats the lead-in as the title must not print it twice.
    #[test]
    fn question_picker_carries_the_context_and_option_details_once() {
        let mut q = select_question("question_1", "Which store?", true, &["pg", "sqlite"]);
        q.description = Some("Both are supported today.".into());
        q.options[1].description = Some("No server to run.".into());
        let picker = question_picker(
            test_nonce(),
            "Choose where the new service keeps its data.",
            q,
            Vec::new(),
            std::collections::BTreeMap::new(),
        );
        let context = picker.context.as_deref().unwrap_or_default();
        assert!(
            context.contains("Choose where the new service"),
            "{context}"
        );
        assert!(context.contains("Both are supported today."), "{context}");
        assert_eq!(
            picker.details,
            [None, Some("No server to run.".to_string())],
            "a detail belongs to its own option"
        );

        let mut repeated = select_question("question_1", "Which store?", true, &["pg"]);
        repeated.description = None;
        let picker = question_picker(
            test_nonce(),
            "Which store?",
            repeated,
            Vec::new(),
            std::collections::BTreeMap::new(),
        );
        assert_eq!(
            picker.context, None,
            "the title already says it: {:?}",
            picker.context
        );
    }

    fn draw(state: &mut StructuredViewState) {
        state.reconcile_interaction_authority();
        let revision = state.interaction_revision;
        let theme = Theme::default();
        let backend = ratatui::backend::TestBackend::new(60, 20);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| {
                state.layout = Some(render::compute_layout(f.area(), state));
                render::render(f, f.area(), &theme, state, true);
            })
            .expect("draw");
        state.confirm_presentation(revision);
    }

    fn left_click(column: u16, row: u16) -> CrosstermEvent {
        CrosstermEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Each picker's rows, as drawn, take the highlight on hover (reporting a
    /// change only when it moves) and accept on click the way Enter would.
    /// The choice picker's click is `ChoicePick`, covered by the dispatcher.
    #[tokio::test]
    async fn picker_rows_follow_hover_and_accept_on_click() {
        let slash = || {
            let mut state = test_state();
            state.transcript.available_commands = ["compact", "clear", "cost"]
                .iter()
                .map(|name| crate::acp::state::AvailableCommand {
                    name: (*name).into(),
                    description: String::new(),
                    accepts_input: false,
                    input_hint: None,
                })
                .collect();
            state.composer.insert_str("/c");
            state
        };
        let mention = || {
            let mut state = test_state();
            state.file_index = FileIndex::Loaded {
                files: vec!["a.rs".into(), "b.rs".into(), "c.rs".into()],
                truncated: false,
            };
            state.composer.insert_str("@");
            refresh_mention(&mut state);
            state
        };
        let choice = || {
            let mut state = test_state();
            open_link_picker(
                &mut state,
                ["x", "y", "z"]
                    .iter()
                    .map(|l| (format!("https://{l}"), (*l).to_string()))
                    .collect(),
            );
            state
        };
        let selected = |state: &StructuredViewState, kind| match kind {
            PickerKind::Choice => state.choice.as_ref().map(|c| c.selected),
            PickerKind::Slash => Some(state.slash_selected),
            PickerKind::Mention => state.mention.as_ref().map(|m| m.selected),
        };
        let cases: [(PickerKind, &dyn Fn() -> StructuredViewState); 3] = [
            (PickerKind::Slash, &slash),
            (PickerKind::Mention, &mention),
            (PickerKind::Choice, &choice),
        ];
        for (kind, setup) in cases {
            let mut state = setup();
            draw(&mut state);
            let target = state.mouse_targets.borrow().picker.expect("picker drawn");
            assert_eq!((target.kind, target.first), (kind, 0));
            let (x, y) = (target.rows.x + 1, target.rows.y);
            assert!(handle_hover(&mut state, x, y + 1), "{kind:?}");
            assert_eq!(selected(&state, kind), Some(1), "{kind:?}");
            assert!(!handle_hover(&mut state, x + 1, y + 1), "{kind:?} same row");
            // The border row is not a row.
            assert!(!handle_hover(&mut state, x, target.area.y), "{kind:?}");
            assert_eq!(selected(&state, kind), Some(1), "{kind:?}");

            // The third row, as ranked on screen.
            let want = match kind {
                PickerKind::Slash => format!("/{} ", state.slash_matches()[2].name),
                PickerKind::Mention => format!(":file[{}] ", filtered_mention_files(&state)[2]),
                PickerKind::Choice => continue,
            };
            let mut deadline = None;
            handle_terminal_event(&mut state, left_click(x, y + 2), &mut deadline)
                .await
                .expect("click");
            assert_eq!(composer_text(&state), want, "{kind:?}");
            assert!(state.mention.is_none(), "{kind:?}");
        }
    }

    /// Approval buttons paint under the pointer without moving focus or the
    /// selection, and go inert while a choice picker owns the keyboard.
    #[test]
    fn approval_buttons_hover_is_visual_only() {
        let mut state = test_state();
        state
            .transcript
            .pending_approvals
            .push(pending_approval(false, Vec::new()));
        state.reconcile_selection();
        state.focus = Focus::Composer;
        draw(&mut state);
        let buttons = state.mouse_targets.borrow().buttons.clone();
        let intents: Vec<_> = buttons.iter().map(|(_, i)| i.clone()).collect();
        assert_eq!(
            intents,
            vec![
                Intent::ResolveApproval(ApprovalDecisionWire::Allow),
                Intent::ResolveApproval(ApprovalDecisionWire::AllowAlways),
                Intent::ResolveApproval(ApprovalDecisionWire::Deny),
                Intent::CancelInFlight,
            ]
        );
        let deny = buttons[2].0;
        assert!(handle_hover(&mut state, deny.x, deny.y));
        assert_eq!(state.hover.current(), Some(deny));
        assert!(!handle_hover(&mut state, deny.right() - 1, deny.y));
        assert_eq!(state.focus, Focus::Composer);
        assert!(handle_hover(&mut state, 0, 0));
        assert_eq!(state.hover.current(), None);

        state.choice = Some(approval_option_picker(&pending_approval(
            true,
            answer_options(ApprovalOptionKind::AllowOnce),
        )));
        draw(&mut state);
        assert!(state.mouse_targets.borrow().buttons.is_empty());
    }

    /// A daemon whose replay endpoint serves `last` one-chunk events, one row
    /// each, paged like `?before=`, with the query of every call recorded.
    async fn history_server(
        last: u64,
    ) -> (
        StructuredViewState,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        history_server_of(last, chunk_event).await
    }

    fn chunk_event(seq: u64) -> crate::acp::state::Event {
        crate::acp::state::Event::AgentMessageChunk {
            text: format!("m{seq}"),
            message_id: None,
        }
    }

    /// [`history_server`] serving `event(seq)` at each seq.
    async fn history_server_of(
        last: u64,
        event: fn(u64) -> crate::acp::state::Event,
    ) -> (
        StructuredViewState,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use crate::acp::protocol::ReplayResponse;
        use crate::acp::transcript::TranscriptModel;
        use axum::{extract::RawQuery, routing::get, Json, Router};

        let queries = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = queries.clone();
        let app = Router::new().route(
            "/api/sessions/{id}/acp/replay",
            get(move |RawQuery(query): RawQuery| {
                let seen = seen.clone();
                async move {
                    let query = query.unwrap_or_default();
                    let param = |name: &str| {
                        query
                            .split('&')
                            .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
                            .and_then(|v| v.parse::<u64>().ok())
                    };
                    let (before, limit) = (param("before").unwrap(), param("limit").unwrap());
                    seen.lock().unwrap().push(query);
                    let high = before.saturating_sub(1).min(last);
                    let low = (high + 1).saturating_sub(limit).max(1);
                    let mut model = TranscriptModel::new();
                    for seq in low..=high {
                        model.apply_event(seq, &event(seq));
                    }
                    Json(ReplayResponse {
                        frames: Vec::new(),
                        lost: false,
                        highest_seq: last,
                        lowest_seq: Some(1),
                        next_cursor: Some(low),
                        has_more: low > 1,
                        rows: Some(model.rows().to_vec()),
                        history_identity: None,
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = DaemonEndpoint::new(
            format!("http://{}", listener.local_addr().unwrap()),
            None,
            Source::Env,
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = HttpClient::new(endpoint.clone()).unwrap();
        (
            StructuredViewState::new("s-1".into(), endpoint, http, None),
            queries,
            server,
        )
    }

    fn row_ids(state: &StructuredViewState) -> Vec<String> {
        state
            .transcript
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect()
    }

    fn chunk_row(seq: u64) -> crate::acp::transcript::TranscriptRow {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        model.apply_event(
            seq,
            &crate::acp::state::Event::AgentMessageChunk {
                text: format!("m{seq}"),
                message_id: None,
            },
        );
        model.rows()[0].clone()
    }

    fn page_up() -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn scrolling_to_the_top_pages_older_rows_in_front_until_history_ends() {
        let (mut state, queries, server) = history_server(2300).await;
        assert_eq!(load_tail_rows(&mut state).await, None);
        assert_eq!(state.transcript.rows().len(), 1000);
        assert_eq!(row_ids(&state)[0], "msg-1301");
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (1301, true)
        );
        assert_eq!(
            queries.lock().unwrap().len(),
            1,
            "one bounded read, no walk from seq 0"
        );

        let mut deadline = None;
        // Away from the top, a scroll step loads nothing.
        state.last_scroll_max.set(50);
        state.scroll_offset.set(40);
        handle_terminal_event(&mut state, page_up(), &mut deadline)
            .await
            .unwrap();
        assert_eq!(queries.lock().unwrap().len(), 1);

        // Reaching the top loads the next page in front, anchored on the row
        // that was at the top of the pane.
        state.scroll_offset.set(0);
        let top = ScrollAnchor {
            group: "g1".into(),
            row: 0,
            pane_row: 0,
            text: "m1301".into(),
        };
        state.note_top_row(None, Some(top.clone()));
        handle_terminal_event(&mut state, page_up(), &mut deadline)
            .await
            .unwrap();
        let ids = row_ids(&state);
        assert_eq!(
            (ids.len(), ids[0].as_str(), ids[1000].as_str()),
            (2000, "msg-301", "msg-1301")
        );
        assert_eq!(state.take_scroll_anchor(), Some(top));
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (301, true)
        );

        handle_terminal_event(&mut state, page_up(), &mut deadline)
            .await
            .unwrap();
        let ids = row_ids(&state);
        let want: Vec<String> = (1..=2300).map(|seq| format!("msg-{seq}")).collect();
        assert_eq!(ids, want, "every page lands in seq order");
        assert!(!state.transcript.has_more_older);

        // Nothing is left to ask for.
        handle_terminal_event(&mut state, page_up(), &mut deadline)
            .await
            .unwrap();
        assert_eq!(queries.lock().unwrap().len(), 3);
        server.abort();
    }

    /// A scroll that reaches the top before any frame paints it anchors the older
    /// page on the first held row, not on the row the last frame had on top.
    #[tokio::test]
    async fn reaching_the_top_anchors_the_older_page_on_the_first_row() {
        let (mut state, _queries, server) = history_server(1500).await;
        load_tail_rows(&mut state).await;
        state.scroll_offset.set(0);
        draw(&mut state);
        state.anchor_scroll_to_top_line();
        let head = state.take_scroll_anchor();
        assert!(head.is_some());
        state.scroll_offset.set(3);
        draw(&mut state);
        handle_terminal_event(&mut state, page_up(), &mut None)
            .await
            .unwrap();
        assert_eq!(state.transcript.rows().len(), 1500);
        assert_eq!(state.take_scroll_anchor(), head);
        server.abort();
    }

    #[tokio::test]
    async fn a_reader_stuck_to_the_bottom_is_not_anchored_by_an_older_page() {
        let (mut state, _queries, server) = history_server(1500).await;
        load_tail_rows(&mut state).await;
        let top = ScrollAnchor {
            group: "g1".into(),
            row: 0,
            pane_row: 0,
            text: "m501".into(),
        };
        state.note_top_row(Some(top.clone()), Some(top));
        state.scroll_offset.set(u16::MAX);
        load_older_rows(&mut state, &mut None).await;
        assert_eq!(state.take_scroll_anchor(), None);
        assert_eq!(state.transcript.rows().len(), 1500);
        server.abort();
    }

    #[tokio::test]
    async fn a_lag_rebuilds_from_one_bounded_read() {
        let (mut state, queries, server) = history_server(5000).await;
        state.transcript.merge_server_rows(vec![chunk_row(2)]);
        let mut deadline = None;
        apply_ws_message(&mut state, &mut deadline, Ok(WsMessage::Lagged)).await;
        let ids = row_ids(&state);
        assert_eq!((ids.len(), ids[0].as_str()), (1000, "msg-4001"));
        assert!(state.transcript.has_more_older);
        let queries = queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert!(
            queries[0].contains(&format!("before={}", u64::MAX)),
            "{queries:?}"
        );
        assert!(!queries[0].contains("since="), "{queries:?}");
        server.abort();
    }

    #[test]
    fn a_failed_lag_reload_keeps_older_history_pageable() {
        let mut t = reducer::AcpTranscript::new("s");
        t.merge_server_rows(vec![chunk_row(2)]);
        t.drop_rows();
        reconcile_snapshot_rows(&mut t, vec![chunk_row(9), chunk_row(10)], 10, 8);
        assert_eq!((t.oldest_seq, t.has_more_older), (9, true));
    }

    #[tokio::test]
    async fn a_bounded_reset_snapshot_drops_held_rows_and_keeps_them_otherwise() {
        let (mut state, queries, server) = history_server(2500).await;
        let snapshot = |has_more_history| {
            Ok(WsMessage::TranscriptSnapshot {
                rows: vec![chunk_row(2499), chunk_row(2500)],
                seq: 2500,
                base_seq: 2498,
                has_more_history,
            })
        };
        let mut deadline = None;

        // Without the flag the rows held stay and the server is not asked.
        state.transcript.merge_server_rows(vec![chunk_row(2)]);
        apply_ws_message(&mut state, &mut deadline, snapshot(false)).await;
        assert_eq!(row_ids(&state), ["msg-2", "msg-2499", "msg-2500"]);
        assert!(queries.lock().unwrap().is_empty());

        // With it they go, and the tail takes their place.
        apply_ws_message(&mut state, &mut deadline, snapshot(true)).await;
        let ids = row_ids(&state);
        assert_eq!(
            (ids.len(), ids[0].as_str(), ids[999].as_str()),
            (1000, "msg-1501", "msg-2500")
        );
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (1501, true)
        );
        assert_eq!(queries.lock().unwrap().len(), 1);
        server.abort();
    }

    /// A snapshot reaching below the tail held puts its older rows in front and
    /// any newer than the tail after it: a lag rebuild after the tail reload,
    /// or a capped-retention open.
    #[tokio::test]
    async fn a_snapshot_reaching_below_the_tail_lands_in_front() {
        // (history, after a lag, base_seq, snapshot head, paging state after)
        for (last, lagged, base, head, paging) in [
            (5000, true, 3500, 5010, (3501, true)),
            (2300, false, 0, 2300, (1, false)),
        ] {
            let (mut state, _queries, server) = history_server(last).await;
            let mut deadline = None;
            if lagged {
                apply_ws_message(&mut state, &mut deadline, Ok(WsMessage::Lagged)).await;
            } else {
                assert_eq!(load_tail_rows(&mut state).await, None);
            }
            let snapshot = Ok(WsMessage::TranscriptSnapshot {
                rows: (base + 1..=head).map(chunk_row).collect(),
                seq: head,
                base_seq: base,
                has_more_history: false,
            });
            apply_ws_message(&mut state, &mut deadline, snapshot).await;
            let want: Vec<String> = (base + 1..=head).map(|seq| format!("msg-{seq}")).collect();
            assert_eq!(row_ids(&state), want, "lagged {lagged}");
            assert_eq!(
                (state.transcript.oldest_seq, state.transcript.has_more_older),
                paging,
                "lagged {lagged}"
            );
            server.abort();
        }
    }

    /// A bounded reset whose base the tail held already reaches merges instead
    /// of loading the tail again, even with no rows; one the held rows end
    /// below reloads.
    #[tokio::test]
    async fn a_bounded_reset_the_tail_covers_loads_nothing() {
        let (mut state, queries, server) = history_server(2500).await;
        assert_eq!(load_tail_rows(&mut state).await, None);
        let mut deadline = None;
        let snapshot = |rows: Vec<u64>| {
            Ok(WsMessage::TranscriptSnapshot {
                rows: rows.into_iter().map(chunk_row).collect(),
                seq: 2500,
                base_seq: 2000,
                has_more_history: true,
            })
        };
        apply_ws_message(&mut state, &mut deadline, snapshot((2001..=2500).collect())).await;
        let ids = row_ids(&state);
        assert_eq!(
            (ids.len(), ids[0].as_str(), ids[999].as_str()),
            (1000, "msg-1501", "msg-2500")
        );
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (1501, true)
        );
        assert_eq!(queries.lock().unwrap().len(), 1);
        apply_ws_message(&mut state, &mut deadline, snapshot(Vec::new())).await;
        assert_eq!(queries.lock().unwrap().len(), 1, "an empty reset merges");

        apply_ws_message(&mut state, &mut deadline, snapshot(vec![2600])).await;
        assert_eq!(
            queries.lock().unwrap().len(),
            2,
            "a gap above the held rows reloads"
        );
        server.abort();
    }

    /// A tool that starts below the snapshot base and completes above it shows
    /// in the snapshot as a placeholder start; the real start the tail holds
    /// keeps its name, time and place.
    #[tokio::test]
    async fn a_bounded_reset_keeps_a_real_tool_start_the_snapshot_only_placeholders() {
        use crate::acp::state::{Event, ToolCall};
        use crate::time::Timestamp;

        let at = |secs| Timestamp::from_unix_secs(secs).unwrap();
        fn tool_event(seq: u64) -> Event {
            let at = |secs| Timestamp::from_unix_secs(secs).unwrap();
            match seq {
                1900 => Event::ToolCallStarted {
                    tool_call: ToolCall {
                        prompt: None,
                        id: "t-1".into(),
                        name: "Bash".into(),
                        kind: "execute".into(),
                        args_preview: "{}".into(),
                        started_at: at(100),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        diffs: Vec::new(),
                    },
                },
                2100 => completion(at(200)),
                _ => chunk_event(seq),
            }
        }
        fn completion(completed_at: Timestamp) -> Event {
            Event::ToolCallCompleted {
                tool_call_id: "t-1".into(),
                is_error: false,
                content: "ok".into(),
                output: Vec::new(),
                completed_at,
                async_subagent: false,
            }
        }

        let (mut state, _queries, server) = history_server_of(2100, tool_event).await;
        let mut snapshot_model = crate::acp::transcript::TranscriptModel::new();
        for seq in 2001..=2099 {
            snapshot_model.apply_event(seq, &chunk_event(seq));
        }
        snapshot_model.apply_event(2100, &completion(at(200)));
        let snapshot = Ok(WsMessage::TranscriptSnapshot {
            rows: snapshot_model.rows().to_vec(),
            seq: 2100,
            base_seq: 2000,
            has_more_history: true,
        });
        apply_ws_message(&mut state, &mut None, snapshot).await;

        let ids = row_ids(&state);
        assert_eq!(ids.iter().filter(|id| *id == "start-t-1").count(), 1);
        let want: Vec<String> = (1101..=2099)
            .map(|seq| match seq {
                1900 => "start-t-1".to_string(),
                _ => format!("msg-{seq}"),
            })
            .chain(["done-t-1".to_string()])
            .collect();
        assert!(ids == want, "the card stays in seq order");
        let start = state
            .transcript
            .rows()
            .iter()
            .find(|r| r.id == "start-t-1")
            .and_then(|r| r.tool.as_ref())
            .unwrap();
        assert_eq!((start.name.as_str(), start.started_at), ("Bash", at(100)));
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (1101, true)
        );
        server.abort();
    }

    /// Held rows that end below a bounded reset's base reload even when the
    /// snapshot's last row is one they hold: here a placeholder start for a tool
    /// the held rows started, updated past the base while the view was away.
    #[tokio::test]
    async fn a_bounded_reset_above_the_held_rows_reloads_despite_a_held_last_row() {
        use crate::acp::state::{Event, ToolCall};
        use crate::time::Timestamp;

        fn tool_event(seq: u64) -> Event {
            match seq {
                4990 => Event::ToolCallStarted {
                    tool_call: ToolCall {
                        prompt: None,
                        id: "t".into(),
                        name: "Bash".into(),
                        kind: "execute".into(),
                        args_preview: "{}".into(),
                        started_at: Timestamp::from_unix_secs(100).unwrap(),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        diffs: Vec::new(),
                    },
                },
                8001 => Event::ToolCallUpdated {
                    tool_call_id: "t".into(),
                    title: None,
                    args_preview: None,
                    prompt: None,
                    started_at: None,
                    diffs: None,
                },
                _ => chunk_event(seq),
            }
        }

        let (mut state, _queries, before) = history_server_of(5000, tool_event).await;
        assert_eq!(load_tail_rows(&mut state).await, None);
        let (grown, queries, after) = history_server_of(8001, tool_event).await;
        state.http = grown.http.clone();
        // The reconnect's `reduced_state` precedes its snapshot.
        state.transcript.last_seq = 8001;

        let mut snapshot_model = crate::acp::transcript::TranscriptModel::new();
        snapshot_model.apply_event(8001, &tool_event(8001));
        let rows = snapshot_model.rows().to_vec();
        assert_eq!(rows.last().map(|r| r.id.as_str()), Some("start-t"));
        let snapshot = Ok(WsMessage::TranscriptSnapshot {
            rows,
            seq: 8001,
            base_seq: 8000,
            has_more_history: true,
        });
        apply_ws_message(&mut state, &mut None, snapshot).await;

        assert_eq!(queries.lock().unwrap().len(), 1, "the tail reloads");
        let ids = row_ids(&state);
        assert!(ids.iter().any(|id| id == "msg-8000"), "no gap above 5000");
        assert!(!ids.iter().any(|id| id == "msg-5000"), "held rows dropped");
        before.abort();
        after.abort();
    }

    #[tokio::test]
    async fn a_bounded_reset_without_the_tail_pages_from_the_snapshot_base() {
        let mut state = test_state();
        let endpoint = DaemonEndpoint::new("http://127.0.0.1:1".into(), None, Source::Env);
        state.http = HttpClient::new(endpoint).unwrap();
        state.transcript.merge_server_rows(vec![chunk_row(2)]);
        let snapshot = Ok(WsMessage::TranscriptSnapshot {
            rows: vec![chunk_row(2499), chunk_row(2500)],
            seq: 2500,
            base_seq: 2498,
            has_more_history: true,
        });
        apply_ws_message(&mut state, &mut None, snapshot).await;
        assert_eq!(row_ids(&state), ["msg-2499", "msg-2500"]);
        let toast = state.toast.take().expect("tail failure toasted");
        assert!(toast.text.starts_with("replay failed:"), "{}", toast.text);
        assert_eq!(
            (state.transcript.oldest_seq, state.transcript.has_more_older),
            (2499, true)
        );
    }

    /// The log moves past a page between the snapshot and the tail GET: the tail
    /// shares no row with the snapshot, so the snapshot rows are older history
    /// for paging, not rows to prepend.
    #[tokio::test]
    async fn a_snapshot_the_tail_does_not_reach_is_left_to_paging() {
        for has_more_history in [true, false] {
            let (mut state, _queries, server) = history_server(5000).await;
            if !has_more_history {
                assert_eq!(load_tail_rows(&mut state).await, None);
            }
            let snapshot = Ok(WsMessage::TranscriptSnapshot {
                rows: (2001..=2500).map(chunk_row).collect(),
                seq: 2500,
                base_seq: 2000,
                has_more_history,
            });
            apply_ws_message(&mut state, &mut None, snapshot).await;
            let want: Vec<String> = (4001..=5000).map(|seq| format!("msg-{seq}")).collect();
            assert_eq!(row_ids(&state), want, "has_more_history {has_more_history}");
            assert_eq!(
                (state.transcript.oldest_seq, state.transcript.has_more_older),
                (4001, true)
            );
            for seq in 5001..=5002 {
                state.transcript.apply_transcript_delta(
                    seq,
                    crate::acp::transcript::TranscriptDelta::Append(chunk_row(seq)),
                );
            }
            let ids = row_ids(&state);
            assert_eq!(ids.len(), 1002);
            assert_eq!(ids[1001], "msg-5002");
            server.abort();
        }
    }
}
