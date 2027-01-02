//! The Profile's suggestion source switches. Each change saves through the Daemon at once.

use std::future::Future;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap},
};
use serde_json::{json, Value};

use crate::daemon::suggestions::{Provider, Snapshot};
use crate::daemon::{ApiErrorCode, DaemonClientError, DaemonEndpoint};
use crate::plugin::suggestions::{AGENT_PROVIDER_ID, REFRESH_MINUTES as INTERVALS};
use crate::tui::components::text::{rendered_width, wrapped_line_count_with};
use crate::tui::styles::Theme;
use crate::tui::suggestions::{ago_label, plain_line, SettingsSuggestionOrigin};
use crate::tui::worker::Worker;

const RELOAD_EVERY: Duration = Duration::from_secs(2);
const UNCONFIRMED_CHANGE: &str = "Could not confirm the change was saved. Press r to check.";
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

#[derive(Debug, PartialEq, Eq)]
enum WriteOutcome {
    NotSaved,
    Saved,
    Uncertain,
}

struct Response {
    profile: String,
    outcome: WriteOutcome,
    result: Option<Result<Snapshot, String>>,
    endpoint: Option<DaemonEndpoint>,
    notice: Option<String>,
}

impl Response {
    fn failed(request: &Request, error: String) -> Self {
        let (result, notice) = if request.change.is_some() {
            (None, Some(error))
        } else {
            (Some(Err(error)), None)
        };
        Self {
            profile: request.profile.clone(),
            outcome: WriteOutcome::NotSaved,
            result,
            endpoint: None,
            notice,
        }
    }
}

fn kind_key(provider: &str, criterion: &str) -> String {
    json!(["kind", provider, criterion]).to_string()
}

const OTHER_PROFILE: &str =
    "The Daemon serves another Profile's suggestions. Pick that Profile with { and }.";

fn refusal_message(code: Option<ApiErrorCode>) -> &'static str {
    match code {
        Some(ApiErrorCode::ProfileMismatch) => {
            "The Daemon now serves another Profile. Nothing was saved."
        }
        Some(ApiErrorCode::ReadOnly) => "The Daemon is read-only. Nothing was changed.",
        Some(ApiErrorCode::CityhallMode) => {
            "CityHall does not allow this change. Nothing was changed."
        }
        _ => "The Daemon refused this request. Press r to reload before trying again.",
    }
}

/// Keep the mutation outcome even when the readback fails.
async fn execute_at(
    request: &Request,
    daemon: &str,
    mutation: impl Future<Output = Result<bool, DaemonClientError>>,
    read: impl Future<Output = Result<Snapshot, String>>,
) -> Response {
    let mut response = Response {
        profile: request.profile.clone(),
        outcome: WriteOutcome::NotSaved,
        result: None,
        endpoint: None,
        notice: None,
    };
    if let Some(change) = &request.change {
        if request.daemon.as_deref() != Some(daemon) {
            return Response::failed(
                request,
                "The Daemon changed. Nothing was saved. Press r to reload.".into(),
            );
        }
        let notice = match mutation.await {
            Ok(false) => {
                "The fix did not start because the plugin was not running. Check it under Plugins."
            }
            Ok(true) => {
                response.outcome = WriteOutcome::Saved;
                match change {
                    Change::Fix(_) => "The plugin was notified to run the fix.",
                    _ => "The change was saved.",
                }
            }
            Err(error) => {
                tracing::warn!(target: "tui.settings", error = %error, "suggestion settings write failed");
                // A timeout or unusable reply does not prove that the write was refused.
                match error {
                    DaemonClientError::Status { status, code, .. }
                        if status.is_client_error()
                            && status != reqwest::StatusCode::REQUEST_TIMEOUT =>
                    {
                        return Response::failed(request, refusal_message(code).into());
                    }
                    _ => {
                        response.outcome = WriteOutcome::Uncertain;
                        UNCONFIRMED_CHANGE
                    }
                }
            }
        };
        response.notice = Some(notice.into());
    }
    response.result = Some(read.await.and_then(|mut snapshot| {
        if snapshot
            .profile
            .as_deref()
            .is_some_and(|served| served != request.profile)
        {
            return Err(OTHER_PROFILE.into());
        }
        snapshot.daemon = Some(daemon.into());
        Ok(snapshot)
    }));
    response
}

#[derive(Debug, Clone, PartialEq)]
enum Click {
    Select,
    Activate,
    Kind(String),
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
    fn key(&self) -> Option<String> {
        Some(match self {
            Item::Homepage => "homepage".into(),
            Item::Sidebar => "sidebar".into(),
            Item::Provider(id) => format!("provider:{id}"),
            Item::Kinds(_) => return None,
            Item::Refresh => "refresh".into(),
            Item::Dismissed => "dismissed".into(),
        })
    }
}

fn read_failed(error: DaemonClientError) -> String {
    tracing::warn!(target: "tui.settings", error = %error, "suggestion settings read failed");
    match error {
        DaemonClientError::Status {
            code: Some(ApiErrorCode::ProfileMismatch),
            ..
        } => OTHER_PROFILE.into(),
        _ => "Could not load suggestion settings. Press r to try again.".into(),
    }
}

async fn execute(request: &Request) -> Response {
    let unreachable = |error: &dyn std::fmt::Display| {
        tracing::warn!(target: "tui.settings", error = %error, "no daemon for suggestion settings");
        Response::failed(
            request,
            "Could not reach the Daemon. Press r to try again.".into(),
        )
    };
    let located = match crate::acp::client::locate_daemon().await {
        Ok(located) => located,
        Err(error) => return unreachable(&error),
    };
    let base_url = located.base_url.clone();
    let auth = match crate::acp::client::HttpClient::new(located.clone()) {
        Ok(auth) => auth,
        Err(error) => return unreachable(&error),
    };
    let client = match auth.single_attempt_daemon_client().await {
        Ok(client) => client,
        Err(error) => return unreachable(&error),
    };
    let mut response = execute_at(
        request,
        &base_url,
        async {
            match &request.change {
                Some(Change::Prefs(body)) => client.set_suggestion_prefs(body).await.map(|()| true),
                Some(Change::Source(body)) => {
                    client.set_suggestion_source(body).await.map(|()| true)
                }
                Some(Change::Fix(provider)) => {
                    client.run_suggestion_fix(provider, &request.profile).await
                }
                None => Ok(false),
            }
        },
        async {
            client
                .suggestions(Some(&request.profile))
                .await
                .map_err(read_failed)
        },
    )
    .await;
    if matches!(&response.result, Some(Ok(_))) {
        response.endpoint = Some(located);
    }
    response
}

#[cfg(not(test))]
fn worker() -> Worker<Request, Response> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Worker::spawn(
        "aoe-suggestion-settings",
        move |request: Request| match &runtime {
            Ok(runtime) => runtime.block_on(execute(&request)),
            Err(error) => {
                tracing::warn!(target: "tui.settings", %error, "could not start suggestion settings");
                Response::failed(
                    &request,
                    "Could not start suggestion settings. Reopen Settings.".into(),
                )
            }
        },
    )
}

/// Unit tests never reach a Daemon.
#[cfg(test)]
fn worker() -> Worker<Request, Response> {
    Worker::spawn("aoe-suggestion-settings", |request: Request| {
        Response::failed(&request, "No Daemon in unit tests".into())
    })
}

pub(super) struct SuggestionsSettings {
    profile: String,
    worker: Worker<Request, Response>,
    busy: bool,
    reload: bool,
    last_completed: Instant,
    writing: bool,
    queued: Option<Request>,
    mutated: bool,
    data: Option<Snapshot>,
    endpoint: Option<DaemonEndpoint>,
    error: Option<String>,
    notice: Option<String>,
    success: Option<(String, Instant)>,
    /// Why the last change was not sent.
    refusal: Option<String>,
    /// A saved or unconfirmed write has not been read back yet.
    stale: bool,
    selected: Item,
    kind: Option<String>,
    /// First displayed content line, including wrapped kind rows.
    scroll: usize,
    /// Where the last frame drew each item, kinds before their row.
    hits: Vec<(Rect, Item, Click)>,
    /// Set by the dismissed row and taken by the same event.
    dismissed: bool,
}

impl SuggestionsSettings {
    pub(super) fn new(profile: &str) -> Self {
        let mut pane = Self {
            profile: profile.into(),
            worker: worker(),
            busy: false,
            reload: true,
            last_completed: Instant::now(),
            writing: false,
            queued: None,
            mutated: false,
            data: None,
            endpoint: None,
            error: None,
            notice: None,
            success: None,
            refusal: None,
            stale: false,
            selected: Item::Homepage,
            kind: None,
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
            self.endpoint = None;
            self.error = None;
            self.notice = None;
            self.success = None;
            self.queued = None;
            self.refusal = None;
            self.stale = false;
            self.selected = Item::Homepage;
            self.kind = None;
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
                changed = true;
                let saved = response.outcome == WriteOutcome::Saved;
                self.mutated |= saved;
                if response.profile == self.profile {
                    self.stale |= response.outcome != WriteOutcome::NotSaved;
                    if self.writing {
                        self.refusal = None;
                        if saved {
                            self.success = response
                                .notice
                                .map(|text| (text, Instant::now() + super::SUCCESS_MESSAGE_TTL));
                        } else {
                            self.notice = response.notice;
                        }
                    }
                    match response.result {
                        Some(Ok(snapshot)) => {
                            self.data = Some(snapshot);
                            self.endpoint = response.endpoint;
                            if self.stale {
                                self.stale = false;
                                self.refusal = None;
                            }
                            self.error = None;
                            if !self.items().contains(&self.selected) {
                                self.selected = Item::Homepage;
                            }
                            self.normalize_kind();
                        }
                        Some(Err(error)) => self.error = Some(error),
                        None => {}
                    }
                }
                self.last_completed = Instant::now();
                self.busy = false;
                self.writing = false;
            }
            Err(TryRecvError::Disconnected) if self.busy => {
                let stopped = "Suggestion settings stopped. Reopen Settings.";
                if self.writing {
                    self.stale = true;
                    self.notice = Some(UNCONFIRMED_CHANGE.into());
                    self.worker = worker();
                } else if self.queued.take().is_some() {
                    self.notice = Some(stopped.into());
                } else {
                    self.error = Some(stopped.into());
                }
                self.refusal = None;
                self.last_completed = Instant::now();
                self.busy = false;
                self.writing = false;
                changed = true;
            }
            _ => {}
        }
        if !self.busy {
            if let Some(request) = self.queued.take() {
                // A read may replace the Daemon that owned the selected values.
                if request.daemon.as_deref() == self.daemon() {
                    self.send(request);
                } else {
                    self.notice = Some("The Daemon changed. Nothing was saved. Try again.".into());
                }
                changed = true;
            } else if self.reload || self.last_completed.elapsed() >= RELOAD_EVERY {
                self.reload = false;
                self.send(self.request(None));
                changed = true;
            }
        }
        if self
            .success
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.success = None;
            changed = true;
        }
        changed
    }

    pub(super) fn take_mutated(&mut self) -> bool {
        std::mem::take(&mut self.mutated)
    }

    pub(super) fn take_success(&mut self) -> Option<(String, Instant)> {
        self.success.take()
    }

    /// A change remains pending until its outcome has been handled by the pane.
    pub(super) fn write_pending(&self) -> bool {
        self.writing || self.queued.is_some()
    }

    fn daemon(&self) -> Option<&str> {
        self.data.as_ref().and_then(|data| data.daemon.as_deref())
    }

    fn request(&self, change: Option<Change>) -> Request {
        Request {
            profile: self.profile.clone(),
            daemon: self.daemon().map(str::to_owned),
            change,
        }
    }

    fn send(&mut self, request: Request) {
        self.busy = true;
        self.writing = request.change.is_some();
        self.worker.request(request);
    }

    /// Keep pending writes and failures reachable if the last provider disappears.
    pub(super) fn available(&self) -> bool {
        if self.write_pending() || self.notice.is_some() || self.stale {
            return true;
        }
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
                // Its own line, so a click on the fix text misses the switch.
                let gap = match (&p.error, &p.fix) {
                    (Some(_), Some(_)) => "\n    ",
                    _ => "  ",
                };
                let status = match (&p.error, p.updated_at) {
                    (Some(error), _) => match &p.fix {
                        Some(fix) => format!(
                            "Enter: {} · {}",
                            plain_line(&fix.label),
                            plain_line(error)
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
                    "{}. {}  {}{gap}{status}{usage}",
                    i + 1,
                    plain_line(&p.name),
                    on(p.enabled)
                )
            }),
            Item::Kinds(_) => String::new(),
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

    fn normalize_kind(&mut self) {
        let source = match &self.selected {
            Item::Kinds(id) => self.provider(id).and_then(|(_, provider)| {
                provider
                    .sources
                    .iter()
                    .find(|source| Some(source.criterion.as_str()) == self.kind.as_deref())
                    .or_else(|| provider.sources.first())
                    .map(|source| source.criterion.as_str())
            }),
            _ => None,
        };
        if source != self.kind.as_deref() {
            self.kind = source.map(str::to_owned);
        }
    }

    fn select(&mut self, item: Item) {
        if self.selected != item {
            self.selected = item;
            self.kind = None;
            self.normalize_kind();
        }
    }

    fn move_kind(&mut self, back: bool) {
        let Item::Kinds(id) = &self.selected else {
            return;
        };
        self.kind = self.provider(id).and_then(|(_, provider)| {
            let at = provider
                .sources
                .iter()
                .position(|source| Some(source.criterion.as_str()) == self.kind.as_deref())
                .unwrap_or(0);
            let next = if back {
                at.saturating_sub(1)
            } else {
                (at + 1).min(provider.sources.len().saturating_sub(1))
            };
            provider
                .sources
                .get(next)
                .map(|source| source.criterion.clone())
        });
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
        if self.write_pending() {
            self.refusal =
                Some("A request is still running. Wait for it to finish, then try again.".into());
            return;
        }
        if self.stale {
            self.refusal =
                Some("These values are out of date. Press r to reload, then try again.".into());
            return;
        }
        self.notice = None;
        self.success = None;
        self.refusal = None;
        self.error = None;
        if let Change::Prefs(body) | Change::Source(body) = &mut change {
            body["expected_profile"] = self.profile.clone().into();
        }
        let request = self.request(Some(change));
        if self.busy {
            self.queued = Some(request);
        } else {
            self.send(request);
        }
    }

    fn reorder(&mut self, up: bool) {
        let (Some(data), Item::Provider(id)) = (&self.data, &self.selected) else {
            return;
        };
        let Some(at) = data.providers.iter().position(|p| p.id == *id) else {
            return;
        };
        let beside = if up { at.checked_sub(1) } else { Some(at + 1) };
        if let Some(neighbor) = beside.and_then(|at| data.providers.get(at)) {
            let body = json!({
                "provider_move": { "id": id, "neighbor": neighbor.id, "after": !up }
            });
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
                let Some(source) = self.provider(id).and_then(|(_, p)| {
                    p.sources
                        .iter()
                        .find(|source| Some(source.criterion.as_str()) == self.kind.as_deref())
                }) else {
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
                Item::Kinds(_) => self.move_kind(true),
                Item::Refresh => self.step_interval(true),
                _ => return false,
            },
            KeyCode::Right | KeyCode::Char('l') => match &self.selected {
                Item::Kinds(_) => self.move_kind(false),
                Item::Refresh => self.step_interval(false),
                _ => {}
            },
            KeyCode::Enter => self.activate(false),
            KeyCode::Char(' ') => self.activate(true),
            KeyCode::Char('r') => {
                self.notice = None;
                self.success = None;
                self.refusal = None;
                self.error = None;
                self.reload();
            }
            _ => return false,
        }
        true
    }

    pub(super) fn handle_click(&mut self, col: u16, row: u16) -> bool {
        let at = Position::new(col, row);
        let Some((_, item, click)) = self.hits.iter().find(|h| h.0.contains(at)).cloned() else {
            return false;
        };
        self.select(item);
        match click {
            Click::Select => {}
            Click::Activate => self.activate(true),
            Click::Kind(kind) => {
                self.kind = Some(kind);
                self.activate(true);
            }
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

    pub(super) fn dismissed_origin(&self) -> Option<SettingsSuggestionOrigin> {
        let data = self.data.as_ref()?;
        let endpoint = self.endpoint.as_ref()?;
        (!self.stale
            && self.error.is_none()
            && data.profile.as_deref() == Some(self.profile.as_str()))
        .then(|| SettingsSuggestionOrigin::new(endpoint.clone(), self.profile.clone()))
    }

    /// Each row as `(key, title, description)`, for the Settings search to score.
    pub(super) fn search_rows(&self) -> impl Iterator<Item = (String, String, String)> + '_ {
        self.items().into_iter().flat_map(|item| {
            let kinds = match &item {
                Item::Kinds(id) => self.provider(id).map(|(_, provider)| provider),
                _ => None,
            };
            let row = item.key().map(|key| {
                let label = self.label(&item);
                let (title, detail) = label.split_once('\n').unwrap_or((&label, ""));
                (key, title.into(), detail.trim().into())
            });
            row.into_iter()
                .chain(kinds.into_iter().flat_map(|provider| {
                    provider.sources.iter().map(move |source| {
                        (
                            kind_key(&provider.id, &source.criterion),
                            format!(
                                "{} shows {}",
                                plain_line(&provider.name),
                                plain_line(&source.label)
                            ),
                            String::new(),
                        )
                    })
                }))
        })
    }

    pub(super) fn jump(&mut self, key: &str) {
        for item in self.items() {
            if let Item::Kinds(id) = &item {
                let kind = self.provider(id).and_then(|(_, provider)| {
                    provider
                        .sources
                        .iter()
                        .find(|source| kind_key(id, &source.criterion) == key)
                        .map(|source| source.criterion.clone())
                });
                if let Some(kind) = kind {
                    self.select(item);
                    self.kind = Some(kind);
                    return;
                }
            } else if item.key().as_deref() == Some(key) {
                self.select(item);
                return;
            }
        }
    }

    pub(super) fn hint(&self) -> &'static str {
        if self.queued.is_some() {
            return "Change queued · wait to save · ↑/↓ move";
        }
        if self.writing {
            return "Saving… wait before changing another setting · ↑/↓ move";
        }
        if self.stale || self.data.is_none() {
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

    /// Kind checkboxes, wrapped whole, as `(column, line, criterion, text)`.
    fn kinds(&self, id: &str, width: u16, focused: bool) -> Vec<(u16, u16, &str, String)> {
        let Some((_, provider)) = self.provider(id) else {
            return Vec::new();
        };
        let selected = focused && matches!(&self.selected, Item::Kinds(s) if s == id);
        let indent = KIND_INDENT.min(width.saturating_sub(1));
        let (mut x, mut y) = (indent, 0);
        provider
            .sources
            .iter()
            .map(|source| {
                let text = format!(
                    "{}[{}] {}",
                    if selected && Some(source.criterion.as_str()) == self.kind.as_deref() {
                        "›"
                    } else {
                        " "
                    },
                    if source.enabled { "x" } else { " " },
                    plain_line(&source.label)
                );
                let cells = (rendered_width(&text) as u16).min(width.saturating_sub(indent));
                if x > indent && x.saturating_add(cells) > width {
                    (x, y) = (indent, y + 1);
                }
                let at = (x, y, source.criterion.as_str(), text);
                x = x.saturating_add(cells).saturating_add(1);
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

        let success = self.success.as_ref().map(|(text, _)| text.as_str());
        let pending = self.write_pending().then(|| self.hint());
        let fallback = if self.data.is_none() {
            "Loading suggestion settings…"
        } else {
            "Changes save at once, for this Profile."
        };
        let messages = [
            (success, theme.running),
            (self.notice.as_deref(), theme.error),
            (self.error.as_deref(), theme.error),
            (self.refusal.as_deref(), theme.error),
            (pending, theme.dimmed),
        ];
        let fallback = messages
            .iter()
            .all(|(text, _)| text.is_none())
            .then_some(fallback);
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
        let mut top = inner.y;
        for (text, color) in messages.into_iter().chain([(fallback, theme.dimmed)]) {
            let Some(text) = text else { continue };
            let rows = height(text).min(inner.bottom().saturating_sub(top));
            if rows == 0 {
                break;
            }
            draw(
                frame,
                text,
                Style::default().fg(color),
                Rect::new(inner.x, top, inner.width, rows),
            );
            top += rows;
        }
        let top = top.saturating_add(1).min(inner.bottom());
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
        let viewport = usize::from(inner.bottom() - top);
        if viewport == 0 || inner.width == 0 {
            return;
        }
        let selected = items.iter().position(|i| *i == self.selected).unwrap_or(0);
        let start = rows
            .iter()
            .take(selected)
            .map(|&rows| usize::from(rows))
            .sum::<usize>()
            + usize::from(Some(selected) == first_provider);
        let (target, selected_height) = match &self.selected {
            Item::Kinds(id) => {
                let line = self
                    .kinds(id, inner.width, focused)
                    .into_iter()
                    .find(|kind| Some(kind.2) == self.kind.as_deref())
                    .map_or(0, |kind| usize::from(kind.1));
                (start + line, 1)
            }
            _ => {
                let body = rows.get(selected).copied().unwrap_or(1)
                    - u16::from(Some(selected) == first_provider);
                (start, usize::from(body).min(viewport))
            }
        };
        self.scroll = self.scroll.min(target);
        if target + selected_height > self.scroll + viewport {
            self.scroll = target + selected_height - viewport;
        }

        let mut offset = 0;
        let mut hits = std::mem::take(&mut self.hits);
        for (n, item) in items.into_iter().enumerate() {
            let heading = usize::from(Some(n) == first_provider);
            if heading != 0 && (self.scroll..self.scroll + viewport).contains(&offset) {
                draw(
                    frame,
                    "Providers",
                    dimmed,
                    Rect::new(inner.x, top + (offset - self.scroll) as u16, inner.width, 1),
                );
            }
            let body_start = offset + heading;
            offset += usize::from(rows[n]);
            let visible_start = body_start.max(self.scroll);
            let visible_end = offset.min(self.scroll + viewport);
            if visible_start >= visible_end {
                continue;
            }
            let clipped = (visible_start - body_start) as u16;
            let shown = (visible_end - visible_start) as u16;
            let y = top + (visible_start - self.scroll) as u16;
            let area = Rect::new(inner.x, y, inner.width, shown);
            let current = focused && item == self.selected;
            // Rows that flip on a click; the rest of the item only selects.
            let switch = if let Item::Kinds(id) = &item {
                if clipped == 0 {
                    draw(frame, "    Show:", dimmed, Rect { height: 1, ..area });
                }
                for (x, line, criterion, text) in self.kinds(id, inner.width, focused) {
                    if line < clipped || line >= clipped + shown {
                        continue;
                    }
                    let cells = (rendered_width(&text) as u16).min(inner.width.saturating_sub(x));
                    let chip = Rect::new(inner.x + x, y + line - clipped, cells, 1);
                    let style = if current && Some(criterion) == self.kind.as_deref() {
                        Style::default().fg(theme.text).bg(theme.selection)
                    } else {
                        Style::default().fg(theme.text)
                    };
                    frame.render_widget(Paragraph::new(text).style(style), chip);
                    hits.push((chip, item.clone(), Click::Kind(criterion.to_owned())));
                }
                0
            } else {
                let errored = matches!(&item, Item::Provider(id)
                    if self.provider(id).is_some_and(|(_, p)| p.error.is_some()));
                let mut style = Style::default().fg(if errored { theme.error } else { theme.text });
                if current {
                    style = style.bg(theme.selection);
                }
                let marker = if current { "› " } else { "  " };
                let label = format!("{marker}{}", self.label(&item));
                let switch = match &item {
                    Item::Refresh => 0,
                    Item::Provider(_) => height(label.lines().next().unwrap_or_default())
                        .saturating_sub(clipped)
                        .min(shown),
                    _ => shown,
                };
                frame.render_widget(
                    Paragraph::new(label)
                        .wrap(Wrap { trim: false })
                        .scroll((clipped, 0))
                        .style(style),
                    area,
                );
                switch
            };
            if switch > 0 {
                let rows = Rect {
                    height: switch,
                    ..area
                };
                hits.push((rows, item.clone(), Click::Activate));
            }
            if switch < shown {
                let rows = Rect::new(area.x, y + switch, area.width, shown - switch);
                hits.push((rows, item, Click::Select));
            }
        }
        self.hits = hits;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::time::{Duration, Instant};

    type Sent = Receiver<(Option<String>, Option<Change>)>;

    #[derive(serde::Deserialize)]
    struct SettingsRead {
        expected_profile: String,
    }

    fn authenticated_settings_routes(
        writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> axum::Router {
        use axum::{
            extract::{Query, State},
            http::StatusCode,
            routing::{get, patch},
            Json,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        axum::Router::new()
            .route("/api/suggestions", get(|State(writes): State<Arc<AtomicUsize>>, Query(read): Query<SettingsRead>| async move {
                if read.expected_profile != "work" {
                    return Err(StatusCode::CONFLICT);
                }
                Ok(Json(json!({"profile": "work", "providers": [], "items": [],
                    "prefs": {"homepage": writes.load(Ordering::SeqCst) == 0}})))
            }))
            .route("/api/suggestions/prefs", patch(|State(writes): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                if body != json!({"expected_profile": "work", "homepage": false}) {
                    return StatusCode::BAD_REQUEST;
                }
                writes.fetch_add(1, Ordering::SeqCst);
                StatusCode::SERVICE_UNAVAILABLE
            }))
            .with_state(writes)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn passphrase_settings_reads_and_submits_an_uncertain_write_once() {
        use crate::acp::client::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};
        use crate::session::test_support::EnvGuard;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let writes = Arc::new(AtomicUsize::new(0));
        let fixture = TestDaemon::start_with_authenticated_routes(
            PASSPHRASE,
            authenticated_settings_routes(writes.clone()),
        )
        .await;
        let selected = fixture.endpoint.base_url.as_str();
        let _env = EnvGuard::set(&[("AOE_DAEMON_URL", selected), ("AOE_DAEMON_TOKEN", "")]);
        let mut request = Request {
            profile: "work".into(),
            daemon: None,
            change: None,
        };
        let initial = execute(&request).await.result.unwrap().unwrap();
        assert_eq!(initial.daemon.as_deref(), Some(selected));
        assert!(initial.prefs.homepage);

        request.daemon = initial.daemon;
        request.change = Some(Change::Prefs(
            json!({"expected_profile": "work", "homepage": false}),
        ));
        let response = execute(&request).await;
        assert_eq!(response.outcome, WriteOutcome::Uncertain);
        assert!(!response.result.unwrap().unwrap().prefs.homepage);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.logins(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dismissed_read_uses_the_settings_session_and_rejects_another_profile() {
        use crate::acp::client::passphrase_session::test_daemon::{TestDaemon, PASSPHRASE};
        use crate::session::test_support::EnvGuard;
        use axum::{extract::Query, http::StatusCode, routing::get, Json};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let other = TestDaemon::start(PASSPHRASE).await;
        let reads = Arc::new(AtomicUsize::new(0));
        let routes = axum::Router::new().route("/api/suggestions", get({
            let reads = reads.clone();
            move |Query(query): Query<SettingsRead>| async move {
                if query.expected_profile != "work" {
                    return Err(StatusCode::CONFLICT);
                }
                let profile = match reads.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => json!("work"),
                    2 => json!("other"),
                    _ => Value::Null,
                };
                Ok(Json(json!({"profile": profile, "providers": [], "items": [{
                    "provider_id": "fixture", "id": "work-only", "title": "Work only",
                    "reason": "Fixture item", "source_url": "", "source_ref": "", "preview": "",
                    "draft": {"prompt": "Fixture"}, "dismissed": true
                }]})))
            }
        }));
        let selected = TestDaemon::start_with_authenticated_routes(PASSPHRASE, routes).await;
        let request = Request {
            profile: "work".into(),
            daemon: None,
            change: None,
        };
        let response = {
            let _env = EnvGuard::set(&[
                ("AOE_DAEMON_URL", selected.endpoint.base_url.as_str()),
                ("AOE_DAEMON_TOKEN", ""),
            ]);
            execute(&request).await
        };
        let mut pane = SuggestionsSettings::new("work");
        pane.worker = Worker::seeded_for_test("settings-origin", response);
        assert!(pane.tick());
        let origin = pane.dismissed_origin().unwrap();

        let _env = EnvGuard::set(&[
            ("AOE_DAEMON_URL", other.endpoint.base_url.as_str()),
            ("AOE_DAEMON_TOKEN", ""),
        ]);
        let snapshot = origin.load().await.unwrap();
        assert_eq!(snapshot.profile.as_deref(), Some("work"));
        assert_eq!(snapshot.items[0].id, "work-only");
        assert!(snapshot.items[0].dismissed);
        assert!(
            origin.load().await.is_err(),
            "another Profile must not render"
        );
        assert!(
            origin.load().await.is_err(),
            "a missing Profile must not render"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        assert_eq!((selected.logins(), other.logins()), (1, 0));
    }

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
            let response = Response::failed(&request, "Refused".into());
            tx.send((request.daemon, request.change)).unwrap();
            response
        });
        (pane.busy, pane.writing, pane.data) = (false, false, Some(snapshot));
        (pane, rx)
    }

    fn sent(rx: &Sent) -> Change {
        let (daemon, change) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(daemon.as_deref(), Some("http://first"));
        change.unwrap()
    }

    /// Hold a real worker between request receipt and response publication.
    fn gate(pane: &mut SuggestionsSettings) -> (Sent, Sender<Response>) {
        let (sent_tx, sent_rx) = channel();
        let (release_tx, release_rx) = channel();
        pane.worker = Worker::spawn("gated-suggestion-settings", move |request: Request| {
            let failed = Response::failed(&request, "Test worker closed".into());
            _ = sent_tx.send((request.daemon, request.change));
            release_rx.recv().unwrap_or(failed)
        });
        (sent_rx, release_tx)
    }

    fn complete(pane: &mut SuggestionsSettings) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pane.tick() {
            assert!(Instant::now() < deadline, "worker did not return");
            std::thread::yield_now();
        }
    }

    fn read_response(pane: &SuggestionsSettings, result: Result<Snapshot, String>) -> Response {
        Response {
            profile: pane.profile.clone(),
            outcome: WriteOutcome::NotSaved,
            result: Some(result),
            endpoint: None,
            notice: None,
        }
    }

    fn ready_snapshot(pane: &mut SuggestionsSettings, snapshot: Snapshot) {
        pane.worker = Worker::seeded_for_test(
            "updated-suggestion-settings",
            read_response(pane, Ok(snapshot)),
        );
        pane.busy = true;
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
                Change::Prefs(json!({"provider_move":
                    {"id": "github", "neighbor": "linear", "after": true},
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
        assert!(pane.refusal.as_deref().unwrap().contains("still running"));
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
        let chip = |kind: &str| {
            pane.hits
                .iter()
                .find(|h| h.2 == Click::Kind(kind.into()))
                .unwrap()
                .0
        };
        let (first, second) = (chip("review"), chip("ci"));
        assert!(second.y > first.y, "the second kind wraps");

        assert!(pane.handle_click(second.x + 2, second.y));
        assert!(matches!(sent(&rx), Change::Source(body) if body["criterion"] == "ci"));

        complete(&mut pane);
        assert_eq!(pane.notice.as_deref(), Some("Refused"));
        assert!(!pane.write_pending());
        assert!(!pane.data.unwrap().providers[0].sources[1].enabled);
    }

    #[test]
    fn a_slow_read_leaves_an_edit_window_unless_reload_was_explicitly_requested() {
        for explicit_reload in [false, true] {
            let (mut pane, _) = pane();
            let (requests, release) = gate(&mut pane);
            pane.last_completed = Instant::now() - RELOAD_EVERY;
            assert!(pane.tick());
            assert!(requests
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .1
                .is_none());
            assert!(
                !pane.write_pending(),
                "reads do not lock Settings navigation"
            );
            // The deadline is already expired while the worker is held at its gate.
            assert!(!pane.tick());
            if explicit_reload {
                pane.reload();
            }
            let snapshot = pane.data.take().unwrap();
            release.send(read_response(&pane, Ok(snapshot))).unwrap();
            complete(&mut pane);
            assert_eq!(pane.busy, explicit_reload);
            if explicit_reload {
                assert!(requests
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .1
                    .is_none());
                release
                    .send(read_response(&pane, Err("Refused".into())))
                    .unwrap();
                complete(&mut pane);
            }
            assert!(!pane.tick());
            assert!(
                requests.try_recv().is_err(),
                "no immediate periodic read after completion"
            );
            pane.activate(true);
            assert!(matches!(sent(&requests), Change::Prefs(_)));
            release
                .send(Response {
                    profile: pane.profile.clone(),
                    outcome: WriteOutcome::NotSaved,
                    result: None,
                    endpoint: None,
                    notice: Some("Refused".into()),
                })
                .unwrap();
            complete(&mut pane);
            pane.last_completed = Instant::now() - RELOAD_EVERY;
            assert!(pane.tick());
            assert!(requests
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .1
                .is_none());
        }
    }

    #[test]
    fn a_change_during_a_read_keeps_its_target_and_daemon() {
        for daemon in ["http://first", "http://changed"] {
            let (mut pane, _) = pane();
            let (requests, release) = gate(&mut pane);
            pane.reload();
            pane.tick();
            assert!(requests
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .1
                .is_none());
            pane.activate(true);
            assert!(pane.write_pending());
            assert!(pane.hint().contains("queued"));
            pane.move_row(false);
            let mut snapshot = pane.data.clone().unwrap();
            snapshot.daemon = Some(daemon.into());
            release.send(read_response(&pane, Ok(snapshot))).unwrap();
            complete(&mut pane);
            assert_eq!(pane.selected, Item::Sidebar);
            if daemon == "http://first" {
                assert_eq!(
                    sent(&requests),
                    Change::Prefs(json!({
                        "homepage": false, "expected_profile": "work"
                    }))
                );
            } else {
                assert!(!pane.write_pending());
                assert!(requests.try_recv().is_err());
                assert!(rendered(&mut pane, 80, 14).contains("The Daemon changed"));
            }
        }
    }

    #[test]
    fn completed_writes_replace_busy_refusals_with_their_own_notice_or_clear_it() {
        for notice in [
            None,
            Some("The fix did not start because the plugin was not running."),
        ] {
            let (mut pane, _) = pane();
            let (requests, release) = gate(&mut pane);
            pane.change(Change::Fix("github".into()));
            assert!(matches!(sent(&requests), Change::Fix(_)));
            assert!(pane.write_pending());
            pane.activate(true);
            assert!(pane.refusal.as_deref().unwrap().contains("still running"));
            let snapshot = pane.data.take().unwrap();
            release
                .send(Response {
                    profile: pane.profile.clone(),
                    outcome: if notice.is_none() {
                        WriteOutcome::Saved
                    } else {
                        WriteOutcome::NotSaved
                    },
                    result: Some(Ok(snapshot)),
                    endpoint: None,
                    notice: notice.map(str::to_owned),
                })
                .unwrap();
            assert!(
                pane.write_pending(),
                "publication alone must not release the owner"
            );
            complete(&mut pane);
            assert_eq!(pane.notice.as_deref(), notice);
            assert!(pane.error.is_none());
            assert!(pane.refusal.is_none());
            assert!(!pane.write_pending());
            assert_eq!(pane.take_mutated(), notice.is_none());
            assert!(!pane.hint().contains("wait"));
        }
    }

    #[test]
    fn kind_identity_survives_reload_reordering_and_has_a_valid_removal_fallback() {
        let (mut pane, _) = pane();
        pane.select(Item::Kinds("github".into()));
        pane.move_kind(false);
        assert_eq!(pane.kind.as_deref(), Some("ci"));
        let mut snapshot = pane.data.take().unwrap();
        snapshot.providers[0].sources.swap(0, 1);
        ready_snapshot(&mut pane, snapshot);
        pane.tick();
        assert_eq!(pane.kind.as_deref(), Some("ci"));
        let (requests, release) = gate(&mut pane);
        pane.activate(true);
        assert!(matches!(sent(&requests), Change::Source(body) if body["criterion"] == "ci"));
        let mut snapshot = pane.data.take().unwrap();
        snapshot.providers[0]
            .sources
            .retain(|source| source.criterion != "ci");
        release
            .send(Response {
                profile: pane.profile.clone(),
                outcome: WriteOutcome::Saved,
                result: Some(Ok(snapshot)),
                endpoint: None,
                notice: None,
            })
            .unwrap();
        complete(&mut pane);
        assert_eq!(pane.kind.as_deref(), Some("review"));
        pane.activate(true);
        assert!(matches!(sent(&requests), Change::Source(body) if body["criterion"] == "review"));
        let mut snapshot = pane.data.take().unwrap();
        snapshot.providers[0].sources.clear();
        release
            .send(Response {
                profile: pane.profile.clone(),
                outcome: WriteOutcome::Saved,
                result: Some(Ok(snapshot)),
                endpoint: None,
                notice: None,
            })
            .unwrap();
        complete(&mut pane);
        assert_eq!(pane.selected, Item::Homepage);
        assert!(pane.kind.is_none());
    }

    #[test]
    fn a_tall_kind_group_scrolls_to_the_selected_chip_and_clips_mouse_targets() {
        let (mut pane, rx) = pane();
        pane.data.as_mut().unwrap().providers[0].sources = serde_json::from_value(json!((0..20)
            .map(|i| json!({"criterion": format!("kind-{i}"), "label": format!("Kind number {i}")}))
            .collect::<Vec<_>>()))
        .unwrap();
        pane.select(Item::Kinds("github".into()));
        for _ in 1..20 {
            pane.move_kind(false);
        }
        let mut terminal = Terminal::new(TestBackend::new(32, 10)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &Theme::default(), true))
            .unwrap();
        let chip = pane
            .hits
            .iter()
            .find(|hit| hit.2 == Click::Kind("kind-19".into()))
            .unwrap()
            .0;
        assert_eq!(terminal.backend().buffer()[(chip.x, chip.y)].symbol(), "›");
        assert!(pane.scroll > 0);
        assert!(pane
            .hits
            .iter()
            .all(|hit| hit.0.y >= 1 && hit.0.bottom() <= 9));
        assert!(!pane
            .hits
            .iter()
            .any(|hit| hit.2 == Click::Kind("kind-0".into())));
        assert!(pane.handle_click(chip.x, chip.y));
        assert!(matches!(sent(&rx), Change::Source(body) if body["criterion"] == "kind-19"));
        for _ in 1..20 {
            pane.move_kind(true);
        }
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &Theme::default(), true))
            .unwrap();
        let chip = pane
            .hits
            .iter()
            .find(|hit| hit.2 == Click::Kind("kind-0".into()))
            .unwrap()
            .0;
        assert_eq!(terminal.backend().buffer()[(chip.x, chip.y)].symbol(), "›");
        assert!(!pane
            .hits
            .iter()
            .any(|hit| hit.2 == Click::Kind("kind-19".into())));
    }

    #[test]
    #[serial_test::serial]
    fn settings_keeps_a_pending_write_owner_and_consumes_its_refusal_before_closing() {
        use crate::tui::settings::{
            test_util, SettingsAction, SettingsCategory, SettingsFocus, SettingsScope,
        };
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        let (requests, release) = gate(&mut pane);
        pane.activate(true);
        sent(&requests);
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        view.select_category(SettingsCategory::SUGGESTIONS);
        view.focus = SettingsFocus::Fields;
        let profile = view.profile.clone();
        view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(view.suggestions.selected, Item::Sidebar);
        for code in [KeyCode::Char('q'), KeyCode::Char('}'), KeyCode::Char(']')] {
            assert!(matches!(
                view.handle_key(KeyEvent::new(code, KeyModifiers::NONE)),
                SettingsAction::Continue
            ));
            assert_eq!(view.profile, profile);
            assert_eq!(view.scope, SettingsScope::Profile);
            assert_eq!(view.current_category(), SettingsCategory::SUGGESTIONS);
            assert!(view.suggestions.write_pending());
        }
        view.scope_tab_rects = vec![(SettingsScope::Global, Rect::new(0, 0, 1, 1))];
        view.handle_click(0, 0);
        assert_eq!(view.scope, SettingsScope::Profile);
        assert!(view.suggestions.write_pending());
        release
            .send(Response {
                profile,
                outcome: WriteOutcome::NotSaved,
                result: None,
                endpoint: None,
                notice: Some("Refused".into()),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.write_pending() {
            assert!(Instant::now() < deadline, "write did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        assert_eq!(view.suggestions.notice.as_deref(), Some("Refused"));
        assert!(
            view.error_message.is_none(),
            "the transient outer wait is cleared"
        );
        view.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(
            sent(&requests),
            Change::Prefs(json!({
                "sidebar": true, "expected_profile": view.profile,
            }))
        );
        release
            .send(Response {
                profile: view.profile.clone(),
                outcome: WriteOutcome::NotSaved,
                result: None,
                endpoint: None,
                notice: Some("Refused".into()),
            })
            .unwrap();
        complete(&mut view.suggestions);
        assert!(matches!(
            view.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            SettingsAction::Close
        ));
    }

    fn rendered(pane: &mut SuggestionsSettings, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &Theme::default(), true))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn status_error(status: reqwest::StatusCode, code: Option<ApiErrorCode>) -> DaemonClientError {
        DaemonClientError::Status {
            status,
            code,
            body: String::new(),
            truncated: false,
        }
    }

    fn outcome(
        pane: &SuggestionsSettings,
        applied: Result<bool, DaemonClientError>,
        read: Result<Snapshot, String>,
    ) -> Response {
        let request = Request {
            profile: pane.profile.clone(),
            daemon: Some("http://first".into()),
            change: Some(Change::Fix("github".into())),
        };
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(execute_at(
                &request,
                "http://first",
                std::future::ready(applied),
                std::future::ready(read),
            ))
    }

    #[test]
    fn mutation_outcomes_survive_failed_and_successful_automatic_reads() {
        for applied in [
            Ok(false),
            Err(status_error(reqwest::StatusCode::BAD_REQUEST, None)),
        ] {
            let (mut pane, _) = pane();
            let fix_not_started = applied.is_ok();
            let response = outcome(&pane, applied, Err("Could not reload settings.".into()));
            let notice = response.notice.clone().unwrap();
            assert_eq!(response.outcome, WriteOutcome::NotSaved);
            assert_eq!(response.result.is_some(), fix_not_started);
            let (requests, release) = gate(&mut pane);
            pane.change(Change::Fix("github".into()));
            sent(&requests);
            release.send(response).unwrap();
            complete(&mut pane);
            assert!(!pane.take_mutated());
            assert_eq!(pane.notice.as_deref(), Some(notice.as_str()));
            if fix_not_started {
                assert!(notice.contains("fix did not start"));
                assert_eq!(pane.error.as_deref(), Some("Could not reload settings."));
                let frame = rendered(&mut pane, 80, 14);
                assert!(frame.contains("fix did not start"));
                assert!(frame.contains("Could not reload settings."));
                assert!(!frame.contains("accepted"));
            }
            // Plugin lifecycle completions also request reloads; they are not acknowledgements.
            pane.reload();
            pane.tick();
            assert!(requests
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .1
                .is_none());
            release
                .send(read_response(&pane, Err("Automatic read failed.".into())))
                .unwrap();
            complete(&mut pane);
            assert_eq!(pane.notice.as_deref(), Some(notice.as_str()));
            assert_eq!(pane.error.as_deref(), Some("Automatic read failed."));
            for _ in 0..3 {
                let snapshot = pane.data.as_ref().unwrap().clone();
                pane.last_completed = Instant::now() - RELOAD_EVERY;
                pane.tick();
                assert!(requests
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .1
                    .is_none());
                release.send(read_response(&pane, Ok(snapshot))).unwrap();
                complete(&mut pane);
                assert_eq!(pane.notice.as_deref(), Some(notice.as_str()));
                assert!(pane.error.is_none());
                assert!(rendered(&mut pane, 80, 14).contains(if fix_not_started {
                    "fix did not start"
                } else {
                    "The Daemon refused this request."
                }));
            }
            pane.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
            assert!(pane.notice.is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn settings_keeps_the_outcome_accessible_when_the_last_provider_disappears() {
        use crate::tui::settings::{test_util, SettingsCategory, SettingsFocus, SettingsScope};
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        let response = outcome(
            &pane,
            Err(status_error(reqwest::StatusCode::BAD_REQUEST, None)),
            Err("No read after a refused fix".into()),
        );
        let (requests, release) = gate(&mut pane);
        pane.change(Change::Fix("github".into()));
        sent(&requests);
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        view.select_category(SettingsCategory::SUGGESTIONS);
        view.focus = SettingsFocus::Fields;
        release.send(response).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.busy {
            assert!(Instant::now() < deadline, "write did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        let mut snapshot = view.suggestions.data.as_ref().unwrap().clone();
        snapshot.providers.clear();
        view.suggestions.last_completed = Instant::now() - RELOAD_EVERY;
        view.tick_status();
        assert!(requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .1
            .is_none());
        release
            .send(read_response(&view.suggestions, Ok(snapshot)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.busy {
            assert!(Instant::now() < deadline, "read did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        assert!(view
            .categories
            .iter()
            .any(|row| row.as_tab() == Some(SettingsCategory::SUGGESTIONS)));
        assert!(
            rendered(&mut view.suggestions, 80, 14).contains("The Daemon refused this request.")
        );
        view.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(matches!(sent(&requests), Change::Prefs(_)));
        view.tick_status();
        assert!(view.suggestions.write_pending());
        assert_eq!(view.current_category(), SettingsCategory::SUGGESTIONS);
        release
            .send(outcome(
                &view.suggestions,
                Err(status_error(
                    reqwest::StatusCode::FORBIDDEN,
                    Some(ApiErrorCode::ReadOnly),
                )),
                Err("No read after refusal".into()),
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.write_pending() {
            assert!(Instant::now() < deadline, "retry did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        assert!(rendered(&mut view.suggestions, 80, 14).contains("The Daemon is read-only."));
        view.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        view.tick_status();
        assert!(!view
            .categories
            .iter()
            .any(|row| row.as_tab() == Some(SettingsCategory::SUGGESTIONS)));
    }

    #[test]
    fn a_notified_fix_keeps_its_known_outcome_when_reload_fails() {
        let (mut pane, _) = pane();
        let response = outcome(&pane, Ok(true), Err("Could not reload settings.".into()));
        assert_eq!(response.outcome, WriteOutcome::Saved);
        let (requests, release) = gate(&mut pane);
        pane.change(Change::Fix("github".into()));
        sent(&requests);
        release.send(response).unwrap();
        complete(&mut pane);
        assert!(pane.take_mutated());
        let theme = Theme::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &theme, true))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(buffer.content.chunks(80).any(|line| {
            let text: String = line.iter().map(|cell| cell.symbol()).collect();
            text.contains("plugin was notified to run the fix")
                && line.iter().any(|cell| cell.fg == theme.running)
        }));
        assert!(rendered(&mut pane, 80, 14).contains("Could not reload settings."));
        pane.success.as_mut().unwrap().1 = Instant::now();
        assert!(pane.tick());
        assert!(!rendered(&mut pane, 80, 14).contains("plugin was notified"));
    }

    #[test]
    fn a_click_on_the_fix_text_selects_the_provider_without_switching_it() {
        let (mut pane, requests) = pane();
        let provider = &mut pane.data.as_mut().unwrap().providers[0];
        provider.error = Some("Sign in again.".into());
        provider.fix = Some(serde_json::from_value(json!({"label": "Connect GitHub"})).unwrap());
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &Theme::default(), true))
            .unwrap();
        let cells = terminal.backend().buffer().content.clone();
        let rows: Vec<String> = cells
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let row_of = |text: &str| rows.iter().position(|row| row.contains(text)).unwrap() as u16;
        assert!(pane.handle_click(10, row_of("Enter: Connect GitHub")));
        assert_eq!(pane.selected, Item::Provider("github".into()));
        assert!(!pane.write_pending());
        assert!(requests.try_recv().is_err());
        assert!(pane.handle_click(10, row_of("1. GitHub")));
        assert!(matches!(sent(&requests), Change::Prefs(body)
            if body["provider_enabled"]["github"] == false));
    }

    #[test]
    fn a_saved_switch_that_was_not_read_back_is_not_flipped_again() {
        let (mut pane, _) = pane();
        let response = outcome(&pane, Ok(true), Err("Could not reload settings.".into()));
        let (requests, release) = gate(&mut pane);
        pane.activate(true);
        sent(&requests);
        release.send(response).unwrap();
        complete(&mut pane);
        pane.activate(true);
        assert!(!pane.write_pending());
        assert!(rendered(&mut pane, 80, 14).contains("out of date"));
        pane.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        pane.tick();
        let (_, change) = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(change.is_none());
        release
            .send(read_response(&pane, Ok(pane.data.clone().unwrap())))
            .unwrap();
        complete(&mut pane);
        pane.activate(true);
        assert!(matches!(sent(&requests), Change::Prefs(_)));
    }

    #[test]
    fn an_unconfirmed_write_blocks_changes_until_a_readback_succeeds() {
        for failure in [
            DaemonClientError::Transport,
            DaemonClientError::Decode(serde_json::from_str::<Value>("").unwrap_err()),
            status_error(reqwest::StatusCode::REQUEST_TIMEOUT, None),
            status_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, None),
        ] {
            let (mut pane, _) = pane();
            let (requests, release) = gate(&mut pane);
            pane.change(Change::Fix("github".into()));
            assert_eq!(sent(&requests), Change::Fix("github".into()));
            release
                .send(outcome(&pane, Err(failure), Err("Readback failed".into())))
                .unwrap();
            complete(&mut pane);
            assert!(!pane.take_mutated());
            assert_eq!(pane.notice.as_deref(), Some(UNCONFIRMED_CHANGE));
            assert_eq!(pane.error.as_deref(), Some("Readback failed"));
            pane.activate(true);
            assert!(!pane.write_pending());

            pane.reload();
            pane.tick();
            assert!(requests
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .1
                .is_none());
            pane.activate(true);
            assert!(!pane.write_pending());
            let mut snapshot = pane.data.clone().unwrap();
            snapshot.prefs.homepage = false;
            release.send(read_response(&pane, Ok(snapshot))).unwrap();
            complete(&mut pane);
            assert!(pane.refusal.is_none());
            pane.activate(true);
            assert!(matches!(sent(&requests), Change::Prefs(body) if body["homepage"] == true));
        }
    }

    #[test]
    fn a_definitive_refusal_allows_another_change_without_readback() {
        let (mut pane, _) = pane();
        let (requests, release) = gate(&mut pane);
        pane.change(Change::Fix("github".into()));
        assert_eq!(sent(&requests), Change::Fix("github".into()));
        release
            .send(outcome(
                &pane,
                Err(status_error(
                    reqwest::StatusCode::FORBIDDEN,
                    Some(ApiErrorCode::ReadOnly),
                )),
                Err("Readback failed".into()),
            ))
            .unwrap();
        complete(&mut pane);
        assert_eq!(
            pane.notice.as_deref(),
            Some("The Daemon is read-only. Nothing was changed.")
        );
        assert!(pane.error.is_none());
        pane.activate(true);
        assert!(matches!(sent(&requests), Change::Prefs(_)));
    }

    #[test]
    fn a_worker_disconnected_during_a_write_does_not_replay_it() {
        let (mut pane, _) = pane();
        let (sent_tx, requests) = channel();
        pane.worker = Worker::spawn(
            "disconnected-suggestion-settings",
            move |request: Request| {
                sent_tx.send((request.daemon, request.change)).unwrap();
                panic!("lost the worker after receiving the write");
            },
        );
        pane.activate(true);
        assert!(matches!(sent(&requests), Change::Prefs(_)));
        complete(&mut pane);
        assert_eq!(pane.notice.as_deref(), Some(UNCONFIRMED_CHANGE));
        assert!(!pane.take_mutated());
        pane.activate(true);
        assert!(!pane.write_pending());
        pane.reload();
        pane.tick();
        complete(&mut pane);
        assert_eq!(pane.error.as_deref(), Some("No Daemon in unit tests"));
        pane.activate(true);
        assert!(!pane.write_pending());
    }

    #[test]
    #[serial_test::serial]
    fn losing_the_last_provider_leaves_the_category_being_edited_alone() {
        use crate::tui::settings::{test_util, SettingsCategory, SettingsScope};
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        let category = view.current_category();
        assert_ne!(category, SettingsCategory::SUGGESTIONS);
        view.fields_scroll_offset = 3;
        let mut snapshot = view.suggestions.data.clone().unwrap();
        snapshot.providers.clear();
        ready_snapshot(&mut view.suggestions, snapshot);
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.busy {
            assert!(Instant::now() < deadline, "read did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        assert!(!view
            .categories
            .iter()
            .any(|row| row.as_tab() == Some(SettingsCategory::SUGGESTIONS)));
        assert_eq!(view.current_category(), category);
        assert_eq!(view.fields_scroll_offset, 3);
    }

    #[test]
    #[serial_test::serial]
    fn save_confirmation_outlives_the_removed_suggestions_page() {
        use crate::tui::settings::{test_util, SettingsCategory, SettingsScope};
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        let (requests, release) = gate(&mut pane);
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        view.select_category(SettingsCategory::SUGGESTIONS);
        view.suggestions.activate(true);
        assert!(matches!(sent(&requests), Change::Prefs(_)));
        let mut snapshot = view.suggestions.data.clone().unwrap();
        snapshot.providers.clear();
        let message = "The change was saved.";
        release
            .send(Response {
                profile: view.profile.clone(),
                outcome: WriteOutcome::Saved,
                result: Some(Ok(snapshot)),
                endpoint: None,
                notice: Some(message.into()),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.suggestions.write_pending() {
            assert!(Instant::now() < deadline, "write did not return");
            view.tick_status();
            std::thread::yield_now();
        }
        assert!(!view
            .categories
            .iter()
            .any(|row| row.as_tab() == Some(SettingsCategory::SUGGESTIONS)));
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| view.render(frame, frame.area(), &Theme::default()))
            .unwrap();
        let footer: String = terminal.backend().buffer().content[37 * 120..]
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            footer.contains(message),
            "save confirmation missing from Settings footer"
        );
        assert!(view.success_message_expires_at.is_some());
        view.success_message_expires_at = Some(Instant::now());
        assert!(view.tick_status());
        assert!(view.success_message.is_none());
    }

    #[test]
    fn a_long_provider_error_keeps_the_actionable_fix_visible_and_enter_runs_it() {
        let (mut pane, requests) = pane();
        let provider = &mut pane.data.as_mut().unwrap().providers[0];
        provider.error = Some("A very long provider error detail. ".repeat(2000));
        provider.fix = Some(serde_json::from_value(json!({"label": "Connect GitHub"})).unwrap());
        pane.select(Item::Provider("github".into()));
        let frame = rendered(&mut pane, 80, 14);
        assert!(frame.contains("Enter: Connect GitHub"));
        assert!(pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert_eq!(sent(&requests), Change::Fix("github".into()));
    }

    #[test]
    #[serial_test::serial]
    fn settings_search_jumps_to_the_matching_kind_before_and_after_reordering() {
        use crate::tui::settings::{test_util, SettingsCategory, SettingsScope};
        for reorder in [false, true] {
            let (_temp, _guard, mut view) = test_util::fresh_view();
            let (mut pane, _) = pane();
            pane.profile = view.profile.clone();
            let profile = pane.profile.clone();
            let (requests, release) = gate(&mut pane);
            view.suggestions = pane;
            view.scope = SettingsScope::Profile;
            view.rebuild_categories_for_scope();
            view.open_search();
            for letter in "CI failures".chars() {
                view.handle_key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::NONE));
            }
            let selected = &view.search_hits[view.search_selected];
            assert_eq!(selected.category, SettingsCategory::SUGGESTIONS);
            assert_eq!(selected.field_ident, kind_key("github", "ci"));
            assert!(!selected.field_label.contains("Review requests"));
            if reorder {
                let mut snapshot = view.suggestions.data.as_ref().unwrap().clone();
                snapshot.providers[0].sources.swap(0, 1);
                snapshot.providers.swap(0, 1);
                view.suggestions.reload();
                view.tick_status();
                assert!(requests
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .1
                    .is_none());
                release
                    .send(read_response(&view.suggestions, Ok(snapshot)))
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while view.suggestions.busy {
                    assert!(Instant::now() < deadline, "read did not return");
                    view.tick_status();
                    std::thread::yield_now();
                }
            }
            view.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(view.search_input.is_none());
            assert_eq!(view.suggestions.selected, Item::Kinds("github".into()));
            assert_eq!(view.suggestions.kind.as_deref(), Some("ci"));
            view.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
            assert_eq!(
                sent(&requests),
                Change::Source(json!({
                    "provider_id": "github", "criterion": "ci", "enabled": true,
                    "expected_profile": profile,
                }))
            );
        }
    }

    #[test]
    fn kind_search_keys_are_unambiguous_with_delimited_ids() {
        let (mut pane, requests) = pane();
        let providers = &mut pane.data.as_mut().unwrap().providers;
        providers[0].id = "source:one".into();
        providers[0].sources.truncate(1);
        providers[0].sources[0].criterion = "two:three".into();
        providers[1].id = "source".into();
        providers[1].sources = serde_json::from_value(json!([
            {"criterion": "one:two:three", "label": "Other kind"}
        ]))
        .unwrap();
        let first = kind_key("source:one", "two:three");
        let second = kind_key("source", "one:two:three");
        assert_ne!(first, second);
        let rows: Vec<_> = pane.search_rows().collect();
        assert!(rows
            .iter()
            .any(|row| row.0 == first && !row.1.contains("Other kind")));
        assert!(rows
            .iter()
            .any(|row| row.0 == second && row.1.contains("Other kind")));
        pane.jump(&first);
        assert_eq!(pane.selected, Item::Kinds("source:one".into()));
        assert_eq!(pane.kind.as_deref(), Some("two:three"));
        pane.jump(&second);
        pane.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(matches!(sent(&requests), Change::Source(body)
            if body["provider_id"] == "source" && body["criterion"] == "one:two:three"));
    }

    #[test]
    #[serial_test::serial]
    fn the_dismissed_row_leaves_settings_only_on_the_event_that_activated_it() {
        use crate::tui::settings::{
            test_util, SettingsAction, SettingsCategory, SettingsFocus, SettingsScope,
        };
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        pane.select(Item::Dismissed);
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        view.select_category(SettingsCategory::SUGGESTIONS);
        view.focus = SettingsFocus::Fields;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            view.handle_key(enter),
            SettingsAction::ShowDismissed
        ));
        view.has_changes = true;
        assert!(matches!(view.handle_key(enter), SettingsAction::Continue));
        assert!(view.error_message.is_some());
        // The refused jump must not fire later, once the edits are saved.
        assert!(!view.suggestions.take_dismissed());
    }

    #[test]
    #[serial_test::serial]
    fn open_search_tracks_provider_reorders_and_refuses_a_removed_provider_jump() {
        use crate::tui::settings::{test_util, SettingsCategory, SettingsScope};
        let (_temp, _guard, mut view) = test_util::fresh_view();
        let (mut pane, _) = pane();
        pane.profile = view.profile.clone();
        view.suggestions = pane;
        view.scope = SettingsScope::Profile;
        view.rebuild_categories_for_scope();
        view.open_search();
        view.search_selected = view
            .search_hits
            .iter()
            .position(|hit| hit.field_ident == "provider:github")
            .unwrap();
        let mut snapshot = view.suggestions.data.as_ref().unwrap().clone();
        snapshot.providers.swap(0, 1);
        ready_snapshot(&mut view.suggestions, snapshot);
        view.tick_status();
        assert_eq!(
            view.search_hits[view.search_selected].field_ident,
            "provider:github"
        );
        let category = view.current_category();
        let mut snapshot = view.suggestions.data.as_ref().unwrap().clone();
        snapshot
            .providers
            .retain(|provider| provider.id != "github");
        ready_snapshot(&mut view.suggestions, snapshot);
        view.suggestions.tick();
        // Enter may race ahead of the next Settings tick; the jump must refresh first.
        view.jump_to_selected_search_hit();
        assert!(view.search_input.is_some());
        assert_eq!(view.current_category(), category);
        assert_eq!(view.search_selected, 0);
        assert!(!view
            .search_hits
            .iter()
            .any(|hit| hit.field_ident == "provider:github"));
        assert_ne!(view.suggestions.selected, Item::Provider("linear".into()));
        assert_ne!(view.current_category(), SettingsCategory::SUGGESTIONS);
        view.search_selected = view
            .search_hits
            .iter()
            .position(|hit| hit.field_ident == "provider:linear")
            .unwrap();
        let mut snapshot = view.suggestions.data.as_ref().unwrap().clone();
        snapshot.providers.clear();
        ready_snapshot(&mut view.suggestions, snapshot);
        view.tick_status();
        assert!(view.search_input.is_some());
        assert!(!view
            .categories
            .iter()
            .any(|row| row.as_tab() == Some(SettingsCategory::SUGGESTIONS)));
        assert!(!view
            .search_hits
            .iter()
            .any(|hit| hit.category == SettingsCategory::SUGGESTIONS));
    }
}
