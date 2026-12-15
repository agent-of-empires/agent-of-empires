//! Owned state for an open structured view: focus, transcript, composer text,
//! and the websocket handle. Side effects run in the async loop in [`super`],
//! so this state stays freely borrowable by the render layer.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use ratatui::layout::Rect;
use ratatui_textarea::TextArea;

use super::input::{Focus, Intent};
use super::queue::QueueMirror;
use super::reducer::AcpTranscript;
use super::{slash, PromptDraft};
use crate::acp::client::{HttpClient, PluginCommandView, WsHandle};
use crate::acp::session_paths::SessionPathRoots;
use crate::acp::state::{AvailableCommand, SessionNotice};
use crate::daemon::DaemonEndpoint;
use crate::daemon::QueuedPromptView;
use crate::plugin::ui_state::{Notification, UiSnapshot};
use crate::session::config::NoticePolicy;
use crate::tui::components::hover::HoverState;
use crate::tui::plugin_ui;
use crate::tui::styles::Theme;
use crate::tui::terminal_output::next_interaction_revision;

/// Most plugin notifications buffered awaiting a free toast slot. The daemon
/// already bounds its ring; this second guard drops old un-shown toasts rather
/// than the newest.
const MAX_PENDING_PLUGIN_TOASTS: usize = 20;

pub struct StructuredViewState {
    pub session_id: String,
    pub endpoint: DaemonEndpoint,
    pub http: HttpClient,
    pub transcript: AcpTranscript,
    pub composer: TextArea<'static>,
    pub focus: Focus,
    /// First painted transcript row. Interior-mutable: the render writes back a
    /// restored reading position.
    pub scroll_offset: Cell<u16>,
    /// Row the last frame painted at the top of the transcript. Interior-mutable:
    /// the render borrows the state immutably.
    top_row: RefCell<Option<ScrollAnchor>>,
    /// Row the last frame would paint at the top with the pane scrolled to the top.
    head_row: RefCell<Option<ScrollAnchor>>,
    /// Row to find again after the projection changes height above the reader,
    /// set by a thought toggle taken while they are scrolled back.
    scroll_anchor: RefCell<Option<ScrollAnchor>>,
    /// Nonce of the approval currently holding the modal action shelf. Identity
    /// is used instead of a list index so historical resolved rows can never
    /// make the highlighted request diverge from the request the keys resolve.
    pub selected_approval: Option<String>,
    pub ws: Option<WsHandle>,
    /// True once a reduced state has arrived since the socket last dropped or
    /// lagged. Gates actions with side effects the Daemon may have outdated.
    pub snapshot_fresh: bool,
    /// Toast banner that appears briefly above the composer, e.g.
    /// "prompt sent" or an HTTP error.
    pub toast: Option<ToastBanner>,
    /// Ids of session notices dismissed here. Local on purpose: the daemon's
    /// list is shared, and dismissing in this view must not clear the web's
    /// banner. Pruned by [`Self::prune_dismissed_notices`].
    pub dismissed_notices: HashSet<String>,
    /// The daemon's notice display policy. Read from `/api/about`, so a
    /// remote-attached view honours that daemon's config.
    pub notice_policy: NoticePolicy,
    /// When each notice was first rendered here, which the auto-dismiss timeout
    /// counts from. Interior-mutable: the render borrows the state immutably.
    notice_first_seen: RefCell<HashMap<String, Instant>>,
    /// Mirror of the daemon-owned prompt queue (drained server-side at the turn
    /// edge). Refreshed from `/queue` on connect and at each turn edge, with
    /// optimistic edits in between.
    pub queue: QueueMirror,
    /// Optimistic in-flight lock: set when a prompt POST is sent, cleared when
    /// the daemon echoes the turn start / end (or the POST fails). Without it a
    /// second Enter in that window would fire a duplicate concurrent prompt.
    pub in_flight: bool,
    /// Highlighted row in the slash-command picker. Meaningful only
    /// while the picker is open; clamped against the live match count.
    pub slash_selected: usize,
    /// The exact slash query dismissed with Esc. The picker stays closed while
    /// the composer text still maps to it, so cursor motion (reported as edits)
    /// cannot reopen it; it reappears once the query text changes.
    pub dismissed_slash_query: Option<String>,
    /// Workspace file list for the `@`-mention picker, fetched once per
    /// session on the first `@` and cached for its lifetime.
    pub file_index: FileIndex,
    /// Session roots used to shorten tool-call paths in the transcript.
    /// Fetched best-effort from the daemon; `None` keeps raw paths.
    pub path_roots: Option<SessionPathRoots>,
    /// `Some` while the `@`-mention picker is open, holding only the highlighted
    /// row; the query and token range are recomputed from the composer via
    /// [`super::mention::active_mention`], the single source of truth.
    pub mention: Option<MentionSession>,
    /// Anchor `(row, col)` of an `@`-token dismissed with Esc. Keeps the picker
    /// shut while the user types in that token; cleared once the token goes away.
    pub dismissed_mention: Option<(usize, usize)>,
    /// Active ArrowUp/ArrowDown queue-recall browse, or `None` when the
    /// composer is in its normal typing mode. See [`RecallState`].
    pub recall: Option<RecallState>,
    /// Latest plugin UI-state snapshot polled from the daemon (#2402). The status
    /// line renders the TUI-applicable slots (global `StatusBar`, this session's
    /// `DetailBadge`) from it.
    pub plugin_ui: UiSnapshot,
    /// The daemon's active plugin commands, polled alongside `plugin_ui`. Plugin
    /// chords resolve against this, not the TUI's local registry, so a session on
    /// a remote daemon can drive plugins installed only there (#2528).
    pub plugin_commands: Vec<PluginCommandView>,
    /// Notification bookkeeping so each `ui.notify` toasts once. See
    /// [`PluginNotifyState`].
    pub plugin_notify: PluginNotifyState,
    /// Vertical scroll of the plugin pane panel (#2467), in wrapped rows.
    /// `u16::MAX` sticks to the bottom; reset to 0 each time the panel opens.
    pub pane_scroll: u16,
    /// The pane panel's maximum scroll offset from the last render, so a scroll
    /// step can resolve the `u16::MAX` sentinel to a concrete row. Interior-mutable
    /// because the render borrows the state immutably. See `apply_pane_scroll`.
    pub last_pane_scroll_max: std::cell::Cell<u16>,
    /// Pane rectangles of the most recent draw, so mouse events hit-test against
    /// what is on screen. `None` until the first frame renders.
    pub layout: Option<ViewLayout>,
    /// Clickable popup rows and buttons painted by the most recent draw.
    /// Interior-mutable because the render borrows the state immutably.
    pub mouse_targets: std::cell::RefCell<MouseTargets>,
    pub(crate) presentation_ready: bool,
    pub(crate) pending_presentation: Option<(crate::tui::terminal_output::FrameId, u64)>,
    pub(crate) interaction_revision: u64,
    presented_interaction: u64,
    interaction_approval: Option<String>,
    interaction_elicitation: Option<String>,
    interaction_subagent: Option<String>,
    interaction_focus: Focus,
    /// Set by render: the open URL picker could not show its whole link.
    pub link_clipped: std::cell::Cell<bool>,
    /// Nonce whose URL elicitation link was already launched.
    pub opened_link_nonce: Option<String>,
    /// The button under the pointer. Visual only; never moves keyboard focus.
    pub hover: HoverState,
    /// Floating single-choice picker: the permission-mode picker (Shift+Tab), or
    /// the auto-opened answer menu for a pending single-select question. While
    /// open it owns Up/Down/Enter/Esc, whatever the focus.
    pub choice: Option<ChoicePicker>,
    /// Nonce of the elicitation whose answer menu was last auto-opened, so a
    /// pending question presents itself once rather than on every frame.
    pub auto_presented_elicitation: Option<String>,
    /// The maximum scroll offset from the last render, so a wheel/PageUp step can
    /// resolve the `u16::MAX` "stick to bottom" sentinel to a concrete position.
    /// Interior-mutable: the render borrows the state immutably. See `apply_scroll`.
    pub last_scroll_max: std::cell::Cell<u16>,
    /// Whether thoughts render in full instead of as one preview line
    /// (transcript `e`). Reasoning is often the part that explains a turn, so
    /// collapsing is a choice rather than the only option.
    pub show_full_thinking: bool,
    /// Context-window percentage at which the status line nudges toward `/compact`,
    /// or `None` when off or the fetch failed. Read from the daemon's `/api/about`,
    /// not local config, so a remote-attached view honours that daemon (#3253).
    pub compaction_reminder_percent: Option<u8>,
    /// Prompts the daemon took from this view. A caller replaying buffered input
    /// advances only when this grows: a rejected prompt comes back to the
    /// composer, and Enter can be consumed by the view without a submit.
    pub accepted_submits: u64,
    /// True when the last submit was refused and its text put back in the
    /// composer, so a replay knows that text is not lost.
    pub submit_rejected: bool,
    /// The text that refusal restored. A replay claims the composer only while
    /// it still holds exactly that, so a later edit is never submitted as a
    /// refused segment.
    pub(super) restored_prompt: Option<PromptDraft>,
    /// Test-only: submits to accept without a daemon, leaving the submit lock
    /// held as a real `Sent` response would until the turn-start echo clears it.
    #[cfg(test)]
    pub accept_submits_for_test: usize,
    /// Every prompt the composer submitted, in order. Test-only, so the paste
    /// handoff can assert what each Enter actually sent.
    #[cfg(test)]
    pub submitted_prompts: Vec<String>,
    /// The wrapped transcript painted by the last frame. Wrapping a long
    /// transcript costs far more than everything else in a frame, and most
    /// frames repaint identical rows. Interior-mutable: the render borrows the
    /// state immutably.
    pub transcript_cache: RefCell<Option<TranscriptTextCache>>,
}

/// A wrapped transcript and the inputs it was built from. Any of them changing
/// makes the text stale, so the cache is a match on all of them or nothing.
pub struct TranscriptTextCache {
    pub revision: u64,
    pub width: u16,
    pub theme: Theme,
    pub roots: Option<SessionPathRoots>,
    pub full_thinking: bool,
    pub text: ratatui::text::Text<'static>,
    /// Row identity per visual row, so a cached projection can still anchor.
    pub groups: Vec<Option<String>>,
}

impl TranscriptTextCache {
    pub fn matches(
        &self,
        revision: u64,
        width: u16,
        theme: &Theme,
        roots: Option<&SessionPathRoots>,
        full_thinking: bool,
    ) -> bool {
        self.revision == revision
            && self.width == width
            && &self.theme == theme
            && self.roots.as_ref() == roots
            && self.full_thinking == full_thinking
    }
}

/// A row of the transcript worth finding again after the projection changes:
/// the identity of the transcript row that produced it, how far into that row it
/// sits, and where it was in the pane. Repeated text elsewhere names the same
/// content, so the identity decides which copy the reader is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    /// Transcript row identity, as tagged by the projection.
    pub group: String,
    /// Visual rows from the identity's first row to the anchored one.
    pub row: u16,
    /// Visual rows from the pane's top to the anchored one.
    pub pane_row: u16,
    /// The anchored row's text, for a projection that no longer holds its identity.
    pub text: String,
}

impl StructuredViewState {
    /// Remember the row the frame painted at the top of the pane, and the one it
    /// would paint there scrolled to the top.
    pub fn note_top_row(&self, row: Option<ScrollAnchor>, head: Option<ScrollAnchor>) {
        *self.top_row.borrow_mut() = row;
        *self.head_row.borrow_mut() = head;
    }

    /// Hold onto the top row so the next projection can put it back under the
    /// reader. At offset 0 that is the head row: the scroll there may not have
    /// painted yet.
    pub fn anchor_scroll_to_top_line(&self) {
        let row = if self.scroll_offset.get() == 0 {
            &self.head_row
        } else {
            &self.top_row
        };
        *self.scroll_anchor.borrow_mut() = row.borrow().clone();
    }

    /// The row the next frame should scroll back to, if any.
    pub fn take_scroll_anchor(&self) -> Option<ScrollAnchor> {
        self.scroll_anchor.take()
    }
}

/// One open choice-picker: a titled option list plus what accepting means.
/// Generic so the mode picker and the elicitation answer flow share routing.
pub struct ChoicePicker {
    pub title: String,
    /// Context shown above the options, wrapped: the lead-in and the question's
    /// own detail, which a one-line title cannot hold.
    pub context: Option<String>,
    /// `(value, label)` rows; `value` is what gets submitted.
    pub options: Vec<(String, String)>,
    /// Per-option detail, parallel to `options`: a question option's own
    /// description, shown for the highlighted row. Empty when they carry none.
    pub details: Vec<Option<String>>,
    pub selected: usize,
    pub purpose: ChoicePurpose,
}

pub enum ChoicePurpose {
    /// Accepting POSTs `session/set_mode` with the chosen mode id.
    Mode,
    /// Accepting POSTs `session/set_config_option` with the row's
    /// `<config_id>=<value>`, flipping a Fast mode / Ultracode toggle.
    Toggle,
    /// A numbered plugin-link picker: the option `value` is the URL to open.
    /// Shown when an `open-ui-link` chord resolves to more than one link.
    OpenLink,
    /// Accepting POSTs the approval with the chosen `option_id`, for a request
    /// whose options carry a question rather than an allow/deny vocabulary (#3741).
    Approval { nonce: String },
    /// Accepting "open" launches the link and, only if that worked, answers the
    /// URL elicitation; the other row declines it.
    ElicitationUrl { nonce: String, url: String },
    /// Accepting records the answer and either advances to the next single-select
    /// question or, when `remaining` is empty, POSTs the accumulated answers.
    Elicitation {
        nonce: String,
        /// Field key the open picker answers.
        field_key: String,
        /// Single-select questions still to ask after this one.
        remaining: Vec<crate::acp::elicitations::ElicitationQuestion>,
        /// Answers accumulated so far, keyed by field key.
        answers: std::collections::BTreeMap<String, crate::acp::elicitations::AnswerValue>,
    },
}

impl ChoicePicker {
    /// Move the highlight by `delta`, wrapping at both ends.
    pub fn navigate(&mut self, delta: i32) {
        let len = self.options.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(len - 1) as i64;
        self.selected = (cur + delta as i64).rem_euclid(len as i64) as usize;
    }
}

/// Where each pane landed in the last-rendered frame, in screen coordinates.
/// The input layer maps mouse clicks to focus regions against it.
#[derive(Debug, Clone, Copy)]
pub struct ViewLayout {
    pub transcript: Rect,
    pub status: Rect,
    pub approval: Rect,
    pub notices: Rect,
    pub queue: Rect,
    pub composer: Rect,
}

/// Which floating picker a [`PickerTarget`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Choice,
    Slash,
    Mention,
}

/// A floating picker as last drawn: `area` is the whole popup (a click there
/// never falls through to the pane under it) and `rows` covers the item rows,
/// whose top row shows item `first`.
#[derive(Debug, Clone, Copy)]
pub struct PickerTarget {
    pub kind: PickerKind,
    pub area: Rect,
    pub rows: Rect,
    pub first: usize,
}

/// Mouse targets captured during render, topmost first: the floating picker,
/// then buttons, each firing the intent of its keyboard equivalent.
#[derive(Debug, Clone, Default)]
pub struct MouseTargets {
    pub picker: Option<PickerTarget>,
    pub buttons: Vec<(Rect, Intent)>,
}

/// Tracks which plugin notifications have been shown and buffers any awaiting a
/// free toast slot, so a poll returning several shows them in turn.
#[derive(Debug, Default)]
pub struct PluginNotifyState {
    /// Highest notification seq already accounted for. Notifications at or
    /// below this are not re-toasted.
    pub last_seen_seq: u64,
    /// False until the first snapshot establishes the baseline: notifications
    /// that predate opening the view must not toast.
    pub initialized: bool,
    /// Notifications waiting to be shown, oldest first.
    pub pending: VecDeque<Notification>,
}

/// Queue browse cursor and the draft it displaced.
#[derive(Debug, Clone)]
pub struct RecallState {
    pub index: usize,
    stashed_draft: PromptDraft,
}

/// Build a composer textarea with the shared placeholder + cursor styling.
/// ratatui-textarea has no public "clear", so resetting means a fresh one.
fn new_composer_textarea() -> TextArea<'static> {
    let mut ta = TextArea::default();
    ta.set_placeholder_text("Message the agent…  @ files  / commands");
    ta.set_cursor_line_style(ratatui::style::Style::default());
    ta
}

/// Lifecycle of the workspace file list backing the `@`-mention picker, so the
/// picker can render the right placeholder for each state.
#[derive(Debug, Clone)]
pub enum FileIndex {
    Unloaded,
    Loading,
    Loaded { files: Vec<String>, truncated: bool },
    Failed(String),
}

/// Open-picker UI state. Selection only; see [`StructuredViewState::mention`].
#[derive(Debug, Clone, Default)]
pub struct MentionSession {
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct ToastBanner {
    pub text: String,
    pub kind: ToastKind,
}

#[derive(Debug, Clone, Copy)]
pub enum ToastKind {
    Info,
    Error,
}

impl StructuredViewState {
    pub(crate) fn interaction_changed(&mut self) {
        self.interaction_revision = next_interaction_revision();
    }

    pub(crate) fn interaction_presented(&self) -> bool {
        self.presentation_ready && self.presented_interaction == self.interaction_revision
    }

    pub(crate) fn confirm_presentation(&mut self, revision: u64) -> bool {
        self.presentation_ready = revision == self.interaction_revision;
        if self.presentation_ready {
            self.presented_interaction = revision;
        }
        self.presentation_ready
    }

    pub(crate) fn reconcile_interaction_authority(&mut self) {
        let elicitation = self
            .transcript
            .pending_elicitations
            .first()
            .map(|pending| pending.nonce.as_str());
        let subagent = self
            .transcript
            .stoppable_subagent()
            .map(|record| record.session_id.as_str());
        if self.interaction_approval.as_deref() != self.selected_approval.as_deref()
            || self.interaction_focus != self.focus
            || self.interaction_elicitation.as_deref() != elicitation
            || self.interaction_subagent.as_deref() != subagent
        {
            self.interaction_approval = self.selected_approval.clone();
            self.interaction_elicitation = elicitation.map(str::to_owned);
            self.interaction_subagent = subagent.map(str::to_owned);
            self.interaction_focus = self.focus;
            self.interaction_changed();
        }
    }

    /// Notices the daemon still reports that the user has not dismissed here
    /// and the notice policy has not hidden.
    pub fn visible_notices(&self) -> impl Iterator<Item = &SessionNotice> {
        let now = Instant::now();
        self.transcript.session_notices.iter().filter(move |n| {
            if self.dismissed_notices.contains(&n.id) {
                return false;
            }
            let first_seen = *self
                .notice_first_seen
                .borrow_mut()
                .entry(n.id.clone())
                .or_insert(now);
            !self
                .notice_policy
                .hides_at(&n.severity, first_seen)
                .is_some_and(|at| now >= at)
        })
    }

    /// The next instant the policy will hide a notice now on screen, if any.
    /// Errors, dismissed notices and policies that never hide later give none.
    pub fn next_notice_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let first_seen = self.notice_first_seen.borrow();
        self.transcript
            .session_notices
            .iter()
            .filter(|n| !self.dismissed_notices.contains(&n.id))
            .filter_map(|n| {
                let seen = *first_seen.get(&n.id)?;
                self.notice_policy.hides_at(&n.severity, seen)
            })
            .filter(|deadline| *deadline > now)
            .min()
    }

    /// The next instant the wakeup badge changes: the displayed minute rolling
    /// over, or the wakeup firing. None without a future wakeup.
    pub fn next_wakeup_deadline(&self) -> Option<Instant> {
        let at = self.transcript.pending_wakeup.as_ref()?.at;
        wakeup_repaint_delay(at, crate::time::Timestamp::now()).map(|d| Instant::now() + d)
    }

    /// Drops dismissal and first-seen ids the daemon no longer reports, so the
    /// sets cannot grow across a long session. Call after adopting a
    /// `reduced_state` frame.
    pub fn prune_dismissed_notices(&mut self) {
        let live = &self.transcript.session_notices;
        let is_live = |id: &String| live.iter().any(|n| &n.id == id);
        self.dismissed_notices.retain(is_live);
        self.notice_first_seen.get_mut().retain(|id, _| is_live(id));
    }

    pub fn new(
        session_id: String,
        endpoint: DaemonEndpoint,
        http: HttpClient,
        ws: Option<WsHandle>,
    ) -> Self {
        let interaction_revision = next_interaction_revision();
        Self {
            transcript: AcpTranscript::new(session_id.clone()),
            session_id,
            endpoint,
            http,
            composer: new_composer_textarea(),
            focus: Focus::Composer,
            scroll_offset: Cell::new(u16::MAX), // stick to bottom; render clamps to the last row
            top_row: RefCell::new(None),
            head_row: RefCell::new(None),
            scroll_anchor: RefCell::new(None),
            selected_approval: None,
            ws,
            snapshot_fresh: false,
            toast: None,
            dismissed_notices: HashSet::new(),
            notice_policy: NoticePolicy::default(),
            notice_first_seen: RefCell::new(HashMap::new()),
            queue: QueueMirror::default(),
            in_flight: false,
            slash_selected: 0,
            dismissed_slash_query: None,
            file_index: FileIndex::Unloaded,
            path_roots: None,
            mention: None,
            dismissed_mention: None,
            recall: None,
            plugin_ui: UiSnapshot {
                entries: Vec::new(),
                notifications: Vec::new(),
                revisions: Default::default(),
            },
            plugin_commands: Vec::new(),
            plugin_notify: PluginNotifyState::default(),
            pane_scroll: 0,
            last_pane_scroll_max: std::cell::Cell::new(0),
            layout: None,
            mouse_targets: Default::default(),
            presentation_ready: true,
            pending_presentation: None,
            interaction_revision,
            presented_interaction: interaction_revision,
            interaction_approval: None,
            interaction_elicitation: None,
            interaction_subagent: None,
            interaction_focus: Focus::Composer,
            link_clipped: Default::default(),
            opened_link_nonce: None,
            hover: HoverState::default(),
            choice: None,
            auto_presented_elicitation: None,
            last_scroll_max: std::cell::Cell::new(0),
            compaction_reminder_percent: None,
            accepted_submits: 0,
            submit_rejected: false,
            restored_prompt: None,
            #[cfg(test)]
            accept_submits_for_test: 0,
            #[cfg(test)]
            submitted_prompts: Vec::new(),
            show_full_thinking: false,
            transcript_cache: RefCell::new(None),
        }
    }

    /// Drop the plugin pane overlay if up, returning focus to the transcript
    /// (#2467). It is modal and keyed off focus alone, so anything taking the
    /// keyboard away has to close it or it paints on, undismissable.
    pub fn close_plugin_pane(&mut self) {
        if matches!(self.focus, Focus::Pane) {
            self.focus = Focus::Transcript;
        }
    }

    /// Fold a freshly-polled plugin UI snapshot into state and enqueue
    /// genuinely-new notifications for this session. The first snapshot only
    /// baselines the seq watermark; one whose max seq regressed is treated as a
    /// daemon restart and re-baselines without toasting.
    pub fn ingest_plugin_ui(&mut self, snapshot: UiSnapshot) {
        self.interaction_changed();
        let max_seq = plugin_ui::max_notification_seq(&snapshot);
        if !self.plugin_notify.initialized || max_seq < self.plugin_notify.last_seen_seq {
            self.plugin_notify.last_seen_seq = max_seq;
            self.plugin_notify.initialized = true;
        } else {
            for n in plugin_ui::new_notifications(
                &snapshot,
                self.plugin_notify.last_seen_seq,
                &self.session_id,
            ) {
                self.plugin_notify.pending.push_back(n.clone());
                while self.plugin_notify.pending.len() > MAX_PENDING_PLUGIN_TOASTS {
                    self.plugin_notify.pending.pop_front();
                }
            }
            self.plugin_notify.last_seen_seq = max_seq;
        }
        self.plugin_ui = snapshot;
    }

    /// Pop the next buffered plugin notification to show, if any.
    pub fn next_plugin_toast(&mut self) -> Option<Notification> {
        self.plugin_notify.pending.pop_front()
    }

    /// Whether the composer treats Enter as send-vs-park and whether the
    /// empty-Enter queue resync fires: mid-turn, a POST in flight, or the
    /// WebSocket down. Deliberately excludes the display-only
    /// `AcpTranscript::background_agent_active`, whose turn is genuinely idle
    /// (#4001).
    pub fn is_busy(&self) -> bool {
        self.transcript.turn_active || self.in_flight || self.ws.is_none()
    }

    /// Whether the status line shows the working banner: a turn in progress, or
    /// a background sub-agent still running after the turn ended (#4001). A
    /// dropped socket keeps those transcript flags, so it reports nothing live:
    /// Disconnected wins the status line and the banner stops animating.
    pub fn is_working(&self) -> bool {
        self.ws.is_some()
            && (self.transcript.turn_active || self.transcript.background_agent_active)
    }

    /// Drain the composer's current text and clear it so the user can
    /// start the next prompt.
    pub fn take_composer_text(&mut self) -> String {
        self.take_composer_raw().trim().to_string()
    }

    /// `take_composer_text` without the trim, for a caller parking the text
    /// rather than sending it: the surrounding whitespace is the reader's.
    pub fn take_composer_raw(&mut self) -> String {
        let text = self.composer.lines().join("\n");
        // Replace with a fresh textarea so cursor + selection state
        // also reset; ratatui-textarea has no public "clear" today.
        self.composer = new_composer_textarea();
        self.slash_selected = 0;
        self.dismissed_slash_query = None;
        // The fresh composer holds no `@`-token; close the mention picker
        // too. The fetched file_index cache survives for the session.
        self.mention = None;
        self.dismissed_mention = None;
        // A submit / reset ends any queue-recall browse.
        self.recall = None;
        text
    }

    /// True when the composer caret sits at row 0, col 0 (an empty composer
    /// trivially qualifies). Gates entry into queue-recall, so ArrowUp keeps
    /// moving inside a multi-line draft until the top-left, then falls through
    /// to the queue like shell history.
    pub fn caret_at_origin(&self) -> bool {
        self.composer.cursor() == (0, 0)
    }

    pub fn browsing_queue(&self) -> bool {
        self.recall.is_some()
    }

    pub(super) fn take_retry_id(&mut self, text: &str) -> Option<String> {
        self.restored_prompt
            .take()
            .filter(|prompt| prompt.text == text)
            .and_then(|prompt| prompt.id)
    }

    /// Replace the composer contents with `text`, caret at the end.
    pub(crate) fn set_composer_text(&mut self, text: &str) {
        self.composer = new_composer_textarea();
        self.composer.insert_str(text);
        self.slash_selected = 0;
        self.dismissed_slash_query = None;
        self.mention = None;
        self.dismissed_mention = None;
    }

    /// Step the queue-recall browse by `delta` (-1 older, +1 newer). Entering
    /// from the normal composer stashes the draft; walking past the newest
    /// restores it and exits browse. A no-op on an empty queue.
    pub fn recall_step(&mut self, delta: i32) {
        let len = self.queue.len();
        if len == 0 {
            self.recall = None;
            return;
        }
        match self.recall.take() {
            None => {
                // Only ArrowUp enters browse; ArrowDown without one is a no-op.
                if delta >= 0 {
                    return;
                }
                let text = self.composer.lines().join("\n");
                let id = self.take_retry_id(&text);
                let index = len - 1;
                // Own the recalled text so the `&self.queue` borrow ends before
                // the `&mut self` set_composer_text call.
                let recalled = self.queue.text_at(index).unwrap_or_default().to_owned();
                self.set_composer_text(&recalled);
                self.recall = Some(RecallState {
                    index,
                    stashed_draft: PromptDraft { text, id },
                });
            }
            Some(mut r) => {
                if delta < 0 {
                    // Older: stop at the oldest entry, no wrap.
                    if r.index > 0 {
                        r.index -= 1;
                        let recalled = self.queue.text_at(r.index).unwrap_or_default().to_owned();
                        self.set_composer_text(&recalled);
                    }
                    self.recall = Some(r);
                } else {
                    // Newer: past the newest entry, restore the stashed draft.
                    if r.index + 1 < len {
                        r.index += 1;
                        let recalled = self.queue.text_at(r.index).unwrap_or_default().to_owned();
                        self.set_composer_text(&recalled);
                        self.recall = Some(r);
                    } else {
                        self.restore_recalled_draft(r.stashed_draft);
                    }
                }
            }
        }
    }

    /// Replace the queue mirror with a fresh daemon snapshot, keeping an active
    /// browse pointed at the same entry across a server-side drain. The entry is
    /// tracked by stable id, so drains reindex it correctly; if it is gone the
    /// browse ends, leaving the composer text as a normal draft.
    pub fn set_queue_snapshot(&mut self, entries: Vec<QueuedPromptView>) {
        let browsed_id = self
            .recall
            .as_ref()
            .and_then(|r| self.queue.id_at(r.index).map(str::to_string));
        self.queue.set_snapshot(entries);
        if let Some(r) = self.recall.as_mut() {
            match browsed_id.and_then(|id| self.queue.index_of(&id)) {
                Some(idx) => r.index = idx,
                None => self.recall = None,
            }
        }
    }

    /// End a queue-recall browse without touching the composer text, so an
    /// edited prompt is retained as a draft.
    pub fn cancel_recall(&mut self) {
        self.recall = None;
    }

    /// Abandon a queue-recall browse and restore the draft that was in the
    /// composer before browsing began (the `Esc` while browsing).
    pub fn recall_cancel_restore(&mut self) {
        if let Some(r) = self.recall.take() {
            self.restore_recalled_draft(r.stashed_draft);
        }
    }

    fn restore_recalled_draft(&mut self, draft: PromptDraft) {
        self.set_composer_text(&draft.text);
        self.restored_prompt = draft.id.is_some().then_some(draft);
    }

    /// The current single-line slash query (without the leading slash),
    /// or `None` when the composer doesn't hold one.
    pub fn slash_query(&self) -> Option<String> {
        let line = self.composer.lines().join("\n");
        slash::slash_query(&line).map(str::to_string)
    }

    /// Commands matching the current slash query, ranked. Empty when
    /// the composer isn't a slash query.
    pub fn slash_matches(&self) -> Vec<&AvailableCommand> {
        match self.slash_query() {
            Some(q) => slash::filter_commands(&q, &self.transcript.available_commands),
            None => Vec::new(),
        }
    }

    /// The picker is open when the composer holds a slash query that has
    /// matches and the user hasn't dismissed *this exact* query.
    pub fn slash_picker_open(&self) -> bool {
        let Some(query) = self.slash_query() else {
            return false;
        };
        if self.dismissed_slash_query.as_deref() == Some(query.as_str()) {
            return false;
        }
        !self.slash_matches().is_empty()
    }

    /// Move the picker highlight by `delta` rows, saturating at both ends.
    pub fn move_slash_selection(&mut self, delta: i32) {
        let len = self.slash_matches().len();
        if len == 0 {
            self.slash_selected = 0;
            return;
        }
        let max = len - 1;
        let next = self.slash_selected as i64 + delta as i64;
        self.slash_selected = next.clamp(0, max as i64) as usize;
    }

    /// Latch the current query as dismissed so the picker closes until
    /// the query text changes.
    pub fn dismiss_slash(&mut self) {
        self.dismissed_slash_query = self.slash_query();
    }

    /// Replace the composer with `/{name} ` for the highlighted command. Does
    /// not submit; false when there is no match to accept.
    pub fn accept_selected_slash(&mut self) -> bool {
        let name = match self.slash_matches().get(self.slash_selected) {
            Some(cmd) => cmd.name.clone(),
            None => return false,
        };
        let mut next = new_composer_textarea();
        next.insert_str(format!("/{name} "));
        self.composer = next;
        self.slash_selected = 0;
        self.dismissed_slash_query = None;
        true
    }

    /// Keep `slash_selected` in bounds and reset the dismissal latch when the
    /// query text changes. Call after every composer edit and list shift.
    pub fn reconcile_slash_selection(&mut self) {
        // A query change clears the dismissal so a freshly-typed query reopens
        // the picker even if its text once matched a dismissed one.
        let query = self.slash_query();
        if self.dismissed_slash_query.is_some() && self.dismissed_slash_query != query {
            self.dismissed_slash_query = None;
        }
        let len = self.slash_matches().len();
        if len == 0 {
            self.slash_selected = 0;
        } else if self.slash_selected >= len {
            self.slash_selected = len - 1;
        }
    }

    /// Keep the selected approval tied to a pending nonce whenever the list
    /// changes underneath us.
    pub fn reconcile_selection(&mut self) {
        if self.transcript.pending_approvals.is_empty() {
            self.selected_approval = None;
            // The prompt is gone; hand the keyboard back to the composer.
            if matches!(self.focus, Focus::Approval) {
                self.focus = Focus::Composer;
            }
            self.reconcile_interaction_authority();
            return;
        }
        let selected_still_pending = self.selected_approval.as_ref().is_some_and(|selected| {
            self.transcript
                .pending_approvals
                .iter()
                .any(|pending| pending.nonce == *selected)
        });
        if !selected_still_pending {
            self.selected_approval = self
                .transcript
                .pending_approvals
                .first()
                .map(|pending| pending.nonce.clone());
        }
        // A pending approval is modal, like a native agent's permission prompt:
        // it grabs focus so decision keys work with no Tab into the chat. A menu
        // the user opened themselves keeps the keyboard until dismissed.
        if self.choice.is_none() {
            self.focus = Focus::Approval;
        }
        self.reconcile_interaction_authority();
    }
}

/// Time until the wakeup badge text changes. It shows `ceil(whole secs / 60)`
/// minutes, so the count drops once under `60 * (mins - 1) + 1` seconds remain;
/// a 1 ms margin keeps the wake after that edge.
fn wakeup_repaint_delay(
    at: crate::time::Timestamp,
    now: crate::time::Timestamp,
) -> Option<std::time::Duration> {
    let remaining = at - now;
    let remaining_ms = u64::try_from(remaining.whole_milliseconds())
        .ok()
        .filter(|ms| *ms > 0)?;
    let mins = (remaining.whole_seconds() + 59) / 60;
    let fire = std::time::Duration::from_millis(remaining_ms);
    if mins < 1 {
        return Some(fire);
    }
    let edge_ms = 60_000 * (mins as u64 - 1) + 1_000;
    let to_edge = std::time::Duration::from_millis(remaining_ms.saturating_sub(edge_ms) + 1);
    Some(to_edge.min(fire))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Source;
    use crate::session::config::NoticeDisplay;

    fn test_state(ws: Option<WsHandle>) -> StructuredViewState {
        let endpoint = DaemonEndpoint::new("http://127.0.0.1:8080".into(), None, Source::Env);
        let http = HttpClient::new(endpoint.clone()).unwrap();
        StructuredViewState::new("s-1".into(), endpoint, http, ws)
    }

    #[test]
    fn changing_subagent_stop_target_requires_a_new_presentation() {
        let mut state = test_state(None);
        let mut child = crate::acp::state::SubagentRecord {
            session_id: "child-a".into(),
            parent_session_id: "s-1".into(),
            parent_tool_call_id: None,
            title: None,
            description: None,
            state: crate::acp::state::SubagentState::Running,
            stop_reason: None,
            error: None,
            cancel_capable: true,
            model: None,
            background: false,
            runs: 1,
        };
        state.transcript.set_subagents(vec![child.clone()]);
        state.reconcile_interaction_authority();
        assert!(!state.interaction_presented());
        let first = state.interaction_revision;
        assert!(state.confirm_presentation(first));
        state.reconcile_interaction_authority();
        assert_eq!(state.interaction_revision, first);
        assert!(state.interaction_presented());

        child.session_id = "child-b".into();
        state.transcript.set_subagents(vec![child.clone()]);
        state.reconcile_interaction_authority();
        assert!(!state.interaction_presented());
        assert!(!state.confirm_presentation(first));
        assert!(state.confirm_presentation(state.interaction_revision));

        child.cancel_capable = false;
        state.transcript.set_subagents(vec![child]);
        state.reconcile_interaction_authority();
        assert!(!state.interaction_presented());
    }

    #[test]
    fn fresh_state_is_idle_but_busy_while_socket_down() {
        // A dropped WebSocket (ws = None) must force queuing, since turn
        // boundaries can't be observed to drive an immediate send.
        let state = test_state(None);
        assert!(!state.transcript.turn_active);
        assert!(!state.in_flight);
        assert!(state.is_busy());
    }

    #[test]
    fn wakeup_repaint_delay_tracks_the_badge_minute_and_the_fire_time() {
        use crate::time::{Duration as Span, Timestamp};
        use std::time::Duration;

        let now = Timestamp::now();
        let delay = |ahead: Span| wakeup_repaint_delay(now + ahead, now);
        let ms = Duration::from_millis;

        // "wakeup in 10m" holds until 541 s remain.
        assert_eq!(delay(Span::minutes(10)), Some(ms(59_000 + 1)));
        assert_eq!(delay(Span::seconds(150)), Some(ms(29_000 + 1)));
        // Last minute: the badge reads 1m until 1 s remains, then 0m until it fires.
        assert_eq!(delay(Span::seconds(30)), Some(ms(29_000 + 1)));
        assert_eq!(delay(Span::milliseconds(500)), Some(ms(500)));
        assert_eq!(delay(Span::ZERO), None, "due now");
        assert_eq!(delay(Span::minutes(-1)), None, "already past");
    }

    #[test]
    fn next_notice_deadline_follows_the_policy() {
        use crate::acp::state::SessionNotice;
        use std::time::Duration;

        let notice = |id: &str, severity: &str| SessionNotice {
            id: id.into(),
            severity: severity.into(),
            title: id.into(),
            description: None,
        };
        let mut state = test_state(None);
        assert_eq!(
            state.next_notice_deadline(),
            None,
            "a clean view never wakes"
        );

        state.transcript.session_notices = vec![notice("warn", "warning"), notice("err", "error")];
        let first_seen = Instant::now();
        {
            let mut seen = state.notice_first_seen.borrow_mut();
            seen.insert("warn".into(), first_seen);
            seen.insert("err".into(), first_seen);
        }
        let policy = |display| NoticePolicy {
            display,
            timeout_secs: 600,
        };

        state.notice_policy = policy(NoticeDisplay::Persistent);
        assert_eq!(state.next_notice_deadline(), None);
        state.notice_policy = policy(NoticeDisplay::Hidden);
        assert_eq!(state.next_notice_deadline(), None);

        state.notice_policy = policy(NoticeDisplay::Timeout);
        assert_eq!(
            state.next_notice_deadline(),
            Some(first_seen + Duration::from_secs(600)),
            "only the warning times out; the error never does"
        );

        state.dismissed_notices.insert("warn".into());
        assert_eq!(state.next_notice_deadline(), None, "dismissed is skipped");
    }

    fn composer_text(state: &StructuredViewState) -> String {
        state.composer.lines().join("\n")
    }

    #[test]
    fn recall_browses_from_newest_and_restores_the_stashed_draft() {
        let mut state = test_state(None);
        state.queue.push("first".into());
        state.queue.push("second".into());
        state.composer.insert_str("my draft");

        // ArrowUp loads the newest queued prompt and stashes the draft, then
        // walks older without wrapping past the oldest.
        for (text, index) in [("second", 1), ("first", 0), ("first", 0)] {
            state.recall_step(-1);
            assert_eq!(composer_text(&state), text);
            assert_eq!(state.recall.as_ref().unwrap().index, index);
        }
        // ArrowDown past the newest restores the draft and ends browse.
        state.recall_step(1);
        state.recall_step(1);
        assert_eq!(composer_text(&state), "my draft");
        assert!(state.recall.is_none());

        // Cancel-restore brings back the draft; plain cancel keeps the text.
        state.recall_step(-1);
        state.recall_cancel_restore();
        assert!(state.recall.is_none());
        assert_eq!(composer_text(&state), "my draft");
        state.recall_step(-1);
        state.cancel_recall();
        assert!(state.recall.is_none());
        assert_eq!(composer_text(&state), "second");
    }

    #[test]
    fn snapshot_refresh_shifts_browse_index_when_front_drains() {
        let mut state = test_state(None);
        state.queue.push("a".into());
        state.queue.push("b".into());
        state.queue.push("c".into());
        state.recall_step(-1); // browsing "c" at index 2
        assert_eq!(state.recall.as_ref().unwrap().index, 2);

        // Two entries drain server-side; refresh with just "c" remaining. The
        // browse follows "c" by id to its new front position.
        let c = state.queue.entries()[2].clone();
        state.set_queue_snapshot(vec![c]);
        assert_eq!(state.recall.as_ref().unwrap().index, 0);
        assert_eq!(composer_text(&state), "c");
    }

    #[test]
    fn snapshot_refresh_cancels_browse_when_browsed_entry_drains() {
        let mut state = test_state(None);
        state.queue.push("a".into());
        state.queue.push("b".into());
        // Browse the oldest ("a", index 0) by walking up twice.
        state.recall_step(-1);
        state.recall_step(-1);
        assert_eq!(state.recall.as_ref().unwrap().index, 0);
        let browsed = composer_text(&state);

        // "a" drained; refresh with only "b". The browsed entry is gone, so the
        // browse ends with the edited text retained as a draft.
        let b = state.queue.entries()[1].clone();
        state.set_queue_snapshot(vec![b]);
        assert!(state.recall.is_none());
        assert_eq!(composer_text(&state), browsed);
    }

    fn cmd(name: &str) -> AvailableCommand {
        AvailableCommand {
            name: name.to_string(),
            description: String::new(),
            accepts_input: false,
            input_hint: None,
        }
    }

    fn state_with_commands(names: &[&str]) -> StructuredViewState {
        let endpoint = DaemonEndpoint::new(
            "http://127.0.0.1:8080".to_string(),
            None,
            Source::LocalDaemon,
        );
        let http = HttpClient::new(endpoint.clone()).expect("build test http client");
        let mut state = StructuredViewState::new("test-session".to_string(), endpoint, http, None);
        state.transcript.available_commands = names.iter().map(|n| cmd(n)).collect();
        state
    }

    #[test]
    fn slash_picker_opens_on_matches_and_accept_inserts_without_submitting() {
        let mut miss = state_with_commands(&["compact"]);
        miss.composer.insert_str("/zzz");
        assert!(!miss.slash_picker_open(), "no matches keeps it closed");
        let mut state = state_with_commands(&["compact", "clear"]);
        assert!(!state.slash_picker_open());
        state.composer.insert_str("/comp");
        assert!(state.slash_picker_open());
        assert_eq!(state.slash_matches()[0].name, "compact");
        assert!(state.accept_selected_slash());
        assert_eq!(composer_text(&state), "/compact ");
        // Trailing space means the composer is no longer a bare slash
        // query, so the picker closes after accepting.
        assert!(!state.slash_picker_open());
    }

    #[test]
    fn slash_selection_clamps_and_follows_shrinking_matches() {
        let mut state = state_with_commands(&["compact", "compactor", "comparable"]);
        state.composer.insert_str("/comp");
        assert_eq!(state.slash_selected, 0);
        state.move_slash_selection(-1);
        assert_eq!(state.slash_selected, 0, "clamps at top");
        state.move_slash_selection(99);
        assert_eq!(state.slash_selected, 2, "clamps at bottom");
        // The command list shrinks under the cursor.
        state.transcript.available_commands = vec![cmd("compact")];
        state.reconcile_slash_selection();
        assert_eq!(state.slash_selected, 0);
    }

    #[test]
    fn dismiss_latches_query_and_reopens_on_change() {
        let mut state = state_with_commands(&["compact"]);
        state.composer.insert_str("/comp");
        assert!(state.slash_picker_open());
        state.dismiss_slash();
        assert!(
            !state.slash_picker_open(),
            "dismissed exact query stays closed"
        );
        // Typing more changes the query, which reconcile clears.
        state.composer.insert_str("a");
        state.reconcile_slash_selection();
        assert!(state.slash_picker_open(), "query change reopens picker");
    }

    fn notify_snapshot(notifications: serde_json::Value) -> UiSnapshot {
        serde_json::from_value(serde_json::json!({
            "entries": [],
            "notifications": notifications,
        }))
        .expect("snapshot deserializes")
    }

    #[test]
    fn first_snapshot_and_seq_rollback_rebaseline_without_toasting() {
        // test_state uses session "s-1".
        let mut state = test_state(None);
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([
            {"seq": 50, "plugin_id": "p", "tone": "info", "title": "old"}
        ])));
        assert!(
            state.next_plugin_toast().is_none(),
            "pre-open notifications stay silent"
        );
        assert_eq!(state.plugin_notify.last_seen_seq, 50);
        // Daemon restarts: seq ring resets, max seq drops below the watermark.
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([
            {"seq": 1, "plugin_id": "p", "tone": "info", "title": "fresh"}
        ])));
        assert!(state.next_plugin_toast().is_none());
        assert_eq!(state.plugin_notify.last_seen_seq, 1);
    }

    #[test]
    fn later_snapshot_enqueues_only_new_matching_once() {
        let mut state = test_state(None);
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([
            {"seq": 1, "plugin_id": "p", "tone": "info", "title": "old"}
        ])));
        // seq 2 (global) and seq 3 (this session) are new; seq 4 targets
        // another session and must not toast here.
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([
            {"seq": 1, "plugin_id": "p", "tone": "info", "title": "old"},
            {"seq": 2, "plugin_id": "p", "tone": "info", "title": "global"},
            {"seq": 3, "plugin_id": "p", "tone": "warn", "title": "mine", "session_id": "s-1"},
            {"seq": 4, "plugin_id": "p", "tone": "info", "title": "other", "session_id": "s-2"}
        ])));
        assert_eq!(state.next_plugin_toast().unwrap().title, "global");
        assert_eq!(state.next_plugin_toast().unwrap().title, "mine");
        assert!(state.next_plugin_toast().is_none());

        // Re-polling the same snapshot enqueues nothing new.
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([
            {"seq": 4, "plugin_id": "p", "tone": "info", "title": "other", "session_id": "s-2"}
        ])));
        assert!(state.next_plugin_toast().is_none());
    }

    #[test]
    fn pending_queue_is_bounded_dropping_oldest() {
        let mut state = test_state(None);
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!([])));
        let many: Vec<serde_json::Value> = (1..=MAX_PENDING_PLUGIN_TOASTS as u64 + 5)
            .map(|seq| serde_json::json!({"seq": seq, "plugin_id": "p", "tone": "info", "title": format!("n{seq}")}))
            .collect();
        state.ingest_plugin_ui(notify_snapshot(serde_json::json!(many)));
        assert_eq!(state.plugin_notify.pending.len(), MAX_PENDING_PLUGIN_TOASTS);
        // Oldest dropped: the front is n6, not n1.
        assert_eq!(state.next_plugin_toast().unwrap().title, "n6");
    }

    #[test]
    fn approval_selection_tracks_nonce_as_pending_list_advances() {
        use super::super::reducer::PendingApproval;

        let pending = |nonce: &str| PendingApproval {
            nonce: nonce.into(),
            title: "Read file".into(),
            kind: "read".into(),
            args: String::new(),
            destructive: false,
            options: Vec::new(),
            choice: false,
        };
        let mut state = test_state(None);
        state.transcript.pending_approvals = vec![pending("approval-b"), pending("approval-c")];
        state.reconcile_selection();
        assert_eq!(state.selected_approval.as_deref(), Some("approval-b"));
        assert_eq!(state.focus, Focus::Approval);

        state.transcript.pending_approvals.remove(0);
        state.reconcile_selection();
        assert_eq!(state.selected_approval.as_deref(), Some("approval-c"));

        state.transcript.pending_approvals.clear();
        state.reconcile_selection();
        assert!(state.selected_approval.is_none());
        assert_eq!(state.focus, Focus::Composer);
    }
}
