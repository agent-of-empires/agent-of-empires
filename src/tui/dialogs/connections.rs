//! The Connections hub behind R: this computer's Web dashboard, plus its Daemon whenever the
//! Daemon needs attention. While the Daemon is offline it is also the home screen's takeover.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::home::bindings::{self, ActionId};
use crate::tui::styles::Theme;

/// How long after a Serve chord the next one still counts as the same press. Above the common
/// OS key-repeat delays (225 to 660 ms), so a held key's first repeat falls inside it.
const SEPARATE_PRESS: Duration = Duration::from_millis(700);

/// Who can fix a Daemon that serves this protocol from another aoe version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkewRemedy {
    Restart(crate::daemon::DaemonIncarnation),
    Command,
    Manual,
    Newer,
}

/// Why the Daemon row is listed. A healthy Daemon has no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAttention {
    Offline,
    /// An older local Daemon this aoe can restart in place: this incarnation only.
    Outdated(crate::daemon::DaemonIncarnation),
    /// An older Daemon aoe launched, under `--no-autostart`: the user runs the restart.
    OutdatedCommand,
    /// An older Daemon that something other than this aoe has to restart.
    OutdatedManual,
    DaemonNewer,
    Restarting,
    RestartFailed,
    OutcomeUnknown,
    ReadOnly,
    NativeUnavailable,
    /// Connected and working, but another aoe version. Not a takeover.
    VersionSkew(SkewRemedy),
}

impl DaemonAttention {
    /// The older Daemon `r` can restart in place.
    pub fn restartable(self) -> Option<crate::daemon::DaemonIncarnation> {
        match self {
            DaemonAttention::Outdated(daemon)
            | DaemonAttention::VersionSkew(SkewRemedy::Restart(daemon)) => Some(daemon),
            _ => None,
        }
    }

    /// The footer's one-state label for the R entry.
    pub fn footer_label(self) -> &'static str {
        match self {
            DaemonAttention::Offline => "Daemon offline",
            DaemonAttention::Outdated(_)
            | DaemonAttention::OutdatedCommand
            | DaemonAttention::OutdatedManual
            | DaemonAttention::VersionSkew(
                SkewRemedy::Restart(_) | SkewRemedy::Command | SkewRemedy::Manual,
            ) => "Daemon outdated",
            DaemonAttention::DaemonNewer | DaemonAttention::VersionSkew(SkewRemedy::Newer) => {
                "Daemon newer"
            }
            DaemonAttention::Restarting => "Daemon restarting",
            DaemonAttention::RestartFailed => "Restart failed",
            DaemonAttention::OutcomeUnknown => "Runtime outcome unknown",
            DaemonAttention::ReadOnly => "Unavailable",
            DaemonAttention::NativeUnavailable => "Native unavailable",
        }
    }

    /// A problem is red and outranks a limit, which is dim.
    pub fn is_problem(self) -> bool {
        matches!(
            self,
            DaemonAttention::Offline
                | DaemonAttention::Outdated(_)
                | DaemonAttention::OutdatedCommand
                | DaemonAttention::OutdatedManual
                | DaemonAttention::DaemonNewer
                | DaemonAttention::VersionSkew(_)
                | DaemonAttention::RestartFailed
                | DaemonAttention::OutcomeUnknown
        )
    }

    /// Whether this state replaces the home screen, because no Daemon is serving it.
    fn is_takeover(self) -> bool {
        !matches!(
            self,
            DaemonAttention::OutcomeUnknown
                | DaemonAttention::ReadOnly
                | DaemonAttention::NativeUnavailable
                | DaemonAttention::VersionSkew(_)
        )
    }

    /// The r key's button and footer hint; `None` while a restart is running.
    fn action(self) -> Option<(&'static str, &'static str)> {
        match self {
            DaemonAttention::Outdated(_) | DaemonAttention::VersionSkew(SkewRemedy::Restart(_)) => {
                Some(("Restart Daemon", " restart  "))
            }
            DaemonAttention::OutdatedCommand
            | DaemonAttention::OutdatedManual
            | DaemonAttention::DaemonNewer
            | DaemonAttention::VersionSkew(_) => Some(("Check again", " check again  ")),
            DaemonAttention::Restarting => None,
            _ => Some(("Reconnect", " reconnect  ")),
        }
    }

    fn status(self) -> &'static str {
        match self {
            DaemonAttention::Offline => "Not responding",
            DaemonAttention::Outdated(_)
            | DaemonAttention::OutdatedCommand
            | DaemonAttention::OutdatedManual
            | DaemonAttention::VersionSkew(
                SkewRemedy::Restart(_) | SkewRemedy::Command | SkewRemedy::Manual,
            ) => "Outdated",
            DaemonAttention::DaemonNewer | DaemonAttention::VersionSkew(SkewRemedy::Newer) => {
                "Newer than this aoe"
            }
            DaemonAttention::Restarting => "Restarting",
            DaemonAttention::RestartFailed => "Restart failed",
            DaemonAttention::OutcomeUnknown => "Outcome unknown",
            DaemonAttention::ReadOnly => "Read-only",
            DaemonAttention::NativeUnavailable => "Native unavailable",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            DaemonAttention::Offline => {
                "Your Sessions keep running in tmux, but the list can't update until it's back."
            }
            DaemonAttention::Outdated(_) | DaemonAttention::VersionSkew(SkewRemedy::Restart(_)) => {
                "It's from before your last aoe upgrade and must restart to match. Your Sessions keep running in tmux."
            }
            DaemonAttention::OutdatedCommand => "Run `aoe serve --restart`, then check again.",
            DaemonAttention::VersionSkew(SkewRemedy::Command) => "Run `aoe serve --restart`.",
            DaemonAttention::OutdatedManual => {
                "aoe didn't start this Daemon, so restart it from its terminal or service manager, then check again."
            }
            DaemonAttention::VersionSkew(SkewRemedy::Manual) => {
                "aoe didn't start this Daemon, so restart it from its terminal or service manager."
            }
            DaemonAttention::DaemonNewer => {
                "A newer aoe started this Daemon. Update this aoe, then check again."
            }
            DaemonAttention::VersionSkew(SkewRemedy::Newer) => {
                "A newer aoe started this Daemon. Update this aoe."
            }
            DaemonAttention::Restarting => "Your Sessions keep running in tmux.",
            DaemonAttention::RestartFailed => {
                "Your Sessions keep running in tmux. Reconnect checks where the Daemon stands."
            }
            DaemonAttention::OutcomeUnknown => {
                "A change was sent, but whether it applied isn't known yet. Check the list before you retry it."
            }
            DaemonAttention::ReadOnly => {
                "This Daemon refuses changes, so creating, deleting and similar actions don't work here."
            }
            DaemonAttention::NativeUnavailable => {
                "Sessions can be listed and changed, but not attached to or typed into from this terminal."
            }
        }
    }
}

/// What the Web dashboard row says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebState {
    Off,
    /// Served, with how it's reachable ("Tailscale", "Cloudflare", "Local network").
    On(Option<&'static str>),
    Disabled,
    NeedsDaemon,
    /// A launch failed while no view was open; Enter on the row shows why, once.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Daemon,
    Web,
}

pub struct ConnectionsView {
    host: Option<String>,
    daemon: Option<DaemonAttention>,
    /// Why the Daemon couldn't be reached, when offline.
    reason: Option<String>,
    web: WebState,
    selected: usize,
    row_rects: Vec<(Row, Rect)>,
    /// The last Serve chord while no other key has arrived, starting with the one that opened
    /// the hub; a held key keeps renewing it.
    last_serve: Option<Instant>,
}

impl ConnectionsView {
    pub fn new(daemon: Option<DaemonAttention>, web: WebState) -> Self {
        let mut view = Self {
            host: host_name(),
            daemon,
            reason: None,
            web,
            selected: 0,
            row_rects: Vec::new(),
            last_serve: None,
        };
        // A failed launch opens on its row, so Enter shows why at once.
        if view.web == WebState::Failed {
            view.selected = view
                .rows()
                .iter()
                .position(|row| *row == Row::Web)
                .unwrap_or(0);
        }
        view
    }

    /// The home screen's takeover while the Daemon can't be reached. `launch_failed`: a Web
    /// dashboard start hidden with Esc failed, and Enter shows why.
    pub fn offline(attention: DaemonAttention, reason: Option<&str>, launch_failed: bool) -> Self {
        let web = if launch_failed {
            WebState::Failed
        } else {
            WebState::NeedsDaemon
        };
        Self {
            reason: reason.map(str::to_owned),
            ..Self::new(Some(attention), web)
        }
    }

    /// Opened by the Serve chord at `now`, which a second press must be separate from.
    pub fn opened_by_serve(self, now: Instant) -> Self {
        Self {
            last_serve: Some(now),
            ..self
        }
    }

    /// Follow the Daemon and Web dashboard while open, keeping the selected row.
    pub fn refresh(&mut self, daemon: Option<DaemonAttention>, web: WebState) {
        let selected = self.rows().get(self.selected).copied();
        self.daemon = daemon;
        self.web = web;
        self.selected = self
            .rows()
            .iter()
            .position(|row| Some(*row) == selected)
            .unwrap_or(0);
    }

    /// Extra text under the Daemon row while it is open, replacing any earlier text.
    pub fn set_reason(&mut self, reason: Option<String>) {
        self.reason = reason;
    }

    /// The Web dashboard row's state, so a refresh can keep a known transport.
    pub fn web(&self) -> &WebState {
        &self.web
    }

    fn rows(&self) -> Vec<Row> {
        self.daemon
            .map(|_| Row::Daemon)
            .into_iter()
            .chain([Row::Web])
            .collect()
    }

    fn offline_takeover(&self) -> bool {
        self.daemon.is_some_and(DaemonAttention::is_takeover)
    }

    fn restartable(&self) -> bool {
        self.daemon
            .is_some_and(|daemon| daemon.restartable().is_some())
    }

    /// The [ r ... ] button: on a takeover, or for an older Daemon that is still serving.
    fn shows_restart_action(&self) -> bool {
        self.offline_takeover() || self.restartable()
    }

    /// Enter on the Web dashboard row submits; the Daemon row has nothing to open. The Serve
    /// key that opened the hub submits from any row, except on a takeover, once it is a
    /// separate press: 700 ms after the last one, or after any other key. A key-repeat event
    /// never counts.
    pub fn handle_key(&mut self, key: KeyEvent, strict: bool, now: Instant) -> DialogResult<()> {
        let rows = self.rows();
        if !self.offline_takeover() && bindings::is_bound(ActionId::Serve, strict, &key) {
            let held = key.kind == KeyEventKind::Repeat
                || self
                    .last_serve
                    .is_some_and(|last| now.saturating_duration_since(last) < SEPARATE_PRESS);
            if !held {
                return DialogResult::Submit(());
            }
            self.last_serve = Some(now);
            return DialogResult::Continue;
        }
        self.last_serve = None;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => DialogResult::Cancel,
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                DialogResult::Continue
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(rows.len() - 1);
                DialogResult::Continue
            }
            KeyCode::Enter if rows.get(self.selected) == Some(&Row::Web) => {
                DialogResult::Submit(())
            }
            _ => DialogResult::Continue,
        }
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<()>> {
        let hit = super::hit(&self.row_rects, col, row)?;
        self.selected = self.rows().iter().position(|r| *r == hit).unwrap_or(0);
        Some(match hit {
            Row::Web => DialogResult::Submit(()),
            Row::Daemon => DialogResult::Continue,
        })
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        const NAME: usize = 18;
        // A row is marker, dot, space and the padded name before its status; details align under it.
        const INDENT: usize = NAME + 3;
        // Narrow terminals shrink the dialog, so the details wrap to what's really there.
        let width = area.width.min(76);
        let inner_width = width.saturating_sub(4) as usize;
        let detail_width = inner_width.saturating_sub(INDENT);
        let dim = Style::default().fg(theme.dimmed);
        let key = Style::default().fg(theme.accent).bold();

        let mut lines: Vec<Line> = vec![
            Line::from(Span::styled(
                self.host
                    .as_deref()
                    .map_or("THIS COMPUTER".to_string(), |host| {
                        format!("THIS COMPUTER \u{00B7} {host}")
                    }),
                dim,
            )),
            Line::raw(""),
        ];
        // Line index of each row's first line, for click targets.
        let mut row_lines = Vec::new();
        for (i, row) in self.rows().into_iter().enumerate() {
            let selected = i == self.selected;
            let (dot, dot_color, name, status, status_style, details) = match row {
                Row::Daemon => {
                    let attention = self.daemon.expect("daemon row");
                    let color = if attention.is_problem() {
                        theme.error
                    } else {
                        theme.dimmed
                    };
                    let mut details = super::info::wrap_to_width(attention.detail(), detail_width);
                    if let Some(reason) = self.reason.as_deref() {
                        details.extend(super::info::wrap_to_width(reason, detail_width));
                    }
                    (
                        "\u{25CF}",
                        color,
                        "Daemon",
                        attention.status().to_string(),
                        Style::default().fg(theme.text),
                        details,
                    )
                }
                Row::Web => {
                    let name = if cfg!(feature = "web") {
                        "Web dashboard"
                    } else {
                        "API server"
                    };
                    let (dot, color, status, style) = match &self.web {
                        WebState::On(via) => (
                            "\u{25CF}",
                            theme.running,
                            via.map_or("On".to_string(), |via| format!("On \u{00B7} {via}")),
                            Style::default().fg(theme.text),
                        ),
                        WebState::Off => (
                            "\u{25CB}",
                            theme.dimmed,
                            if cfg!(feature = "web") {
                                "Off \u{00B7} use AoE in a browser or on your phone".to_string()
                            } else {
                                "Off".to_string()
                            },
                            Style::default().fg(theme.text),
                        ),
                        WebState::Disabled => (
                            "\u{25CB}",
                            theme.dimmed,
                            "Off \u{00B7} the aoe.web plugin is disabled".to_string(),
                            dim,
                        ),
                        WebState::NeedsDaemon => (
                            "\u{25CB}",
                            theme.dimmed,
                            "Needs the Daemon".to_string(),
                            dim,
                        ),
                        WebState::Failed => (
                            "\u{25CF}",
                            theme.error,
                            "Didn't start \u{00B7} Enter shows why".to_string(),
                            Style::default().fg(theme.text),
                        ),
                    };
                    (dot, color, name, status, style, Vec::new())
                }
            };
            row_lines.push((row, lines.len()));
            let marker = if selected { ">" } else { " " };
            let name_style = if selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            let mut line = Line::from(vec![
                Span::styled(marker, key),
                Span::styled(dot, Style::default().fg(dot_color)),
                Span::raw(" "),
                Span::styled(format!("{name:<NAME$}"), name_style),
                Span::styled(status, status_style),
            ]);
            if selected {
                line = line.style(Style::default().bg(theme.selection));
            }
            lines.push(line);
            let indent = " ".repeat(INDENT);
            for detail in details {
                lines.push(Line::from(Span::styled(format!("{indent}{detail}"), dim)));
            }
            if row == Row::Daemon && self.shows_restart_action() {
                lines.push(Line::raw(""));
                if let Some((button, _)) = self.daemon.and_then(DaemonAttention::action) {
                    lines.push(Line::from(vec![
                        Span::raw(indent.clone()),
                        Span::styled("[ ", key),
                        Span::styled("r", key),
                        Span::styled(format!(" {button} ]"), key),
                    ]));
                    lines.push(Line::raw(""));
                }
            }
        }
        lines.push(Line::raw(""));
        let takeover_hint = self
            .daemon
            .filter(|_| self.offline_takeover())
            .map(DaemonAttention::action);
        let hints: Vec<(&str, &str)> = if let Some(hint) = takeover_hint {
            match hint.map(|(_, hint)| hint) {
                None => vec![("Ctrl+C", " quit without waiting")],
                Some(hint) if self.web == WebState::Failed => vec![
                    ("r", hint),
                    ("Enter", " why it didn't start  "),
                    ("q", " quit"),
                ],
                Some(hint) => vec![("r", hint), ("q", " quit")],
            }
        } else {
            let restart = self.restartable().then_some(("r", " restart  "));
            let moves = (self.rows().len() > 1).then_some(("\u{2191}\u{2193}", " move  "));
            restart
                .into_iter()
                .chain(moves)
                .chain([("Enter", " open  "), ("Esc", " close")])
                .collect()
        };
        lines.push(Line::from(
            hints
                .into_iter()
                .flat_map(|(k, d)| [Span::styled(k, key), Span::styled(d, dim)])
                .collect::<Vec<_>>(),
        ));

        let height = lines.len() as u16 + 4;
        let block = super::dialog_block(" Connections ", theme);
        let (_, inner) = super::render_dialog_frame(frame, area, width, height, block);
        let body = inner.inner(Margin::new(1, 1));
        self.row_rects = row_lines
            .into_iter()
            .filter(|(_, line)| (*line as u16) < body.height)
            .map(|(row, line)| (row, Rect::new(body.x, body.y + line as u16, body.width, 1)))
            .collect();
        frame.render_widget(Paragraph::new(lines), body);
    }
}

/// This computer's name, without its domain ("mac-studio", not "mac-studio.local").
fn host_name() -> Option<String> {
    let name = nix::unistd::gethostname().ok()?.into_string().ok()?;
    let short = name.split('.').next().unwrap_or_default();
    (!short.is_empty()).then(|| short.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn screen(view: &mut ConnectionsView) -> String {
        screen_at(view, 100)
    }

    fn screen_at(view: &mut ConnectionsView, width: u16) -> String {
        let buffer = crate::tui::dialogs::test_render::draw(width, 30, |frame, theme| {
            view.render(frame, frame.area(), theme)
        });
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn rows_say_what_the_daemon_and_web_dashboard_are_doing() {
        let web = if cfg!(feature = "web") {
            "Web dashboard"
        } else {
            "API server"
        };
        let offline = || {
            ConnectionsView::offline(DaemonAttention::Offline, Some("connection refused"), false)
        };
        // (view, text shown, text absent)
        let takeover = |attention, reason| ConnectionsView::offline(attention, Some(reason), false);
        let cases: [(ConnectionsView, &[&str], &[&str]); 16] = [
            // A reachable older Daemon is not "not responding", and the fix is a restart.
            (
                takeover(
                    DaemonAttention::Outdated(crate::daemon::DaemonIncarnation::sample("old")),
                    "Daemon protocol 3, this aoe 4",
                ),
                &[
                    "Outdated",
                    "Daemon protocol 3, this aoe 4",
                    "[ r Restart Daemon ]",
                    "r restart",
                    "q quit",
                ],
                &["Not responding", "Reconnect", "Check again"],
            ),
            // Nothing this aoe may restart: instructions, and r only re-checks.
            (
                takeover(
                    DaemonAttention::OutdatedCommand,
                    "Daemon protocol 3, this aoe 4",
                ),
                &["Outdated", "aoe serve --restart", "[ r Check again ]"],
                &[
                    "Not responding",
                    "Restart Daemon",
                    "service manager",
                    "didn't start",
                ],
            ),
            (
                takeover(
                    DaemonAttention::OutdatedManual,
                    "Daemon protocol 3, this aoe 4",
                ),
                &["Outdated", "service manager", "[ r Check again ]"],
                &["Not responding", "Restart Daemon"],
            ),
            (
                takeover(
                    DaemonAttention::DaemonNewer,
                    "Daemon protocol 5, this aoe 4",
                ),
                &[
                    "Newer than this aoe",
                    "Update this aoe",
                    "[ r Check again ]",
                ],
                &["Not responding", "Restart Daemon"],
            ),
            (
                takeover(DaemonAttention::Restarting, "Applying data migrations"),
                &["Restarting", "Applying data migrations", "Ctrl+C quit"],
                &["[ r", "q quit"],
            ),
            (
                takeover(DaemonAttention::RestartFailed, "bind failed"),
                &["Restart failed", "bind failed", "[ r Reconnect ]"],
                &["Restart Daemon"],
            ),
            // Healthy: no Daemon row and one row, so no move hint.
            (
                ConnectionsView::new(None, WebState::Off),
                &[web, "Off", "Enter open", "Esc close"],
                &["Daemon", "move"],
            ),
            (
                ConnectionsView::new(None, WebState::On(Some("Tailscale"))),
                &["On \u{00B7} Tailscale"],
                &["Daemon"],
            ),
            (
                ConnectionsView::new(Some(DaemonAttention::OutcomeUnknown), WebState::On(None)),
                &["Daemon", "Outcome unknown", "Check the list", "move"],
                &["Reconnect"],
            ),
            (
                ConnectionsView::new(Some(DaemonAttention::ReadOnly), WebState::Off),
                &["Read-only", "refuses changes"],
                &[],
            ),
            (
                ConnectionsView::new(
                    Some(DaemonAttention::VersionSkew(SkewRemedy::Command)),
                    WebState::Off,
                ),
                &["Outdated", "aoe serve --restart"],
                &["check again", "Check again"],
            ),
            (
                ConnectionsView::new(
                    Some(DaemonAttention::VersionSkew(SkewRemedy::Newer)),
                    WebState::Off,
                ),
                &["Newer than this aoe", "Update this aoe"],
                &["check again", "Check again"],
            ),
            (
                ConnectionsView::new(None, WebState::Disabled),
                &["aoe.web plugin is disabled"],
                &[],
            ),
            // The takeover after a hidden start failed: its row and how to see why.
            (
                ConnectionsView::offline(
                    DaemonAttention::Offline,
                    Some("connection refused"),
                    true,
                ),
                &[
                    "Didn't start \u{00B7} Enter shows why",
                    "why it didn't start",
                    "reconnect",
                ],
                &["Needs the Daemon"],
            ),
            (
                ConnectionsView::new(None, WebState::Failed),
                &["Didn't start \u{00B7} Enter shows why"],
                &["Off"],
            ),
            // The offline takeover: what still works, the reason, and today's r and q.
            (
                offline(),
                &[
                    "Not responding",
                    "keep running in tmux",
                    "connection refused",
                    "Needs the Daemon",
                    "[ r Reconnect ]",
                    "r reconnect",
                    "q quit",
                ],
                &["Esc close", "Enter open"],
            ),
        ];
        for (mut view, shown, absent) in cases {
            let text = screen(&mut view);
            for needle in shown {
                assert!(text.contains(needle), "{needle:?} missing\n{text}");
            }
            for needle in absent {
                assert!(!text.contains(needle), "{needle:?} present\n{text}");
            }
        }

        // A detail one cell wider than the space under the indent wraps its last cell, not cuts it.
        let fill = "x".repeat(51);
        let text = screen(&mut ConnectionsView::offline(
            DaemonAttention::Offline,
            Some(&format!("{fill}Q")),
            false,
        ));
        let lines: Vec<&str> = text.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.contains(&fill))
            .expect("the detail line is missing");
        assert_eq!(
            lines.get(at + 1).map(|line| line.trim_matches([' ', '│'])),
            Some("Q"),
            "the last cell did not wrap onto its own line\n{text}"
        );

        // A narrow terminal shrinks the dialog and wraps its details rather than cutting them.
        let text = screen_at(&mut offline(), 50);
        for needle in ["back.", "connection refused", "[ r Reconnect ]"] {
            assert!(
                text.contains(needle),
                "{needle:?} missing at 50 columns\n{text}"
            );
        }
    }

    /// #5832: the second Serve chord must be a separate press, in either mode. Times are
    /// offsets from the chord that opened the hub.
    #[test]
    fn the_second_serve_chord_opens_the_dashboard_only_as_a_separate_press() {
        let ms = Duration::from_millis;
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let repeat =
            |key: KeyEvent| KeyEvent::new_with_kind(key.code, key.modifiers, KeyEventKind::Repeat);
        // A held key: the first repeat after a 500 ms OS delay, then one every 33 ms for 2 s.
        let held: Vec<Duration> = std::iter::once(ms(500))
            .chain((1..=60).map(|i| ms(500 + 33 * i)))
            .collect();
        for (strict, serve) in [
            (
                false,
                KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT),
            ),
            (
                true,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            ),
        ] {
            let cases: Vec<(&str, Vec<(Duration, KeyEvent)>, bool)> = vec![
                ("inside the gap", vec![(ms(150), serve)], false),
                ("after the gap", vec![(SEPARATE_PRESS, serve)], true),
                (
                    "a held key",
                    held.iter().map(|&at| (at, serve)).collect(),
                    false,
                ),
                (
                    "another key between",
                    vec![(ms(50), down), (ms(100), serve)],
                    true,
                ),
                (
                    "repeat events, however far apart",
                    (1..=3)
                        .map(|i| (SEPARATE_PRESS * 2 * i, repeat(serve)))
                        .collect(),
                    false,
                ),
                (
                    "a pause after a hold",
                    vec![(ms(500), serve), (ms(500) + SEPARATE_PRESS, serve)],
                    true,
                ),
            ];
            for (case, keys, opens) in cases {
                let opened = Instant::now();
                let mut view = ConnectionsView::new(Some(DaemonAttention::ReadOnly), WebState::Off)
                    .opened_by_serve(opened);
                let submitted = keys
                    .iter()
                    .map(|&(at, key)| view.handle_key(key, strict, opened + at))
                    .any(|result| matches!(result, DialogResult::Submit(())));
                assert_eq!(submitted, opens, "strict={strict}: {case}");
            }
        }
    }

    #[test]
    fn enter_opens_only_the_web_dashboard_row() {
        let press = |view: &mut ConnectionsView, code| {
            view.handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                false,
                Instant::now(),
            )
        };
        let mut view = ConnectionsView::new(None, WebState::Off);
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Submit(())
        ));
        assert!(matches!(
            press(&mut view, KeyCode::Esc),
            DialogResult::Cancel
        ));

        // With the Daemon row first, Enter on it does nothing; Down reaches the dashboard.
        let mut view = ConnectionsView::new(Some(DaemonAttention::ReadOnly), WebState::Off);
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Continue
        ));
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Down);
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Submit(())
        ));
        press(&mut view, KeyCode::Up);
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Continue
        ));

        // A failed launch opens on its own row, so the first Enter shows why.
        let mut failed = ConnectionsView::new(Some(DaemonAttention::ReadOnly), WebState::Failed);
        assert!(matches!(
            press(&mut failed, KeyCode::Enter),
            DialogResult::Submit(())
        ));

        // A refresh follows the Daemon and keeps the selected row when the rows change.
        press(&mut view, KeyCode::Down);
        view.refresh(None, WebState::On(None));
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Submit(())
        ));
        view.refresh(Some(DaemonAttention::OutcomeUnknown), WebState::On(None));
        assert!(matches!(
            press(&mut view, KeyCode::Enter),
            DialogResult::Submit(())
        ));
        assert!(screen(&mut view).contains("Outcome unknown"));
    }
}
