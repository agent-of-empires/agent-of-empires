use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use reqwest::Method;
use serde::Deserialize;

use super::DialogResult;
use crate::acp::client::{CodedError, HttpClient};
use crate::cli::mcp::printable;
use crate::daemon::{
    ApiErrorCode, McpLoginAction, McpLoginAttemptState, McpLoginAttemptStatus, McpLoginComplete,
    McpLoginCompleted, McpLoginStart, McpLoginStarted, McpRedirectMode,
};
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::styles::Theme;

const WIDTH: u16 = 80;
const MAX_PASTE: usize = 8 * 1024;
const MASK: char = '•';
const POLL_EVERY: Duration = Duration::from_secs(1);
const WAIT_DEADLINE: Duration = Duration::from_secs(11 * 60);
const POLL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoginTarget {
    pub name: String,
    pub provenance: String,
    pub again: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerView {
    name: String,
    provenance: String,
    #[serde(default)]
    login_action: Option<McpLoginAction>,
}

#[derive(Deserialize)]
struct ServersResponse {
    effective: Vec<ServerView>,
    #[serde(default)]
    disabled: Vec<ServerView>,
}

pub(crate) fn eligible(servers: Vec<ServerView>) -> Vec<LoginTarget> {
    servers
        .into_iter()
        .filter_map(|s| {
            let again = match s.login_action? {
                McpLoginAction::LogIn => false,
                McpLoginAction::LogInAgain => true,
                McpLoginAction::CheckLogin | McpLoginAction::None => return None,
            };
            Some(LoginTarget {
                name: s.name,
                provenance: s.provenance,
                again,
            })
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct Refusal {
    pub message: String,
    pub ends_attempt: bool,
    pub uncertain: bool,
}

pub(crate) fn refusal_for(code: Option<ApiErrorCode>) -> Refusal {
    let (message, ends_attempt) = match code {
        Some(ApiErrorCode::ElevationRequired) => (
            "The daemon wants the passphrase confirmed first; confirm it in the dashboard, then try again.",
            false,
        ),
        Some(ApiErrorCode::ReadOnly) => ("The daemon is read-only, so it cannot log in.", true),
        Some(ApiErrorCode::McpServerNotFound) => (
            "No MCP server of that name can log in here any more.",
            true,
        ),
        Some(ApiErrorCode::McpServerUnsupported) => (
            "That server has no login: only an http server without an Authorization header can log in.",
            true,
        ),
        Some(ApiErrorCode::McpServerNotOwned) => (
            "That server comes from the agent's own config; aoe only logs in to servers it owns.",
            true,
        ),
        Some(ApiErrorCode::McpServerNoLoginNeeded) => {
            ("That server does not require login.", true)
        }
        Some(ApiErrorCode::McpProjectRequired) => (
            "That server comes from a project's .mcp.json; log in with `aoe mcp login --project`.",
            true,
        ),
        Some(ApiErrorCode::McpLoginNotFound) => (
            "That login is unknown or already finished; start again.",
            true,
        ),
        Some(ApiErrorCode::McpLoginExpired) => ("The login attempt expired; start again.", true),
        Some(ApiErrorCode::McpLoginInvalid) => (
            "That is not the address this login redirected to; paste the full address the browser ended up on.",
            false,
        ),
        Some(ApiErrorCode::McpLoginRateLimited) => (
            "Too many logins were started; wait a minute and try again.",
            true,
        ),
        Some(ApiErrorCode::McpAuthFailed) => (
            "The login failed: the server or its authorization server refused it.",
            true,
        ),
        _ => ("The daemon refused the request.", true),
    };
    Refusal {
        message: message.to_string(),
        ends_attempt,
        uncertain: code == Some(ApiErrorCode::McpLoginNotFound),
    }
}

fn refusal(error: CodedError) -> Refusal {
    let ambiguous = crate::cli::mcp::is_ambiguous(&error);
    let mut refusal = match error {
        CodedError::Api { code, .. } => refusal_for(code),
        CodedError::Http(_) => Refusal {
            message: "Could not reach the daemon.".to_string(),
            ends_attempt: false,
            uncertain: true,
        },
    };
    refusal.uncertain |= ambiguous;
    refusal
}

#[derive(Debug)]
pub(crate) enum McpLoginEvent {
    Listed(Result<Vec<LoginTarget>, String>),
    Started(Result<McpLoginStarted, Refusal>),
    Polled(Result<McpLoginAttemptStatus, Refusal>),
    Completed(Result<bool, Refusal>),
}

#[derive(Debug)]
pub(crate) enum McpLoginRequest {
    Start(LoginTarget),
    Complete {
        attempt_id: String,
        redirect_url: String,
    },
    Reload,
    CopyLink,
}

async fn client() -> Result<HttpClient, CodedError> {
    let endpoint = crate::acp::client::locate_daemon()
        .await
        .map_err(|_| CodedError::Http(crate::acp::client::HttpError::Transport))?;
    HttpClient::new(endpoint)
        .map_err(|_| CodedError::Http(crate::acp::client::HttpError::Transport))
}

async fn call<T: serde::de::DeserializeOwned>(
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<T, CodedError> {
    let value = client().await?.mutate_coded(method, path, body).await?;
    serde_json::from_value(value)
        .map_err(|_| CodedError::Http(crate::acp::client::HttpError::Transport))
}

async fn login_call<T: serde::de::DeserializeOwned>(
    path: &str,
    body: serde_json::Value,
) -> Result<T, CodedError> {
    let value = client()
        .await?
        .mutate_coded_within(
            Method::POST,
            path,
            Some(body),
            crate::cli::mcp::LOGIN_REQUEST_TIMEOUT,
        )
        .await?;
    serde_json::from_value(value)
        .map_err(|_| CodedError::Http(crate::acp::client::HttpError::Transport))
}

fn servers_path(profile: Option<&str>) -> String {
    match profile {
        Some(profile) => format!(
            "/api/mcp/servers?refresh=true&profile={}",
            percent_encoding::utf8_percent_encode(profile, percent_encoding::NON_ALPHANUMERIC)
        ),
        None => "/api/mcp/servers?refresh=true".to_string(),
    }
}

async fn list(profile: Option<String>) -> McpLoginEvent {
    let path = servers_path(profile.as_deref());
    let listed = call::<ServersResponse>(Method::GET, &path, None)
        .await
        .map(|response| {
            eligible(
                response
                    .effective
                    .into_iter()
                    .chain(response.disabled)
                    .collect(),
            )
        })
        .map_err(|error| refusal(error).message);
    McpLoginEvent::Listed(listed)
}

fn start_body(target: LoginTarget, profile: Option<String>) -> McpLoginStart {
    McpLoginStart {
        server: target.name,
        provenance: Some(target.provenance),
        profile,
        ..Default::default()
    }
}

async fn poll(attempt_id: String) -> McpLoginEvent {
    let path = attempt_path(&attempt_id);
    let polled = tokio::time::timeout(
        POLL_TIMEOUT,
        call::<McpLoginAttemptStatus>(Method::GET, &path, None),
    )
    .await
    .unwrap_or(Err(CodedError::Http(
        crate::acp::client::HttpError::Transport,
    )));
    McpLoginEvent::Polled(polled.map_err(refusal))
}

fn attempt_path(attempt_id: &str) -> String {
    format!(
        "/api/mcp/auth/attempts/{}",
        percent_encoding::utf8_percent_encode(attempt_id, percent_encoding::NON_ALPHANUMERIC)
    )
}

fn withdraw(attempt_id: String) {
    let path = attempt_path(&attempt_id);
    drop(spawn(async move {
        let _ = tokio::time::timeout(POLL_TIMEOUT, async {
            if let Ok(client) = client().await {
                let _ = client.mutate_coded(Method::DELETE, &path, None).await;
            }
        })
        .await;
        McpLoginEvent::Listed(Ok(Vec::new()))
    }));
}

async fn start(target: LoginTarget, profile: Option<String>) -> McpLoginEvent {
    let body = start_body(target, profile);
    let started = match serde_json::to_value(&body) {
        Ok(body) => login_call("/api/mcp/auth/start", body)
            .await
            .map_err(refusal),
        Err(_) => Err(refusal_for(None)),
    };
    McpLoginEvent::Started(started)
}

async fn complete(attempt_id: String, redirect_url: String) -> McpLoginEvent {
    let body = McpLoginComplete {
        attempt_id,
        redirect_url,
    };
    let completed = match serde_json::to_value(&body) {
        Ok(body) => login_call::<McpLoginCompleted>("/api/mcp/auth/complete", body)
            .await
            .map(|c| c.verified)
            .map_err(refusal),
        Err(_) => Err(refusal_for(None)),
    };
    McpLoginEvent::Completed(completed)
}

fn spawn(
    work: impl std::future::Future<Output = McpLoginEvent> + Send + 'static,
) -> mpsc::Receiver<McpLoginEvent> {
    let (tx, rx) = mpsc::channel();
    let failed = tx.clone();
    let run = move || {
        let event = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(work),
            Err(_) => McpLoginEvent::Listed(Err("could not start the login worker".to_string())),
        };
        let _ = tx.send(event);
    };
    if std::thread::Builder::new()
        .name("aoe-mcp-login".to_string())
        .spawn(run)
        .is_err()
    {
        let _ = failed.send(McpLoginEvent::Listed(Err(
            "could not start the login worker".to_string(),
        )));
    }
    rx
}

enum Phase {
    Loading,
    Pick {
        targets: Vec<LoginTarget>,
        selected: usize,
    },
    Starting,
    Waiting {
        attempt_id: String,
        url: String,
        next_poll: Option<Instant>,
        deadline: Instant,
    },
    Paste {
        attempt_id: String,
        url: String,
        submitting: bool,
        next_poll: Option<Instant>,
        polls: bool,
    },
    Done {
        verified: bool,
    },
    Failed {
        message: String,
    },
}

pub(crate) struct McpLoginDialog {
    phase: Phase,
    pasted: String,
    notice: Option<String>,
    pending: Option<mpsc::Receiver<McpLoginEvent>>,
    abandoned: Option<String>,
    starting: Option<mpsc::Receiver<McpLoginEvent>>,
    profile: Option<String>,
    footer: HintButtons,
}

impl McpLoginDialog {
    pub fn new() -> Self {
        Self {
            phase: Phase::Loading,
            pasted: String::new(),
            notice: None,
            pending: None,
            abandoned: None,
            starting: None,
            profile: None,
            footer: HintButtons::default(),
        }
    }

    pub fn open(profile: Option<String>) -> Self {
        let mut dialog = Self::new();
        dialog.pending = Some(spawn(list(profile.clone())));
        dialog.profile = profile;
        dialog
    }

    pub fn dispatch(&mut self, request: McpLoginRequest) {
        let work = match request {
            McpLoginRequest::Start(target) => spawn(start(target, self.profile.clone())),
            McpLoginRequest::Complete {
                attempt_id,
                redirect_url,
            } => spawn(complete(attempt_id, redirect_url)),
            McpLoginRequest::Reload => {
                self.phase = Phase::Loading;
                spawn(list(self.profile.clone()))
            }
            McpLoginRequest::CopyLink => return,
        };
        self.pending = Some(work);
    }

    pub fn abandon(&mut self) {
        if let Some(attempt_id) = self.abandoned.take() {
            withdraw(attempt_id);
        }
        if let Some(starting) = self.starting.take() {
            let _ = std::thread::Builder::new()
                .name("aoe-mcp-login-withdraw".to_string())
                .spawn(move || {
                    if let Ok(McpLoginEvent::Started(Ok(started))) = starting.recv() {
                        withdraw(started.attempt_id);
                    }
                });
        }
    }

    fn past_deadline(&mut self, now: Instant) -> bool {
        match &self.phase {
            Phase::Waiting { deadline, .. } if now >= *deadline => {
                self.phase = Phase::Failed {
                    message: "The browser did not come back in time; start again.".to_string(),
                };
                true
            }
            _ => false,
        }
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> Option<String> {
        if self.past_deadline(now) {
            return None;
        }
        let (Phase::Waiting {
            attempt_id,
            next_poll,
            ..
        }
        | Phase::Paste {
            attempt_id,
            next_poll,
            submitting: false,
            ..
        }) = &mut self.phase
        else {
            return None;
        };
        match next_poll {
            Some(at) if now >= *at => {
                *next_poll = None;
                Some(attempt_id.clone())
            }
            _ => None,
        }
    }

    pub fn tick(&mut self) -> bool {
        self.tick_at(Instant::now())
    }

    fn tick_at(&mut self, now: Instant) -> bool {
        if self.past_deadline(now) {
            self.pending = None;
            return true;
        }
        if self.pending.is_none() {
            let was_waiting = matches!(self.phase, Phase::Waiting { .. });
            if let Some(attempt_id) = self.poll_due(now) {
                self.pending = Some(spawn(poll(attempt_id)));
            }
            return was_waiting && !matches!(self.phase, Phase::Waiting { .. });
        }
        let Some(pending) = &self.pending else {
            return false;
        };
        match pending.try_recv() {
            Ok(event) => {
                self.pending = None;
                self.apply(event);
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                self.apply(McpLoginEvent::Listed(Err(
                    "the login worker stopped".to_string()
                )));
                true
            }
        }
    }

    pub fn url(&self) -> Option<&str> {
        match &self.phase {
            Phase::Paste { url, .. } | Phase::Waiting { url, .. } => Some(url),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn settle_for_test(&mut self) {
        if let Some(pending) = self.pending.take() {
            let event = pending
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("no MCP login event before the deadline");
            self.apply(event);
        }
    }

    #[cfg(test)]
    fn pasted_len(&self) -> usize {
        self.pasted.len()
    }

    fn clear_pasted(&mut self) {
        self.pasted.clear();
        self.pasted.shrink_to_fit();
    }

    pub(crate) fn apply(&mut self, event: McpLoginEvent) {
        match event {
            McpLoginEvent::Listed(Ok(targets)) => {
                self.phase = Phase::Pick {
                    targets,
                    selected: 0,
                }
            }
            McpLoginEvent::Listed(Err(message)) => self.phase = Phase::Failed { message },
            McpLoginEvent::Started(Ok(started)) => {
                self.clear_pasted();
                self.notice = None;
                self.phase = match started.redirect_mode {
                    McpRedirectMode::Daemon => {
                        let now = Instant::now();
                        Phase::Waiting {
                            attempt_id: started.attempt_id,
                            url: started.authorization_url,
                            next_poll: Some(now),
                            deadline: now + WAIT_DEADLINE,
                        }
                    }
                    McpRedirectMode::Paste => Phase::Paste {
                        attempt_id: started.attempt_id,
                        url: started.authorization_url,
                        submitting: false,
                        next_poll: None,
                        polls: false,
                    },
                };
            }
            McpLoginEvent::Polled(polled) => {
                let (Phase::Waiting { next_poll, .. } | Phase::Paste { next_poll, .. }) =
                    &mut self.phase
                else {
                    return;
                };
                let failed = |message: &str| Phase::Failed {
                    message: message.to_string(),
                };
                match polled {
                    Ok(McpLoginAttemptStatus {
                        status: McpLoginAttemptState::Pending,
                        ..
                    }) => *next_poll = Some(Instant::now() + POLL_EVERY),
                    Ok(McpLoginAttemptStatus {
                        status: McpLoginAttemptState::LoggedIn,
                        verified,
                        ..
                    }) => {
                        self.phase = Phase::Done {
                            verified: verified.unwrap_or(false),
                        }
                    }
                    Ok(McpLoginAttemptStatus {
                        status: McpLoginAttemptState::Expired,
                        ..
                    }) => self.phase = failed("The login attempt expired; start again."),
                    Ok(McpLoginAttemptStatus {
                        status: McpLoginAttemptState::Cancelled,
                        ..
                    }) => self.phase = failed("The login was cancelled; start again."),
                    Ok(McpLoginAttemptStatus {
                        status: McpLoginAttemptState::Failed,
                        ..
                    }) => {
                        self.phase = failed(
                            "The login failed: the server or its authorization server refused it.",
                        )
                    }
                    Err(refusal) if refusal.ends_attempt => {
                        self.phase = Phase::Failed {
                            message: refusal.message,
                        }
                    }
                    Err(_) => *next_poll = Some(Instant::now() + POLL_EVERY),
                }
                if !matches!(self.phase, Phase::Paste { .. }) {
                    self.clear_pasted();
                }
            }
            McpLoginEvent::Started(Err(refusal)) => {
                self.phase = Phase::Failed {
                    message: refusal.message,
                }
            }
            McpLoginEvent::Completed(Ok(verified)) => {
                self.clear_pasted();
                self.phase = Phase::Done { verified };
            }
            McpLoginEvent::Completed(Err(refusal)) => {
                let reconcile = refusal.uncertain && matches!(self.phase, Phase::Paste { .. });
                if refusal.ends_attempt && !reconcile {
                    self.clear_pasted();
                    self.phase = Phase::Failed {
                        message: refusal.message,
                    };
                } else {
                    if let Phase::Paste {
                        submitting,
                        next_poll,
                        polls,
                        ..
                    } = &mut self.phase
                    {
                        *submitting = false;
                        *polls |= reconcile;
                        if *polls {
                            *next_poll = Some(Instant::now());
                        }
                    }
                    self.notice = Some(if reconcile {
                        "Checking whether the login already finished.".to_string()
                    } else {
                        refusal.message
                    });
                }
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<McpLoginRequest> {
        if key.code == KeyCode::Esc {
            self.clear_pasted();
            let pending = self.pending.take();
            if matches!(self.phase, Phase::Starting) {
                self.starting = pending;
            }
            self.abandoned = match &self.phase {
                Phase::Waiting { attempt_id, .. } | Phase::Paste { attempt_id, .. } => {
                    Some(attempt_id.clone())
                }
                _ => None,
            };
            return DialogResult::Cancel;
        }
        match &mut self.phase {
            Phase::Pick { targets, selected } => match key.code {
                KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                    DialogResult::Continue
                }
                KeyCode::Down => {
                    if *selected + 1 < targets.len() {
                        *selected += 1;
                    }
                    DialogResult::Continue
                }
                KeyCode::Enter => match targets.get(*selected).cloned() {
                    Some(target) => {
                        self.phase = Phase::Starting;
                        DialogResult::Submit(McpLoginRequest::Start(target))
                    }
                    None => DialogResult::Continue,
                },
                _ => DialogResult::Continue,
            },
            Phase::Waiting {
                attempt_id, url, ..
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('y') if ctrl => DialogResult::Submit(McpLoginRequest::CopyLink),
                    KeyCode::Char('p') if !ctrl => {
                        self.phase = Phase::Paste {
                            attempt_id: std::mem::take(attempt_id),
                            url: std::mem::take(url),
                            submitting: false,
                            next_poll: Some(Instant::now()),
                            polls: true,
                        };
                        self.pending = None;
                        DialogResult::Continue
                    }
                    _ => DialogResult::Continue,
                }
            }
            Phase::Paste {
                attempt_id,
                submitting: false,
                ..
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Enter => {
                        let redirect_url = self.pasted.trim().to_string();
                        if redirect_url.is_empty() {
                            return DialogResult::Continue;
                        }
                        let attempt_id = attempt_id.clone();
                        if let Phase::Paste { submitting, .. } = &mut self.phase {
                            *submitting = true;
                        }
                        self.clear_pasted();
                        self.notice = None;
                        DialogResult::Submit(McpLoginRequest::Complete {
                            attempt_id,
                            redirect_url,
                        })
                    }
                    KeyCode::Char('y') if ctrl => DialogResult::Submit(McpLoginRequest::CopyLink),
                    KeyCode::Backspace => {
                        self.pasted.pop();
                        DialogResult::Continue
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        self.push_text(&c.to_string());
                        DialogResult::Continue
                    }
                    _ => DialogResult::Continue,
                }
            }
            Phase::Done { .. } if key.code == KeyCode::Enter => DialogResult::Cancel,
            Phase::Failed { .. } if key.code == KeyCode::Enter => {
                self.phase = Phase::Loading;
                DialogResult::Submit(McpLoginRequest::Reload)
            }
            _ => DialogResult::Continue,
        }
    }

    fn push_text(&mut self, text: &str) {
        self.notice = None;
        for c in text.chars().filter(|c| !c.is_control()) {
            if self.pasted.len() + c.len_utf8() > MAX_PASTE {
                self.notice = Some("That is too long to be a redirect address.".to_string());
                return;
            }
            self.pasted.push(c);
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if matches!(
            self.phase,
            Phase::Paste {
                submitting: false,
                ..
            }
        ) {
            self.push_text(text);
        }
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<KeyEvent> {
        self.footer.key_at(col, row)
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.footer.handle_hover(col, row)
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let width = WIDTH.min(area.width);
        let text_w = usize::from(width.saturating_sub(6)).max(1);
        let rows = |text: &str| text.chars().count().div_ceil(text_w).max(1) as u16;
        let prose = |text: &str| rows(text) + 1;
        let plain = Style::default().fg(theme.text);
        let dim = Style::default().fg(theme.dimmed);
        let accent = Style::default().fg(theme.accent);
        let error = Style::default().fg(theme.error);

        let mut blocks: Vec<(Paragraph, u16)> = Vec::new();
        let mut hints: Vec<(&str, &str, KeyCode)> = Vec::new();
        let text = |t: String, style: Style| {
            let height = prose(&t);
            (
                Paragraph::new(t).style(style).wrap(Wrap { trim: true }),
                height,
            )
        };
        match &self.phase {
            Phase::Loading => {
                blocks.push(text("Loading the MCP servers…".to_string(), plain));
                hints.push(("Esc", "cancel", KeyCode::Esc));
            }
            Phase::Pick { targets, .. } if targets.is_empty() => {
                blocks.push(text(
                    "No MCP server here asks for a login. Only http servers without an Authorization header from aoe's mcp.json or a profile can; a project's servers log in with `aoe mcp login --project`, and `aoe mcp login <name>` tries a server whose answer is unknown."
                        .to_string(),
                    plain,
                ));
                hints.push(("Esc", "close", KeyCode::Esc));
            }
            Phase::Pick { targets, selected } => {
                blocks.push(text("Pick the MCP server to log in to:".to_string(), plain));
                for (i, target) in targets.iter().enumerate() {
                    let marker = if i == *selected { "> " } else { "  " };
                    let line = Line::from(vec![
                        Span::styled(marker, accent),
                        Span::styled(
                            printable(&target.name),
                            if i == *selected { accent } else { plain },
                        ),
                        Span::styled(format!("  {}", printable(&target.provenance)), dim),
                        Span::styled(if target.again { "  log in again" } else { "" }, dim),
                    ]);
                    blocks.push((Paragraph::new(line), 1));
                }
                hints.push(("Enter", "log in", KeyCode::Enter));
                hints.push(("Esc", "cancel", KeyCode::Esc));
            }
            Phase::Starting => {
                blocks.push(text("Starting the login…".to_string(), plain));
                hints.push(("Esc", "cancel", KeyCode::Esc));
            }
            Phase::Waiting { url, .. } => {
                blocks.push(text(
                    "Open this address in a browser and sign in. Waiting for the browser to come back to aoe…"
                        .to_string(),
                    plain,
                ));
                let shown = printable(url);
                let height = rows(&shown);
                blocks.push((
                    Paragraph::new(shown)
                        .style(accent)
                        .wrap(Wrap { trim: false }),
                    height + 1,
                ));
                blocks.push(text(
                    "Having trouble? Press p to paste the address the browser ends up on instead."
                        .to_string(),
                    dim,
                ));
                hints.push(("p", "paste instead", KeyCode::Char('p')));
                hints.push(("Ctrl+Y", "copy link", KeyCode::Null));
                hints.push(("Esc", "cancel", KeyCode::Esc));
            }
            Phase::Paste {
                url, submitting, ..
            } => {
                blocks.push(text(
                    "Open this address in a browser and sign in. The browser then lands on an address that does not load; copy that full address and paste it here."
                        .to_string(),
                    plain,
                ));
                let shown = printable(url);
                let height = rows(&shown);
                blocks.push((
                    Paragraph::new(shown)
                        .style(accent)
                        .wrap(Wrap { trim: false }),
                    height + 1,
                ));
                if *submitting {
                    blocks.push(text("Completing the login…".to_string(), dim));
                    hints.push(("Esc", "close", KeyCode::Esc));
                } else {
                    let masked = MASK.to_string().repeat(self.pasted.chars().count().min(40));
                    let line = Line::from(vec![
                        Span::styled("Redirect address:", accent),
                        Span::raw(" "),
                        Span::styled(masked, accent),
                        Span::styled(" ", Style::default().fg(theme.background).bg(theme.accent)),
                    ]);
                    blocks.push((Paragraph::new(line), 1));
                    hints.push(("Enter", "complete", KeyCode::Enter));
                    hints.push(("Ctrl+Y", "copy link", KeyCode::Null));
                    hints.push(("Esc", "cancel", KeyCode::Esc));
                }
                if let Some(notice) = &self.notice {
                    blocks.push(text(notice.clone(), error));
                }
            }
            Phase::Done { verified } => {
                blocks.push(text(
                    "Logged in. Running sessions need a respawn.".to_string(),
                    plain,
                ));
                if !verified {
                    blocks.push(text(
                        "The server could not be reached to confirm the login; it was saved anyway."
                            .to_string(),
                        dim,
                    ));
                }
                hints.push(("Enter", "close", KeyCode::Enter));
            }
            Phase::Failed { message } => {
                blocks.push(text(printable(message), error));
                hints.push(("Enter", "start again", KeyCode::Enter));
                hints.push(("Esc", "close", KeyCode::Esc));
            }
        }

        let body_height: u16 = blocks.iter().map(|(_, h)| h).sum();
        let height = body_height + 6;
        let block =
            super::dialog_block(" Log in to an MCP server ", theme).padding(Padding::horizontal(1));
        let (_, inner) = super::render_dialog_frame(frame, area, width, height, block);
        let mut constraints: Vec<Constraint> =
            blocks.iter().map(|(_, h)| Constraint::Length(*h)).collect();
        constraints.push(Constraint::Length(1));
        constraints.push(Constraint::Min(1));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);
        for (i, (paragraph, _)) in blocks.into_iter().enumerate() {
            frame.render_widget(paragraph, chunks[i]);
        }
        self.footer.render(
            frame,
            chunks[chunks.len() - 1],
            theme,
            &hints,
            Alignment::Left,
        );
    }
}

impl Default for McpLoginDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for McpLoginDialog {
    fn drop(&mut self) {
        self.clear_pasted();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_render::draw;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn screen(dialog: &mut McpLoginDialog) -> String {
        let buf = draw(100, 30, |f, theme| dialog.render(f, f.area(), theme));
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn target(name: &str, provenance: &str) -> LoginTarget {
        LoginTarget {
            name: name.to_string(),
            provenance: provenance.to_string(),
            again: false,
        }
    }

    fn listed(targets: Vec<LoginTarget>) -> McpLoginDialog {
        let mut dialog = McpLoginDialog::new();
        dialog.apply(McpLoginEvent::Listed(Ok(targets)));
        dialog
    }

    fn started(dialog: &mut McpLoginDialog, url: &str) {
        dialog.apply(McpLoginEvent::Started(Ok(McpLoginStarted {
            attempt_id: "attempt-1".to_string(),
            authorization_url: url.to_string(),
            redirect_mode: crate::daemon::McpRedirectMode::Paste,
        })));
    }

    #[test]
    fn the_picker_lists_servers_that_need_a_login_or_hold_one_and_includes_disabled_ones() {
        let listing: ServersResponse = serde_json::from_value(serde_json::json!({
            "effective": [
                { "name": "docs", "provenance": "global", "loginAction": "log_in" },
                { "name": "wiki", "provenance": "profile:work", "loginAction": "log_in_again" },
                { "name": "open", "provenance": "global", "loginAction": "none" },
                { "name": "maybe", "provenance": "global", "loginAction": "check_login" },
                { "name": "local", "provenance": "global" },
                { "name": "native", "provenance": "agent-native:claude" },
            ],
            "disabled": [
                { "name": "off", "provenance": "global", "loginAction": "log_in" },
                { "name": "off-open", "provenance": "global", "loginAction": "none" },
            ],
        }))
        .unwrap();
        let targets = eligible(
            listing
                .effective
                .into_iter()
                .chain(listing.disabled)
                .collect(),
        );
        assert_eq!(
            targets,
            vec![
                target("docs", "global"),
                LoginTarget {
                    again: true,
                    ..target("wiki", "profile:work")
                },
                target("off", "global"),
            ]
        );
    }

    #[test]
    fn a_stored_login_is_marked_in_the_picker() {
        let mut dialog = listed(vec![LoginTarget {
            again: true,
            ..target("docs", "global")
        }]);
        assert!(screen(&mut dialog).contains("log in again"));
    }

    #[test]
    fn picking_a_server_starts_its_login_with_its_provenance() {
        let mut dialog = listed(vec![
            target("docs", "global"),
            target("wiki", "profile:work"),
        ]);
        dialog.handle_key(key(KeyCode::Down));
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(McpLoginRequest::Start(picked)) => {
                assert_eq!(picked, target("wiki", "profile:work"))
            }
            _ => panic!("expected a start"),
        }
        assert!(screen(&mut dialog).contains("Starting the login"));
    }

    #[test]
    fn no_eligible_server_says_why_and_esc_closes() {
        let mut dialog = listed(Vec::new());
        let shown = screen(&mut dialog);
        assert!(
            shown.contains("No MCP server here asks for a login"),
            "{shown}"
        );
        assert!(!shown.contains("plugin"), "{shown}");
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Continue
        ));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn the_pasted_redirect_completes_the_login_and_the_field_is_cleared() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/authorize?state=S");
        assert!(screen(&mut dialog).contains("https://auth.example.test/authorize?state=S"));

        dialog.handle_paste("  http://127.0.0.1:1/callback?code=SECRET-CODE&state=S\r\n");
        let shown = screen(&mut dialog);
        assert!(!shown.contains("SECRET-CODE"), "{shown}");
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(McpLoginRequest::Complete {
                attempt_id,
                redirect_url,
            }) => {
                assert_eq!(attempt_id, "attempt-1");
                assert_eq!(
                    redirect_url,
                    "http://127.0.0.1:1/callback?code=SECRET-CODE&state=S"
                );
            }
            _ => panic!("expected a completion"),
        }
        assert_eq!(dialog.pasted_len(), 0);
        dialog.apply(McpLoginEvent::Completed(Ok(true)));
        assert!(screen(&mut dialog).contains("Logged in. Running sessions need a respawn."));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn an_unconfirmed_login_is_reported() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        dialog.handle_paste("http://127.0.0.1:1/callback?code=c&state=s");
        dialog.handle_key(key(KeyCode::Enter));
        dialog.apply(McpLoginEvent::Completed(Ok(false)));
        assert!(screen(&mut dialog).contains("could not be reached to confirm"));
    }

    #[test]
    fn a_rejected_redirect_keeps_the_attempt_and_says_why() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        dialog.handle_paste("http://127.0.0.1:1/callback?code=wrong");
        dialog.handle_key(key(KeyCode::Enter));
        dialog.apply(McpLoginEvent::Completed(Err(refusal_for(Some(
            ApiErrorCode::McpLoginInvalid,
        )))));
        let shown = screen(&mut dialog);
        assert!(shown.contains("not the address this login"), "{shown}");
        assert!(shown.contains("https://auth.example.test/a"), "{shown}");
        dialog.handle_paste("http://127.0.0.1:1/callback?code=right&state=s");
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(McpLoginRequest::Complete { .. })
        ));
    }

    #[test]
    fn an_expired_attempt_ends_and_enter_lists_again() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        dialog.handle_paste("http://127.0.0.1:1/callback?code=c&state=s");
        dialog.handle_key(key(KeyCode::Enter));
        dialog.apply(McpLoginEvent::Completed(Err(refusal_for(Some(
            ApiErrorCode::McpLoginExpired,
        )))));
        assert!(screen(&mut dialog).contains("expired"));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(McpLoginRequest::Reload)
        ));
    }

    #[test]
    fn server_strings_lose_control_characters_before_they_are_drawn() {
        let mut dialog = listed(vec![target("do\u{1b}[31mcs\u{202e}", "global")]);
        let shown = screen(&mut dialog);
        assert!(
            !shown.contains('\u{1b}') && !shown.contains('\u{202e}'),
            "{shown}"
        );
        assert!(shown.contains("do?[31mcs?"), "{shown}");
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a\u{7}b");
        assert!(screen(&mut dialog).contains("https://auth.example.test/a?b"));
    }

    #[test]
    fn copy_link_asks_the_owner_and_esc_cancels_the_paste() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        assert!(matches!(
            dialog.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            DialogResult::Submit(McpLoginRequest::CopyLink)
        ));
        assert_eq!(dialog.url(), Some("https://auth.example.test/a"));
        dialog.handle_paste("http://127.0.0.1:1/callback?code=c");
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        assert_eq!(dialog.pasted_len(), 0);
    }

    fn started_daemon(dialog: &mut McpLoginDialog, url: &str) {
        dialog.apply(McpLoginEvent::Started(Ok(McpLoginStarted {
            attempt_id: "attempt-1".to_string(),
            authorization_url: url.to_string(),
            redirect_mode: crate::daemon::McpRedirectMode::Daemon,
        })));
    }

    fn polled(state: McpLoginAttemptState, verified: Option<bool>) -> McpLoginEvent {
        McpLoginEvent::Polled(Ok(McpLoginAttemptStatus {
            status: state,
            verified,
            error: None,
        }))
    }

    #[test]
    fn a_start_lets_the_daemon_pick_the_redirect() {
        let body = start_body(target("docs", "global"), None);
        assert_eq!(body.redirect_mode, None);
        assert_eq!(body.provenance.as_deref(), Some("global"));
        assert_eq!(body.profile, None);
    }

    #[test]
    fn the_tuis_profile_reaches_the_list_and_the_start() {
        assert_eq!(servers_path(None), "/api/mcp/servers?refresh=true");
        assert_eq!(
            servers_path(Some("my work")),
            "/api/mcp/servers?refresh=true&profile=my%20work"
        );
        let body = start_body(target("docs", "profile:my work"), Some("my work".into()));
        assert_eq!(body.profile.as_deref(), Some("my work"));
    }

    #[test]
    fn esc_while_starting_withdraws_the_attempt_once_it_arrives() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        let (tx, rx) = mpsc::channel();
        dialog.pending = Some(rx);
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        assert_eq!(dialog.abandoned, None);
        let starting = dialog
            .starting
            .take()
            .expect("the start is kept to withdraw it");
        tx.send(McpLoginEvent::Started(Ok(McpLoginStarted {
            attempt_id: "attempt-late".to_string(),
            authorization_url: "https://auth.example.test/a".to_string(),
            redirect_mode: crate::daemon::McpRedirectMode::Daemon,
        })))
        .unwrap();
        assert!(matches!(
            starting.recv().unwrap(),
            McpLoginEvent::Started(Ok(started)) if started.attempt_id == "attempt-late"
        ));
    }

    #[test]
    fn pasting_keeps_polling_so_a_browser_return_still_wins() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        dialog.handle_key(key(KeyCode::Char('p')));
        dialog.handle_paste("http://half-typed");
        let now = std::time::Instant::now();
        assert_eq!(dialog.poll_due(now).as_deref(), Some("attempt-1"));
        dialog.apply(polled(McpLoginAttemptState::Pending, None));
        assert!(screen(&mut dialog).contains("Redirect address"));
        dialog.apply(McpLoginEvent::Completed(Err(refusal_for(Some(
            ApiErrorCode::McpLoginInvalid,
        )))));
        assert_eq!(
            dialog
                .poll_due(now + std::time::Duration::from_secs(2))
                .as_deref(),
            Some("attempt-1"),
            "a rejected paste resumes polling"
        );
        dialog.apply(polled(McpLoginAttemptState::LoggedIn, Some(true)));
        assert!(screen(&mut dialog).contains("Logged in. Running sessions need a respawn."));
        assert_eq!(dialog.pasted_len(), 0);
    }

    #[test]
    fn an_uncertain_paste_result_checks_the_attempt_before_asking_again() {
        let transport = || refusal(CodedError::Http(crate::acp::client::HttpError::Transport));
        let not_found = || refusal_for(Some(ApiErrorCode::McpLoginNotFound));
        for lost in [transport as fn() -> Refusal, not_found] {
            let mut dialog = listed(vec![target("docs", "global")]);
            dialog.handle_key(key(KeyCode::Enter));
            started(&mut dialog, "https://auth.example.test/a");
            dialog.handle_paste("http://127.0.0.1:1/callback?code=c&state=s");
            dialog.handle_key(key(KeyCode::Enter));
            dialog.apply(McpLoginEvent::Completed(Err(lost())));
            assert!(
                dialog.poll_due(std::time::Instant::now()).is_some(),
                "the attempt's status is polled"
            );
            dialog.apply(polled(McpLoginAttemptState::LoggedIn, Some(true)));
            assert!(screen(&mut dialog).contains("Logged in. Running sessions need a respawn."));
        }
    }

    #[test]
    fn a_paste_only_login_does_not_poll() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        assert_eq!(dialog.poll_due(std::time::Instant::now()), None);
    }

    #[test]
    fn a_daemon_login_waits_for_the_browser_and_polling_finishes_it() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        let shown = screen(&mut dialog);
        assert!(shown.contains("Waiting for the browser"), "{shown}");
        assert!(shown.contains("https://auth.example.test/a"), "{shown}");
        let now = std::time::Instant::now();
        assert_eq!(dialog.poll_due(now).as_deref(), Some("attempt-1"));
        assert_eq!(dialog.poll_due(now), None);
        dialog.apply(polled(McpLoginAttemptState::Pending, None));
        assert!(screen(&mut dialog).contains("Waiting for the browser"));
        assert_eq!(
            dialog
                .poll_due(now + std::time::Duration::from_secs(2))
                .as_deref(),
            Some("attempt-1")
        );
        dialog.apply(polled(McpLoginAttemptState::LoggedIn, Some(true)));
        assert!(screen(&mut dialog).contains("Logged in. Running sessions need a respawn."));
    }

    #[test]
    fn a_waiting_login_can_fall_back_to_pasting() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Char('p'))),
            DialogResult::Continue
        ));
        dialog.handle_paste("https://aoe.example.test/api/mcp/auth/callback?code=c&state=s");
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(McpLoginRequest::Complete { attempt_id, .. }) => {
                assert_eq!(attempt_id, "attempt-1")
            }
            _ => panic!("expected a completion"),
        }
    }

    #[test]
    fn an_expired_or_failed_wait_offers_to_start_again() {
        for (state, text) in [
            (McpLoginAttemptState::Expired, "expired"),
            (McpLoginAttemptState::Failed, "refused"),
        ] {
            let mut dialog = listed(vec![target("docs", "global")]);
            dialog.handle_key(key(KeyCode::Enter));
            started_daemon(&mut dialog, "https://auth.example.test/a");
            dialog.apply(polled(state, None));
            assert!(screen(&mut dialog).contains(text), "{state:?}");
            assert!(matches!(
                dialog.handle_key(key(KeyCode::Enter)),
                DialogResult::Submit(McpLoginRequest::Reload)
            ));
        }
    }

    #[test]
    fn esc_while_waiting_withdraws_the_attempt_and_a_hung_poll_still_meets_the_deadline() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        let (_tx, rx) = mpsc::channel();
        dialog.pending = Some(rx);
        assert!(dialog.tick_at(std::time::Instant::now() + WAIT_DEADLINE + WAIT_DEADLINE));
        assert!(dialog.pending.is_none());
        assert!(screen(&mut dialog).contains("did not come back"));

        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        assert_eq!(dialog.abandoned.as_deref(), Some("attempt-1"));

        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Esc));
        assert_eq!(dialog.abandoned, None);
    }

    #[test]
    fn a_waiting_login_gives_up_at_its_deadline() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started_daemon(&mut dialog, "https://auth.example.test/a");
        assert_eq!(
            dialog.poll_due(std::time::Instant::now() + WAIT_DEADLINE + WAIT_DEADLINE),
            None
        );
        assert!(screen(&mut dialog).contains("did not come back"));
    }

    #[test]
    fn esc_cancels_while_the_login_completes() {
        let mut dialog = listed(vec![target("docs", "global")]);
        dialog.handle_key(key(KeyCode::Enter));
        started(&mut dialog, "https://auth.example.test/a");
        dialog.handle_paste("http://127.0.0.1:1/callback?code=c&state=s");
        let (_tx, rx) = mpsc::channel();
        dialog.pending = Some(rx);
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(McpLoginRequest::Complete { .. })
        ));
        assert!(screen(&mut dialog).contains("Completing the login"));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        assert!(dialog.pending.is_none());
        assert_eq!(dialog.pasted_len(), 0);
    }

    #[test]
    fn refusals_map_to_their_code_and_never_carry_the_daemon_text() {
        let refusal = |code| refusal_for(Some(code));
        assert!(refusal(ApiErrorCode::McpServerNotOwned)
            .message
            .contains("servers it owns"));
        assert!(refusal(ApiErrorCode::McpServerNoLoginNeeded)
            .message
            .contains("does not require login"));
        assert!(refusal(ApiErrorCode::McpLoginRateLimited)
            .message
            .contains("wait a minute"));
        assert!(refusal_for(None).message.contains("refused"));
    }
}
