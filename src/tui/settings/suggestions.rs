//! The Profile's suggestion source switches. Each change saves through the Daemon at once.

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap},
};
use serde_json::{json, Value};

use crate::daemon::suggestions::{Provider, Snapshot};
use crate::plugin::suggestions::{AGENT_PROVIDER_ID, REFRESH_MINUTES as INTERVALS};
use crate::tui::components::text::{rendered_width, wrapped_line_count_with};
use crate::tui::styles::Theme;
use crate::tui::suggestions::{ago_label, plain_line};
use crate::tui::worker::Worker;

const RELOAD_EVERY: Duration = Duration::from_secs(2);
/// Where the kind checkboxes start, after their `Show:` label.
const KIND_INDENT: u16 = 10;

#[derive(Debug, Clone, PartialEq)]
enum Change {
    Prefs(Value),
    Source(Value),
    Fix(String),
}

struct Request {
    profile: String,
    /// The Daemon the change was chosen on; a write goes nowhere else.
    daemon: Option<String>,
    change: Option<Change>,
}

struct Response {
    profile: String,
    saved: bool,
    result: Result<Snapshot, String>,
    /// Shown over the reloaded values when a change had no effect.
    notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum Item {
    Homepage,
    Sidebar,
    Provider(String),
    Kinds(String),
    Refresh,
    Dismissed,
}

impl Item {
    fn key(&self) -> String {
        match self {
            Item::Homepage => "homepage".into(),
            Item::Sidebar => "sidebar".into(),
            Item::Provider(id) => format!("provider:{id}"),
            Item::Kinds(id) => format!("kinds:{id}"),
            Item::Refresh => "refresh".into(),
            Item::Dismissed => "dismissed".into(),
        }
    }
}

#[cfg(not(test))]
fn failed(error: crate::daemon::DaemonClientError, writing: bool) -> String {
    use crate::daemon::{ApiErrorCode, DaemonClientError};
    tracing::warn!(target: "tui.settings", error = %error, "suggestion settings request failed");
    match error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ProfileMismatch),
            ..
        } => "The Daemon now serves another Profile. Nothing was saved.".into(),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ReadOnly),
            ..
        } => "The Daemon is read-only. Nothing was changed.".into(),
        DaemonClientError::Status {
            code: Some(ApiErrorCode::CityhallMode),
            ..
        } => "CityHall does not allow this change. Nothing was changed.".into(),
        DaemonClientError::Status { .. } => {
            "The Daemon refused this request. Press r to reload before trying again.".into()
        }
        _ if writing => "Could not confirm the change was saved. Press r to check.".into(),
        _ => "Could not load suggestion settings. Press r to try again.".into(),
    }
}

#[cfg(not(test))]
async fn execute(
    request: &Request,
    saved: &mut bool,
) -> Result<(Snapshot, Option<String>), String> {
    let unreachable = |error: &dyn std::fmt::Display| {
        tracing::warn!(target: "tui.settings", error = %error, "no daemon for suggestion settings");
        String::from("Could not reach the Daemon. Press r to try again.")
    };
    let located = crate::acp::client::locate_daemon()
        .await
        .map_err(|e| unreachable(&e))?;
    let client = located.daemon_client().map_err(|e| unreachable(&e))?;
    let mut notice = None;
    if let Some(change) = &request.change {
        if request.daemon.as_deref() != Some(located.base_url.as_str()) {
            return Err("The Daemon changed. Nothing was saved. Press r to reload.".into());
        }
        match change {
            Change::Prefs(body) => client.set_suggestion_prefs(body).await,
            Change::Source(body) => client.set_suggestion_source(body).await,
            Change::Fix(provider) => client
                .run_suggestion_fix(provider, &request.profile)
                .await
                .map(|reached| {
                    if !reached {
                        notice = Some(
                            "The plugin is not running, so the fix did not start. \
                             Check it under Plugins."
                                .into(),
                        );
                    }
                }),
        }
        .map_err(|e| failed(e, true))?;
        *saved = true;
    }
    let mut snapshot = client.suggestions().await.map_err(|e| {
        let error = failed(e, false);
        if *saved {
            format!("The request was accepted, but settings could not be reloaded. {error}")
        } else {
            error
        }
    })?;
    if snapshot
        .profile
        .as_deref()
        .is_some_and(|served| served != request.profile)
    {
        return Err(
            "The Daemon serves another Profile's suggestions. Pick that Profile with { and }."
                .into(),
        );
    }
    snapshot.daemon = Some(located.base_url);
    Ok((snapshot, notice))
}

#[cfg(not(test))]
fn worker() -> Worker<Request, Response> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Worker::spawn("aoe-suggestion-settings", move |request: Request| {
        let mut saved = false;
        let outcome = match &runtime {
            Ok(runtime) => runtime.block_on(execute(&request, &mut saved)),
            Err(error) => Err(error.to_string()),
        };
        let (result, notice) = match outcome {
            Ok((snapshot, notice)) => (Ok(snapshot), notice),
            Err(error) => (Err(error), None),
        };
        Response {
            profile: request.profile,
            saved,
            result,
            notice,
        }
    })
}

/// Unit tests never reach a Daemon.
#[cfg(test)]
fn worker() -> Worker<Request, Response> {
    Worker::spawn("aoe-suggestion-settings", |request: Request| Response {
        profile: request.profile,
        saved: false,
        result: Err("No Daemon in unit tests".into()),
        notice: None,
    })
}

pub(super) struct SuggestionsSettings {
    profile: String,
    worker: Worker<Request, Response>,
    busy: bool,
    reload: bool,
    last_attempt: Instant,
    mutated: bool,
    refused_while_busy: bool,
    data: Option<Snapshot>,
    error: Option<String>,
    selected: Item,
    kind: usize,
    scroll: usize,
    /// Where the last frame drew each item, kinds before their row.
    hits: Vec<(Rect, Item, Option<usize>)>,
    dismissed: bool,
}

impl SuggestionsSettings {
    pub(super) fn new(profile: &str) -> Self {
        let mut pane = Self {
            profile: profile.into(),
            worker: worker(),
            busy: false,
            reload: true,
            last_attempt: Instant::now(),
            mutated: false,
            refused_while_busy: false,
            data: None,
            error: None,
            selected: Item::Homepage,
            kind: 0,
            scroll: 0,
            hits: Vec::new(),
            dismissed: false,
        };
        pane.tick();
        pane
    }

    pub(super) fn set_profile(&mut self, profile: &str) {
        if self.profile != profile {
            self.profile = profile.into();
            self.data = None;
            self.error = None;
            self.refused_while_busy = false;
            self.selected = Item::Homepage;
            self.hits.clear();
            self.reload = true;
        }
    }

    pub(super) fn reload(&mut self) {
        self.reload = true;
    }

    pub(super) fn tick(&mut self) -> bool {
        let mut changed = false;
        match self.worker.try_recv() {
            Ok(response) => {
                self.busy = false;
                changed = true;
                self.mutated |= response.saved;
                if response.profile == self.profile {
                    match response.result {
                        Ok(snapshot) => {
                            self.data = Some(snapshot);
                            if !self.refused_while_busy {
                                self.error = response.notice;
                            }
                            if !self.items().contains(&self.selected) {
                                self.selected = Item::Homepage;
                            }
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Err(TryRecvError::Disconnected) if self.busy => {
                self.busy = false;
                self.error = Some("Suggestion settings stopped. Reopen Settings.".into());
                changed = true;
            }
            _ => {}
        }
        if (self.reload || self.last_attempt.elapsed() >= RELOAD_EVERY) && !self.busy {
            self.reload = false;
            self.send(None);
            changed = true;
        }
        changed
    }

    pub(super) fn take_mutated(&mut self) -> bool {
        std::mem::take(&mut self.mutated)
    }

    fn send(&mut self, change: Option<Change>) {
        self.busy = true;
        self.last_attempt = Instant::now();
        self.worker.request(Request {
            profile: self.profile.clone(),
            daemon: self.data.as_ref().and_then(|d| d.daemon.clone()),
            change,
        });
    }

    /// Whether a provider plugin is installed, as the Daemon last said.
    pub(super) fn available(&self) -> bool {
        match &self.data {
            Some(data) => data.providers.iter().any(|p| p.id != AGENT_PROVIDER_ID),
            None => crate::plugin::registry()
                .active()
                .any(|p| p.manifest.suggestions.is_some()),
        }
    }

    fn items(&self) -> Vec<Item> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let mut items = vec![Item::Homepage, Item::Sidebar];
        for provider in &data.providers {
            items.push(Item::Provider(provider.id.clone()));
            if !provider.sources.is_empty() {
                items.push(Item::Kinds(provider.id.clone()));
            }
        }
        items.extend([Item::Refresh, Item::Dismissed]);
        items
    }

    fn provider(&self, id: &str) -> Option<(usize, &Provider)> {
        let providers = &self.data.as_ref()?.providers;
        providers.iter().enumerate().find(|(_, p)| p.id == id)
    }

    fn label(&self, item: &Item) -> String {
        let Some(data) = &self.data else {
            return String::new();
        };
        let on = |value| if value { "on" } else { "off" };
        match item {
            Item::Homepage => format!(
                "Show on homepage: {}\n    Up to 3 suggestions between the status line and the cards.",
                on(data.prefs.homepage)
            ),
            Item::Sidebar => format!(
                "Show in sidebar: {}\n    A collapsed Suggested Group at the bottom of the session list. \
                 Off by default.",
                on(data.prefs.sidebar)
            ),
            Item::Provider(id) => self.provider(id).map_or_else(String::new, |(i, p)| {
                let status = match (&p.error, p.updated_at) {
                    (Some(error), _) => match &p.fix {
                        Some(fix) => format!(
                            "{} · Enter: {}",
                            plain_line(error),
                            plain_line(&fix.label)
                        ),
                        None => plain_line(error),
                    },
                    _ if p.refreshing => "refreshing…".into(),
                    (None, Some(at)) => format!(
                        "updated {}",
                        ago_label(crate::time::Timestamp::now().as_unix_secs() - at)
                    ),
                    (None, None) => "waiting for first results".into(),
                };
                let usage = if p.uses_agent {
                    " · uses your Agent's usage"
                } else {
                    ""
                };
                format!(
                    "{}. {}  {}  {status}{usage}",
                    i + 1,
                    plain_line(&p.name),
                    on(p.enabled)
                )
            }),
            Item::Kinds(id) => self.provider(id).map_or_else(String::new, |(_, p)| {
                let kinds: Vec<_> = p.sources.iter().map(|s| plain_line(&s.label)).collect();
                format!("{} shows {}", plain_line(&p.name), kinds.join(", "))
            }),
            Item::Refresh => format!(
                "Refresh every (minutes): {}\n    Providers can refresh less often if they need to.",
                data.prefs.refresh_minutes
            ),
            Item::Dismissed => format!(
                "Dismissed suggestions: {} hidden for this Profile. Enter to show them.",
                data.items.iter().filter(|i| i.dismissed).count()
            ),
        }
    }

    fn select(&mut self, item: Item) {
        if self.selected != item {
            self.selected = item;
            self.kind = 0;
        }
    }

    fn move_row(&mut self, up: bool) {
        let mut items = self.items();
        let at = items.iter().position(|i| *i == self.selected).unwrap_or(0);
        let to = if up {
            at.saturating_sub(1)
        } else {
            (at + 1).min(items.len().saturating_sub(1))
        };
        if to < items.len() {
            self.select(items.swap_remove(to));
        }
    }

    fn change(&mut self, mut change: Change) {
        if self.busy {
            self.refused_while_busy = true;
            self.error =
                Some("A request is still running. Wait for it to finish, then try again.".into());
            return;
        }
        self.refused_while_busy = false;
        self.error = None;
        if let Change::Prefs(body) | Change::Source(body) = &mut change {
            body["expected_profile"] = self.profile.clone().into();
        }
        self.send(Some(change));
    }

    fn reorder(&mut self, up: bool) {
        let (Some(data), Item::Provider(id)) = (&self.data, &self.selected) else {
            return;
        };
        let mut order: Vec<&str> = data.providers.iter().map(|p| p.id.as_str()).collect();
        let Some(at) = order.iter().position(|p| p == id) else {
            return;
        };
        let to = if up {
            at.checked_sub(1)
        } else {
            Some(at + 1).filter(|to| *to < order.len())
        };
        if let Some(to) = to {
            order.swap(at, to);
            let body = json!({ "provider_order": order });
            self.change(Change::Prefs(body));
        }
    }

    fn step_interval(&mut self, back: bool) {
        let Some(data) = &self.data else {
            return;
        };
        let current = data.prefs.refresh_minutes;
        let next = if back {
            INTERVALS.iter().rev().find(|v| **v < current)
        } else {
            INTERVALS.iter().find(|v| **v > current)
        };
        let wrapped = INTERVALS[if back { INTERVALS.len() - 1 } else { 0 }];
        let body = json!({ "refresh_minutes": next.copied().unwrap_or(wrapped) });
        self.change(Change::Prefs(body));
    }

    /// Space switches the selected thing; Enter also runs a provider's fix.
    fn activate(&mut self, space: bool) {
        let Some(data) = &self.data else {
            return;
        };
        let change = match &self.selected {
            Item::Homepage => Change::Prefs(json!({ "homepage": !data.prefs.homepage })),
            Item::Sidebar => Change::Prefs(json!({ "sidebar": !data.prefs.sidebar })),
            Item::Refresh => return self.step_interval(false),
            Item::Dismissed => {
                self.dismissed = true;
                return;
            }
            Item::Provider(id) => match self.provider(id) {
                Some((_, p)) if space => {
                    Change::Prefs(json!({ "provider_enabled": { id: !p.enabled } }))
                }
                Some((_, p)) if p.fix.is_some() => Change::Fix(id.clone()),
                _ => return,
            },
            Item::Kinds(id) => {
                let Some(source) = self
                    .provider(id)
                    .and_then(|(_, p)| p.sources.get(self.kind))
                else {
                    return;
                };
                Change::Source(json!({
                    "provider_id": id,
                    "criterion": source.criterion,
                    "enabled": !source.enabled,
                }))
            }
        };
        self.change(change);
    }

    /// False for keys the Settings screen handles.
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up | KeyCode::Down if ctrl => self.reorder(key.code == KeyCode::Up),
            _ if ctrl => return false,
            KeyCode::Up | KeyCode::Char('k') => self.move_row(true),
            KeyCode::Down | KeyCode::Char('j') => self.move_row(false),
            KeyCode::Left | KeyCode::Char('h') => match self.selected {
                Item::Kinds(_) => self.kind = self.kind.saturating_sub(1),
                Item::Refresh => self.step_interval(true),
                _ => return false,
            },
            KeyCode::Right | KeyCode::Char('l') => match &self.selected {
                Item::Kinds(id) => {
                    let last = self
                        .provider(id)
                        .map_or(0, |(_, p)| p.sources.len().saturating_sub(1));
                    self.kind = (self.kind + 1).min(last);
                }
                Item::Refresh => self.step_interval(false),
                _ => {}
            },
            KeyCode::Enter => self.activate(false),
            KeyCode::Char(' ') => self.activate(true),
            KeyCode::Char('r') => {
                self.refused_while_busy = false;
                self.error = None;
                self.reload = true;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn handle_click(&mut self, col: u16, row: u16) -> bool {
        let at = Position::new(col, row);
        let Some((_, item, kind)) = self.hits.iter().find(|h| h.0.contains(at)).cloned() else {
            return false;
        };
        self.select(item);
        match kind {
            Some(kind) => {
                self.kind = kind;
                self.activate(true);
            }
            None if !matches!(self.selected, Item::Kinds(_) | Item::Refresh) => self.activate(true),
            None => {}
        }
        true
    }

    pub(super) fn wheel(&mut self, up: bool) -> bool {
        self.move_row(up);
        true
    }

    pub(super) fn take_dismissed(&mut self) -> bool {
        std::mem::take(&mut self.dismissed)
    }

    /// Each row as `(key, title, description)`, for the Settings search to score.
    pub(super) fn search_rows(&self) -> impl Iterator<Item = (String, String, String)> + '_ {
        self.items().into_iter().map(|item| {
            let label = self.label(&item);
            let (title, detail) = label.split_once('\n').unwrap_or((&label, ""));
            (item.key(), title.into(), detail.trim().into())
        })
    }

    pub(super) fn jump(&mut self, key: &str) {
        if let Some(item) = self.items().into_iter().find(|i| i.key() == key) {
            self.select(item);
        }
    }

    pub(super) fn hint(&self) -> &'static str {
        if self.busy {
            return "Updating… wait before changing another setting";
        }
        if self.data.is_none() {
            return "r reload · Esc back";
        }
        match &self.selected {
            Item::Homepage | Item::Sidebar => "Space on/off · r reload · Esc back",
            Item::Provider(id) if self.provider(id).is_some_and(|(_, p)| p.fix.is_some()) => {
                "Space on/off · Ctrl+↑/↓ reorder · Enter fix · Esc back"
            }
            Item::Provider(_) => "Space on/off · Ctrl+↑/↓ reorder · Esc back",
            Item::Kinds(_) => "←/→ pick · Space on/off · Esc back",
            Item::Refresh => "←/→ change · Esc back",
            Item::Dismissed => "Enter show · Esc back",
        }
    }

    /// Kind checkboxes, wrapped whole, as `(column, line, index, text)`.
    fn kinds(&self, id: &str, width: u16, focused: bool) -> Vec<(u16, u16, usize, String)> {
        let Some((_, provider)) = self.provider(id) else {
            return Vec::new();
        };
        let selected = focused && matches!(&self.selected, Item::Kinds(s) if s == id);
        let (mut x, mut y) = (KIND_INDENT, 0);
        provider
            .sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let text = format!(
                    "{}[{}] {}",
                    if selected && i == self.kind {
                        "›"
                    } else {
                        " "
                    },
                    if source.enabled { "x" } else { " " },
                    plain_line(&source.label)
                );
                let cells = (rendered_width(&text) as u16).min(width);
                if x > KIND_INDENT && x + cells > width {
                    (x, y) = (KIND_INDENT, y + 1);
                }
                let at = (x, y, i, text);
                x += cells + 1;
                at
            })
            .collect()
    }

    pub(super) fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, focused: bool) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if focused { theme.accent } else { theme.border }))
            .padding(Padding::horizontal(1))
            .title(" Suggestions ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.clear();

        let header = match &self.error {
            Some(error) => error.as_str(),
            None if self.data.is_none() => "Loading suggestion settings…",
            None => "Changes save at once, for this Profile.",
        };
        let height = |text: &str| {
            text.lines()
                .map(|line| {
                    wrapped_line_count_with(&Line::raw(line), inner.width, Wrap { trim: false })
                        as u16
                })
                .sum::<u16>()
        };
        let draw = |frame: &mut Frame, text: &str, style: Style, area: Rect| {
            frame.render_widget(
                Paragraph::new(text).wrap(Wrap { trim: false }).style(style),
                area,
            );
        };
        let dimmed = Style::default().fg(theme.dimmed);
        let header_rows = height(header).min(inner.height);
        let header_style = if self.error.is_some() {
            Style::default().fg(theme.error)
        } else {
            dimmed
        };
        draw(
            frame,
            header,
            header_style,
            Rect {
                height: header_rows,
                ..inner
            },
        );

        let top = inner.y.saturating_add(header_rows + 1).min(inner.bottom());
        let items = self.items();
        let first_provider = items.iter().position(|i| matches!(i, Item::Provider(_)));
        let rows: Vec<u16> = items
            .iter()
            .enumerate()
            .map(|(n, item)| {
                let body = match item {
                    Item::Kinds(id) => self
                        .kinds(id, inner.width, focused)
                        .last()
                        .map_or(1, |k| k.1 + 1),
                    _ => height(&format!("  {}", self.label(item))),
                };
                body + u16::from(Some(n) == first_provider)
            })
            .collect();
        let selected = items.iter().position(|i| *i == self.selected).unwrap_or(0);
        self.scroll = self.scroll.min(selected);
        while self.scroll < selected
            && rows[self.scroll..=selected].iter().sum::<u16>() > inner.bottom() - top
        {
            self.scroll += 1;
        }

        let mut y = top;
        for (n, item) in items.into_iter().enumerate().skip(self.scroll) {
            if Some(n) == first_provider && y < inner.bottom() {
                draw(
                    frame,
                    "Providers",
                    dimmed,
                    Rect::new(inner.x, y, inner.width, 1),
                );
                y += 1;
            }
            if y >= inner.bottom() {
                break;
            }
            let shown = (rows[n] - u16::from(Some(n) == first_provider)).min(inner.bottom() - y);
            let area = Rect::new(inner.x, y, inner.width, shown);
            let current = focused && item == self.selected;
            if let Item::Kinds(id) = &item {
                draw(frame, "    Show:", dimmed, Rect { height: 1, ..area });
                for (x, line, i, text) in self.kinds(id, inner.width, focused) {
                    if line >= shown {
                        break;
                    }
                    let cells = (rendered_width(&text) as u16).min(inner.width.saturating_sub(x));
                    let chip = Rect::new(inner.x + x, y + line, cells, 1);
                    let style = if current && i == self.kind {
                        Style::default().fg(theme.text).bg(theme.selection)
                    } else {
                        Style::default().fg(theme.text)
                    };
                    frame.render_widget(Paragraph::new(text).style(style), chip);
                    self.hits.push((chip, item.clone(), Some(i)));
                }
            } else {
                let errored = matches!(&item, Item::Provider(id)
                    if self.provider(id).is_some_and(|(_, p)| p.error.is_some()));
                let mut style = Style::default().fg(if errored { theme.error } else { theme.text });
                if current {
                    style = style.bg(theme.selection);
                }
                let marker = if current { "› " } else { "  " };
                draw(
                    frame,
                    &format!("{marker}{}", self.label(&item)),
                    style,
                    area,
                );
            }
            self.hits.push((area, item, None));
            y += shown;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::{Duration, Instant};

    type Sent = Receiver<(Option<String>, Option<Change>)>;

    /// A loaded pane whose Daemon records each request and refuses it.
    fn pane() -> (SuggestionsSettings, Sent) {
        let mut snapshot: Snapshot = serde_json::from_value(json!({
            "profile": "work", "items": [], "providers": [
                {"id": "github", "name": "GitHub", "sources": [
                    {"criterion": "review", "label": "Review requests"},
                    {"criterion": "ci", "label": "CI failures", "enabled": false}]},
                {"id": "linear", "name": "Linear"}]
        }))
        .unwrap();
        snapshot.daemon = Some("http://first".into());
        let (tx, rx) = channel();
        let mut pane = SuggestionsSettings::new("work");
        pane.worker = Worker::spawn("test", move |request: Request| {
            tx.send((request.daemon, request.change)).unwrap();
            Response {
                profile: request.profile,
                saved: false,
                result: Err("Refused".into()),
                notice: None,
            }
        });
        (pane.busy, pane.data) = (false, Some(snapshot));
        (pane, rx)
    }

    fn sent(rx: &Sent) -> Change {
        let (daemon, change) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(daemon.as_deref(), Some("http://first"));
        change.unwrap()
    }

    #[test]
    fn keys_send_only_the_chosen_change() {
        use KeyCode::{Char, Down, Right};
        let none = KeyModifiers::NONE;
        for (item, keys, expected) in [
            (
                Item::Homepage,
                vec![(Char(' '), none)],
                Change::Prefs(json!({"homepage": false, "expected_profile": "work"})),
            ),
            (
                Item::Provider("github".into()),
                vec![(Char(' '), none)],
                Change::Prefs(json!({"provider_enabled": {"github": false},
                    "expected_profile": "work"})),
            ),
            (
                Item::Provider("github".into()),
                vec![(Down, KeyModifiers::CONTROL)],
                Change::Prefs(json!({"provider_order": ["linear", "github"],
                    "expected_profile": "work"})),
            ),
            (
                Item::Kinds("github".into()),
                vec![(Right, none), (Char(' '), none)],
                Change::Source(json!({"provider_id": "github", "criterion": "ci",
                    "enabled": true, "expected_profile": "work"})),
            ),
        ] {
            let (mut pane, rx) = pane();
            pane.select(item);
            for (code, modifiers) in keys {
                assert!(pane.handle_key(KeyEvent::new(code, modifiers)));
            }
            assert_eq!(sent(&rx), expected);
        }
    }

    #[test]
    fn a_second_switch_while_busy_is_refused_visibly() {
        let (mut pane, rx) = pane();
        pane.activate(true);
        assert!(matches!(sent(&rx), Change::Prefs(_)));
        pane.select(Item::Sidebar);
        pane.activate(true);
        assert!(pane.error.as_deref().unwrap().contains("still running"));
        assert!(pane.hint().contains("wait"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_click_toggles_the_wrapped_kind_under_it_and_a_refusal_changes_nothing() {
        let (mut pane, rx) = pane();
        let mut terminal = Terminal::new(TestBackend::new(30, 40)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &Theme::default(), true))
            .unwrap();
        let chip = |kind| pane.hits.iter().find(|h| h.2 == Some(kind)).unwrap().0;
        let (first, second) = (chip(0), chip(1));
        assert!(second.y > first.y, "the second kind wraps");

        assert!(pane.handle_click(second.x + 2, second.y));
        assert!(matches!(sent(&rx), Change::Source(body) if body["criterion"] == "ci"));

        let deadline = Instant::now() + Duration::from_secs(5);
        while pane.busy && Instant::now() < deadline {
            pane.tick();
            std::thread::yield_now();
        }
        assert_eq!(pane.error.as_deref(), Some("Refused"));
        assert!(!pane.data.unwrap().providers[0].sources[1].enabled);
    }
}
