//! Suggested sessions browser. Items come from the daemon's suggestions API;
//! Enter starts one with its kind's preset through `start`, and `e` opens the
//! regular new-session dialog prefilled from `prepare`. Provider text is
//! untrusted: it is shown as plain text, control characters stripped, and the
//! prompt Enter will send is visible before it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::daemon::suggestions::{DismissScope, Item, Prepared, Provider, Snapshot, Started};
#[cfg(test)]
use crate::daemon::suggestions::{Draft, Prefs, PreparedProject};

#[cfg(not(test))]
use crate::acp::client::locate_daemon;
#[cfg(not(test))]
use crate::daemon::DaemonClient;
use crate::session::Status;
use crate::tui::components::text::{
    fixed_width, rendered_width, truncate_to_width, wrapped_line_count,
};
use crate::tui::home::icons::{
    ICON_ARCHIVED_SECTION, ICON_ERROR, ICON_IDLE, ICON_RUNNING, ICON_STOPPED, ICON_SUGGESTED,
    ICON_UNKNOWN, ICON_WAITING,
};
use crate::tui::session_feed::MutationBlock;
use crate::tui::styles::Theme;
use crate::tui::worker::Worker;

/// How long an `X` waits for its confirming Enter. Expiring the ask means a
/// forgotten one cannot be confirmed much later, after the list moved on.
const FOREVER_ARM_TTL: Duration = Duration::from_secs(10);

/// Open and not started: what Start and batch marking act on.
fn item_startable(item: &Item) -> bool {
    !item.stale && !item.dismissed && item.started_session.is_none()
}

/// The gutter glyph and colour for an item, in the Session list's vocabulary: the
/// state of the Session Enter opens, or that a still-open item is ready to start.
fn status_icon(store: &SuggestionsFeed, item: &Item, theme: &Theme) -> (&'static str, Style) {
    let style = |color: Color| Style::default().fg(color);
    if item.dismissed {
        return (ICON_STOPPED, style(theme.dimmed));
    }
    let Some(started) = item.started_session.as_ref() else {
        return if item.stale {
            (ICON_ERROR, style(theme.dimmed))
        } else {
            (ICON_SUGGESTED, style(theme.accent))
        };
    };
    if started.archived {
        return (ICON_ARCHIVED_SECTION, style(theme.dimmed));
    }
    // A Session that never got its prompt needs the user whatever its status says.
    if store.blocked_prompt(item).is_some() {
        return (ICON_ERROR, style(theme.error));
    }
    match Status::from_api_str(&started.status) {
        Some(Status::Running | Status::Starting | Status::Creating) => {
            (ICON_RUNNING, style(theme.running))
        }
        Some(Status::Waiting) => (ICON_WAITING, style(theme.waiting)),
        Some(Status::Error | Status::Deleting) => (ICON_ERROR, style(theme.error)),
        Some(Status::Stopped) => (ICON_STOPPED, style(theme.dimmed)),
        Some(Status::Idle) => (ICON_IDLE, style(theme.idle)),
        Some(Status::Unknown) | None => (ICON_UNKNOWN, style(theme.waiting)),
    }
}

/// `(key, name)` for the item's repository or resolved Project.
fn item_group(item: &Item) -> Option<(&str, &str)> {
    if let Some(repo) = item.mapping_key.as_deref() {
        return Some((repo, repo.rsplit('/').next().unwrap_or(repo)));
    }
    item.resolved_project
        .as_ref()
        .map(|p| (p.path.as_str(), p.name.as_str()))
}

/// The kind's preset rows the New Session dialog starts from.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Preset {
    /// `None` leaves the dialog's own default view.
    pub structured: Option<bool>,
    pub worktree: bool,
    pub sandbox: bool,
    pub yolo: bool,
}

/// A suggestion resolved to a registered project, ready for the dialog.
pub(super) struct Start {
    pub provider: String,
    pub source_ref: String,
    pub reason: String,
    /// The provider's `preview`, untrusted; `None` when it is blank.
    pub source_text: Option<String>,
    /// `None` when no single registered project matched; the dialog asks for one.
    pub path: Option<String>,
    /// The repo's other mapped Projects, the dialog's extra repos.
    pub extra_paths: Vec<String>,
    pub title: String,
    pub initial_prompt: String,
    /// The agent to preselect; `None` when no saved preset chose one, so the project's
    /// `default_tool` still applies to the path the dialog resolves.
    pub tool: Option<String>,
    pub preset: Preset,
    /// Links the created Session to the suggestion; `None` for "Start another".
    pub suggestion: Option<crate::session::SuggestionOrigin>,
    pub suggestion_trigger: Option<String>,
}

/// What `POST /api/suggestions/start` answered, as the TUI acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StartAnswer {
    Started {
        session_id: String,
        title: String,
    },
    /// The item has a Session already; `None` while that Session is still being created.
    AlreadyStarted(Option<String>),
    /// Repository hooks need approval first: the commands to show, and the
    /// fingerprint the approval must quote.
    NeedsTrust {
        commands: Vec<String>,
        /// One-line summaries of the repository's MCP servers.
        mcp_summaries: Vec<String>,
        fingerprint: serde_json::Value,
    },
    /// The hooks changed after the review: ask again for a fresh one.
    TrustChanged,
    /// The item's repo is linked to no Project, so the wizard has to ask for one.
    NoProject,
    Failed(String),
}

fn start_answer(status: u16, body: &serde_json::Value) -> StartAnswer {
    let field = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
    match (status, body["error"].as_str().unwrap_or_default()) {
        (200..=299, _) => StartAnswer::Started {
            session_id: field("session_id"),
            title: field("title"),
        },
        (409, "already_started") => {
            StartAnswer::AlreadyStarted(body["session_id"].as_str().map(str::to_owned))
        }
        (409, "trust_changed") => StartAnswer::TrustChanged,
        (409, "hooks_need_trust") => {
            let mut commands = Vec::new();
            for (stage, label) in [
                ("on_create", "on create"),
                ("on_launch", "on launch"),
                ("on_destroy", "on destroy"),
            ] {
                let list = body["commands"][stage].as_array().into_iter().flatten();
                commands.extend(
                    list.filter_map(|c| c.as_str())
                        .map(|c| plain_line(&format!("{label}: {c}"))),
                );
            }
            let mcp_summaries: Vec<String> = body["mcp_summaries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str())
                .map(plain_line)
                .collect();
            if mcp_summaries.is_empty() && body["needs_mcp_trust"].as_bool() == Some(true) {
                commands.push("project MCP servers".to_owned());
            }
            StartAnswer::NeedsTrust {
                commands,
                mcp_summaries,
                fingerprint: body["review_fingerprint"].clone(),
            }
        }
        (400, "no_project") => StartAnswer::NoProject,
        (409, "profile_mismatch") => StartAnswer::Failed(ORIGIN_CHANGED.into()),
        (_, "stale" | "stale_suggestion") => {
            StartAnswer::Failed("That suggestion is no longer open. Reload with r.".into())
        }
        (422, "start_failed") => {
            let hint = field("hint");
            StartAnswer::Failed(plain_line(format!("{} {hint}", field("reason")).trim()))
        }
        _ => StartAnswer::Failed(plain_line(&field("message"))),
    }
}

/// The daemon and profile a list was read from. A mutation is bound to it, so
/// a replaced daemon or another profile never receives work meant for the list shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    daemon: Option<String>,
    profile: Option<String>,
}

enum Req {
    Load,
    Refresh {
        origin: Option<Origin>,
    },
    Dismiss {
        provider_id: String,
        id: String,
        dismissed: bool,
        /// Hide the item for good, not only until its next trigger.
        forever: bool,
        /// The occurrence the list showed, so the daemon can refuse a dismissal
        /// meant for content the provider already replaced.
        trigger: Option<String>,
        origin: Option<Origin>,
    },
    Prepare {
        provider_id: String,
        id: String,
        trigger: Option<String>,
        origin: Option<Origin>,
    },
    /// Starts the item with its preset; `review_fingerprint` approves the repo hooks it names.
    Start {
        provider_id: String,
        id: String,
        trigger: Option<String>,
        review_fingerprint: Option<serde_json::Value>,
        origin: Option<Origin>,
    },
    /// Starts the items with their presets in one daemon call, never approving hooks.
    StartBatch {
        items: Vec<ActionTarget>,
        origin: Option<Origin>,
    },
    /// Turns on `pre_trust_agent_folders` through the daemon's settings API.
    PreTrust {
        origin: Option<Origin>,
    },
    /// Sets the "Show in the sidebar" pref, which also shows the Home row.
    ShowOnHome {
        shown: bool,
        origin: Option<Origin>,
    },
    /// Turns auto start on or off for one kind of suggestion.
    AutoStart {
        provider_id: String,
        criterion: String,
        enabled: bool,
        origin: Option<Origin>,
    },
}

impl Req {
    fn origin(&self) -> Option<&Origin> {
        match self {
            Req::Dismiss { origin, .. }
            | Req::Prepare { origin, .. }
            | Req::Start { origin, .. }
            | Req::StartBatch { origin, .. }
            | Req::Refresh { origin }
            | Req::PreTrust { origin }
            | Req::ShowOnHome { origin, .. }
            | Req::AutoStart { origin, .. } => origin.as_ref(),
            _ => None,
        }
    }
}

const ORIGIN_CHANGED: &str =
    "The daemon or profile changed since this list loaded. Reload and try again.";

/// Why a request bound to `origin` must not go to `daemon`, which publishes `published`.
fn origin_error(origin: &Origin, daemon: &str, published: Option<&str>) -> Option<String> {
    let moved = origin.daemon.as_deref().is_some_and(|d| d != daemon);
    let switched = origin
        .profile
        .as_deref()
        .zip(published)
        .is_some_and(|(shown, now)| shown != now);
    (moved || switched).then(|| ORIGIN_CHANGED.to_string())
}

/// A refusal as status text; the daemon's `profile_mismatch` reads as [`ORIGIN_CHANGED`].
fn refusal(e: crate::daemon::DaemonClientError) -> String {
    match &e {
        crate::daemon::DaemonClientError::Status {
            code: Some(crate::daemon::ApiErrorCode::ProfileMismatch),
            ..
        } => ORIGIN_CHANGED.to_string(),
        _ => e.to_string(),
    }
}

enum Res {
    Snapshot(Result<Snapshot, String>),
    /// A dismiss or restore the daemon accepted, but the reload after it failed.
    DismissKept(String),
    Refreshed(Result<(), String>),
    Prepared(Result<Prepared, String>),
    Started(Result<StartAnswer, String>),
    /// The answer to each item of a batch start, in the order sent.
    StartedBatch(Result<Vec<(ItemKey, StartAnswer)>, String>),
    PreTrusted(Result<(), String>),
}

#[cfg(not(test))]
impl Res {
    fn error(&self) -> Option<&str> {
        match self {
            Res::Snapshot(Err(e))
            | Res::DismissKept(e)
            | Res::Refreshed(Err(e))
            | Res::Prepared(Err(e))
            | Res::Started(Err(e))
            | Res::StartedBatch(Err(e))
            | Res::PreTrusted(Err(e)) => Some(e),
            _ => None,
        }
    }
}

enum ResKind {
    Snapshot,
    Prepare,
    Start,
    StartBatch,
    Other,
}

fn failed(req: &Req, message: String) -> Res {
    match req {
        Req::Prepare { .. } => Res::Prepared(Err(message)),
        Req::Start { .. } => Res::Started(Err(message)),
        Req::StartBatch { .. } => Res::StartedBatch(Err(message)),
        Req::Refresh { .. } => Res::Refreshed(Err(message)),
        Req::PreTrust { .. } => Res::PreTrusted(Err(message)),
        Req::Load | Req::Dismiss { .. } | Req::ShowOnHome { .. } | Req::AutoStart { .. } => {
            Res::Snapshot(Err(message))
        }
    }
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[cfg(not(test))]
async fn load(client: &DaemonClient, daemon: &str) -> Result<Snapshot, String> {
    let mut snapshot = client.suggestions().await.map_err(text)?;
    snapshot.daemon = Some(daemon.to_owned());
    snapshot.pre_trust = client.settings().await.ok().and_then(|settings| {
        settings
            .get("session")?
            .get("pre_trust_agent_folders")?
            .as_bool()
    });
    Ok(snapshot)
}

/// Refuses a request bound to a daemon other than the one answering. The
/// suggestions API checks the profile itself (`expected_profile`); the
/// settings API does not, so `check_profile` reads it first.
#[cfg(not(test))]
async fn check_bound(
    client: &DaemonClient,
    daemon: &str,
    origin: Option<&Origin>,
    check_profile: bool,
) -> Result<(), String> {
    let Some(origin) = origin else { return Ok(()) };
    let published = match &origin.profile {
        Some(_) if check_profile => load(client, daemon).await?.profile,
        _ => None,
    };
    origin_error(origin, daemon, published.as_deref()).map_or(Ok(()), Err)
}

#[cfg(not(test))]
async fn run(req: &Req) -> Res {
    let located = match locate_daemon().await.map_err(text) {
        Ok(endpoint) => endpoint,
        Err(message) => return failed(req, message),
    };
    let daemon = located.base_url.clone();
    let client = match located.daemon_client().map_err(text) {
        Ok(client) => client,
        Err(message) => return failed(req, message),
    };
    let pre_trust = matches!(req, Req::PreTrust { .. });
    if let Err(message) = check_bound(&client, &daemon, req.origin(), pre_trust).await {
        return failed(req, message);
    }
    let expected = req.origin().and_then(|o| o.profile.as_deref());
    match req {
        Req::Load => Res::Snapshot(load(&client, &daemon).await),
        Req::Refresh { .. } => {
            Res::Refreshed(client.refresh_suggestions(expected).await.map_err(refusal))
        }
        Req::PreTrust { .. } => Res::PreTrusted(
            client
                .patch_settings(
                    &serde_json::json!({ "session": { "pre_trust_agent_folders": true } }),
                )
                .await
                .map_err(|e| format!("Couldn't turn on pre-trust: {e}")),
        ),
        Req::ShowOnHome { shown, .. } => {
            match client
                .set_suggestion_prefs(
                    &serde_json::json!({ "expected_profile": expected, "sidebar": shown }),
                )
                .await
            {
                Ok(()) => Res::Snapshot(load(&client, &daemon).await),
                Err(e) => {
                    Res::Snapshot(Err(format!("Couldn't change the Home row: {}", refusal(e))))
                }
            }
        }
        Req::AutoStart {
            provider_id,
            criterion,
            enabled,
            ..
        } => {
            let body = serde_json::json!({
                "expected_profile": expected,
                "provider_id": provider_id,
                "criterion": criterion,
                "enabled": enabled,
            });
            match client.set_suggestion_auto_start(&body).await {
                Ok(()) => Res::Snapshot(load(&client, &daemon).await),
                Err(e) => Res::Snapshot(Err(format!("Couldn't change auto start: {}", refusal(e)))),
            }
        }
        Req::Dismiss {
            provider_id,
            id,
            dismissed,
            forever,
            trigger,
            ..
        } => {
            let scope = if *forever {
                DismissScope::Item
            } else {
                DismissScope::Trigger
            };
            match client
                .set_suggestion_dismissed(
                    expected,
                    provider_id,
                    id,
                    *dismissed,
                    scope,
                    trigger.as_deref(),
                )
                .await
            {
                Ok(()) => match load(&client, &daemon).await {
                    Ok(snapshot) => Res::Snapshot(Ok(snapshot)),
                    Err(e) => Res::DismissKept(e),
                },
                Err(e) => Res::Snapshot(Err(refusal(e))),
            }
        }
        Req::StartBatch { items, .. } => {
            let body = serde_json::json!({
                "expected_profile": expected,
                "items": items
                    .iter()
                    .map(ActionTarget::body)
                    .collect::<Vec<_>>(),
            });
            Res::StartedBatch(
                client
                    .start_suggestions(&body, items.len())
                    .await
                    .map(|answers| {
                        answers
                            .into_iter()
                            .map(|a| ((a.provider_id, a.id), start_answer(a.status, &a.body)))
                            .collect()
                    })
                    .map_err(refusal),
            )
        }
        Req::Start {
            provider_id,
            id,
            trigger,
            review_fingerprint,
            ..
        } => {
            let mut body = serde_json::json!({
                "expected_profile": expected,
                "provider_id": provider_id,
                "id": id,
            });
            if let Some(trigger) = trigger {
                body["trigger"] = trigger.clone().into();
            }
            if let Some(fingerprint) = review_fingerprint {
                body["approve_hooks"] = true.into();
                body["review_fingerprint"] = fingerprint.clone();
            }
            Res::Started(
                client
                    .start_suggestion(&body)
                    .await
                    .map(|(status, body)| start_answer(status, &body))
                    .map_err(refusal),
            )
        }
        Req::Prepare {
            provider_id,
            id,
            trigger,
            ..
        } => Res::Prepared(
            client
                .prepare_suggestion(expected, provider_id, id, trigger.as_deref())
                .await
                .map_err(refusal),
        ),
    }
}

#[cfg(not(test))]
fn spawn_worker() -> Worker<Req, Res> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Worker::spawn("aoe-suggestions", move |req| {
        let res = match &runtime {
            Ok(runtime) => runtime.block_on(run(&req)),
            Err(e) => failed(&req, e.to_string()),
        };
        if let Some(error) = res.error() {
            tracing::warn!(target: "tui.suggestions", error = %error, "suggestions request failed");
        }
        res
    })
}

/// The empty pane's setup advice for the plugin providers' `enabled` flags.
/// `offered` says whether the dashboard shows Set up suggestions, which it
/// does only while a featured plugin offers them.
fn setup_lines(enabled: &[bool], offered: bool) -> Option<&'static [&'static str]> {
    if enabled.contains(&true) {
        None
    } else if !enabled.is_empty() {
        Some(&[
            "Your suggestion sources are off. Turn one on in the web",
            "dashboard under Settings › Suggestions.",
        ])
    } else if offered {
        Some(&[
            "Nothing suggested yet. In any session, ask the agent:",
            "",
            "  Suggest the next sessions worth starting here. Use the",
            "  suggest_session tool, or run: aoe suggest \"<title>\" --prompt \"<prompt>\"",
            "",
            "Suggestions stay until you start or dismiss them. For GitHub issues and",
            "PRs too, use Set up suggestions on the web dashboard's homepage, or run:",
            "",
            "  aoe plugin install gh:agent-of-empires/plugin-github",
            "",
            "then turn it on in the web dashboard under Settings › Suggestions.",
        ])
    } else {
        Some(&[
            "Nothing suggested yet. In any session, ask the agent:",
            "",
            "  Suggest the next sessions worth starting here. Use the",
            "  suggest_session tool, or run: aoe suggest \"<title>\" --prompt \"<prompt>\"",
            "",
            "Suggestions stay until you start or dismiss them. For GitHub issues and",
            "PRs too, run:",
            "",
            "  aoe plugin install gh:agent-of-empires/plugin-github",
            "",
            "then turn it on in the web dashboard under Settings › Suggestions.",
        ])
    }
}

/// Provider text is untrusted: drop control characters (escape sequences) and
/// bidi overrides, keeping newlines and tabs. A carriage return is dropped, so
/// CRLF text keeps its line breaks.
fn plain(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r')
        .map(|c| {
            let hostile = (c.is_control() && c != '\n' && c != '\t')
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if hostile {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

/// `plain` for text shown on a single line: line breaks cannot start a second
/// one, and a tab becomes a space.
pub(crate) fn plain_line(s: &str) -> String {
    plain(s).replace('\n', "\u{fffd}").replace('\t', " ")
}

/// Resolves a prepared suggestion into a dialog `Start`. A prepare response
/// without a project (none mapped, or several) leaves the path for the user.
fn start_for(snapshot: Option<&Snapshot>, target: &ActionTarget, prepared: Prepared) -> Start {
    let key = &target.key;
    let item = snapshot
        .iter()
        .flat_map(|s| &s.items)
        .find(|i| i.provider_id == key.0 && i.id == key.1);
    let provider = snapshot
        .iter()
        .flat_map(|s| &s.providers)
        .find(|p| p.id == key.0)
        .map_or(key.0.as_str(), |p| p.name.as_str());
    // The dialog is where the user confirms this text, so it is sanitised
    // here, once, and what they see is what is sent.
    Start {
        provider: plain_line(provider),
        source_ref: item.map(|i| plain_line(&i.source_ref)).unwrap_or_default(),
        reason: item.map(|i| plain_line(&i.reason)).unwrap_or_default(),
        source_text: item
            .filter(|i| !i.preview.trim().is_empty())
            .map(|i| plain(&i.preview)),
        path: prepared.project.map(|p| p.path),
        extra_paths: prepared
            .extra_projects
            .into_iter()
            .map(|p| p.path)
            .collect(),
        title: plain_line(&prepared.title),
        initial_prompt: plain(&prepared.initial_prompt),
        tool: prepared.customized.then_some(prepared.tool),
        preset: Preset {
            structured: prepared.view.as_deref().map(|v| v == "structured"),
            worktree: prepared.worktree,
            sandbox: prepared.sandbox,
            yolo: prepared.yolo,
        },
        suggestion_trigger: target.trigger.clone(),
        suggestion: Some(crate::session::SuggestionOrigin {
            provider_id: key.0.clone(),
            id: key.1.clone(),
            profile: target.trigger.as_ref().and_then(|_| {
                target
                    .origin
                    .as_ref()
                    .and_then(|origin| origin.profile.clone())
            }),
            source_url: None,
        }),
    }
}

/// The note for a daemon that refuses mutations.
pub(super) fn block_note(block: MutationBlock) -> &'static str {
    match block {
        MutationBlock::ReadOnly => "Read-only daemon: you can browse, not start or dismiss.",
        MutationBlock::Offline => {
            "Disconnected. Suggestions show from the last fetch; reconnect to start one."
        }
    }
}

const STALE_NOTE: &str = "No longer open at the source. Dismiss it, or wait for the next refresh.";

/// A provider's status for the divider: when it last updated, and whether
/// its last refresh failed.
fn provider_status(provider: &Provider, any_items: bool) -> String {
    let name = &provider.name;
    if provider.error.is_some() {
        let ago = provider.updated_at.map_or_else(String::new, |at| {
            format!(
                " · updated {}",
                ago_label(crate::time::Timestamp::now().as_unix_secs() - at)
            )
        });
        format!("{name} · couldn't refresh{ago}")
    } else if provider.refreshing {
        format!("⠙ {name} · refreshing…")
    } else if provider.updated_at.is_none() {
        format!("{name} · waiting for first results")
    } else if !any_items {
        format!("{name} · nothing new")
    } else {
        let ago = provider.updated_at.map_or_else(String::new, |at| {
            format!(
                " {}",
                ago_label(crate::time::Timestamp::now().as_unix_secs() - at)
            )
        });
        format!("{name} · updated{ago}")
    }
}

/// `units` joined by `gap` into rows of `width`, never splitting a unit.
fn word_rows(units: &[String], gap: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for unit in units {
        match rows.last_mut() {
            Some(row) if rendered_width(row) + gap.len() + rendered_width(unit) <= width => {
                row.push_str(gap);
                row.push_str(unit);
            }
            _ => rows.push(unit.clone()),
        }
    }
    rows
}

/// Key hints in rows of `width`, never splitting a key from its label.
fn key_rows(units: &[String], width: usize) -> Vec<String> {
    word_rows(units, "   ", width)
}

/// "just now", "5 min ago", "3h ago", "2d ago".
fn ago_label(secs: i64) -> String {
    match secs.max(0) / 60 {
        0 => "just now".to_string(),
        m if m < 60 => format!("{m} min ago"),
        m if m < 60 * 24 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / 60 / 24),
    }
}

/// `initial_prompt_error_code` values from the daemon.
const FOLDER_NOT_TRUSTED: &str = "agent_folder_not_trusted";
/// The trust dialog with pre-trust in effect: a new Session would ask again, so it
/// is never retried.
const FOLDER_TRUST_REFUSED: &str = "agent_folder_trust_refused";
const BYPASS_NOT_ACCEPTED: &str = "agent_bypass_not_accepted";

/// How long a dismissed row stays listed so `z` can undo it.
const UNDO_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) enum SuggestionsAction {
    Continue,
    /// Esc: the keys go back to Home's list.
    Unfocus,
    /// Jump to the Session an item was started as.
    OpenSession(String),
    /// Ask before turning on `pre_trust_agent_folders`.
    TurnOnPreTrust,
    /// Trash the item's Session, whose prompt was blocked, then start it again.
    TryAgain(ActionTarget, String),
    /// Ask before turning on auto start for a kind; `yolo` says its preset is never auto started.
    ConfirmAutoStart {
        provider_id: String,
        criterion: String,
        yolo: bool,
    },
}

type ItemKey = (String, String);

/// The member and occurrence displayed when an action was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActionTarget {
    pub(super) key: ItemKey,
    pub(super) trigger: Option<String>,
    pub(super) origin: Option<Origin>,
}

impl ActionTarget {
    #[cfg(not(test))]
    fn body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({ "provider_id": self.key.0, "id": self.key.1 });
        if let Some(trigger) = &self.trigger {
            body["trigger"] = trigger.clone().into();
        }
        body
    }
}

/// Expansion is local to this exact set of members, never persisted against an anchor.
type GroupKey = (String, Vec<String>);

struct DisplayGroup {
    key: GroupKey,
    anchor: ItemKey,
    members: Vec<ItemKey>,
}

fn display_groups(store: &SuggestionsFeed, listed: &[ItemKey]) -> Vec<DisplayGroup> {
    let listed: HashSet<ItemKey> = listed.iter().cloned().collect();
    let mut groups = Vec::new();
    for provider in store
        .snapshot
        .iter()
        .flat_map(|s| &s.providers)
        .filter(|p| p.enabled)
    {
        for group in provider.groups.iter().flatten() {
            let member_key = |id: &String| (provider.id.clone(), id.clone());
            let members: Vec<_> = group
                .member_ids
                .iter()
                .map(&member_key)
                .filter(|key| listed.contains(key))
                .collect();
            if members.len() < 2 {
                continue;
            }
            let Some(anchor) = group
                .anchor_order
                .iter()
                .map(&member_key)
                .find(|key| members.contains(key))
            else {
                continue;
            };
            let mut ids = group.member_ids.clone();
            ids.sort_unstable();
            groups.push(DisplayGroup {
                key: (provider.id.clone(), ids),
                anchor,
                members,
            });
        }
    }
    groups
}

#[derive(Clone)]
struct GroupRow {
    key: GroupKey,
    anchor: ItemKey,
    count: usize,
}

pub(super) struct SuggestionsView {
    /// Listed items in display order (core interleaves providers), rebuilt
    /// when the store's snapshot or the dismissed filter changes.
    order: Vec<ItemKey>,
    group_rows: HashMap<ItemKey, GroupRow>,
    expanded: HashSet<GroupKey>,
    order_origin: Option<Origin>,
    pub(super) error: Option<String>,
    pub(super) notice: Option<String>,
    /// The resolved prefill, for the caller to open the dialog with.
    prepared: Option<Start>,
    selected: usize,
    detail_scroll: u16,
    /// The list and detail rects from the last render, so the wheel can tell
    /// which one the pointer is over. Interior-mutable: the render borrows the
    /// view immutably.
    list_area: Cell<Rect>,
    detail_area: Cell<Rect>,
    /// The detail's maximum scroll offset from the last render, so a wheel step
    /// stops at its end.
    detail_scroll_max: Cell<u16>,
    show_dismissed: bool,
    /// The `?` key list replaces the list and detail.
    help: bool,
    /// The item a `prepare` is in flight for.
    preparing: Option<ItemKey>,
    /// The in-flight `prepare` is for "Start another", which does not claim the link.
    prepare_another: bool,
    /// Strict mode keys follow Home's rule: a bare letter moves to Shift, Shift to Ctrl.
    pub(super) strict: bool,
    /// `pre_trust_agent_folders` is on, so a Session blocked on folder trust can start again.
    pub(super) pretrusted: bool,
    /// Another Try again waits for its Trash, so none can start now.
    pub(super) retry_pending: bool,
    /// Items marked with Space; Enter starts them all.
    marked: Vec<ActionTarget>,
    /// The item the first `X` asked to dismiss for good, the origin it was
    /// listed under, and when; Enter on the same item within
    /// [`FOREVER_ARM_TTL`] confirms. Enter cannot come from key repeat.
    forever_pending: Option<(ActionTarget, Instant)>,
}

impl SuggestionsView {
    pub(super) fn new(store: &SuggestionsFeed) -> Self {
        let mut view = Self::empty();
        view.reorder(store, None);
        view
    }

    fn empty() -> Self {
        Self {
            order: Vec::new(),
            group_rows: HashMap::new(),
            expanded: HashSet::new(),
            order_origin: None,
            error: None,
            notice: None,
            prepared: None,
            selected: 0,
            detail_scroll: 0,
            list_area: Cell::new(Rect::default()),
            detail_area: Cell::new(Rect::default()),
            detail_scroll_max: Cell::new(0),
            show_dismissed: false,
            help: false,
            preparing: None,
            prepare_another: false,
            strict: false,
            pretrusted: false,
            retry_pending: false,
            marked: Vec::new(),
            forever_pending: None,
        }
    }

    /// Shows a start the daemon answered with a failure on its row; Enter tries again.
    pub(super) fn set_failed(
        &mut self,
        store: &mut SuggestionsFeed,
        key: ItemKey,
        message: String,
    ) {
        self.notice = None;
        store.failed = Some((key, message));
    }

    /// Takes an armed permanent dismissal with the notice that asks for its
    /// Enter, so a key that ends the ask cannot leave the ask's text behind.
    fn take_forever_pending(&mut self) -> Option<(ActionTarget, Instant)> {
        let pending = self.forever_pending.take();
        if pending.is_some() {
            self.notice = None;
        }
        pending
    }

    /// Ends an ask the user left open, for when the list loses the keys.
    pub(super) fn clear_forever_pending(&mut self) {
        self.take_forever_pending();
    }

    pub(super) fn set_notice(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
    }

    pub(super) fn set_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }

    /// Clears what the previous request left on screen.
    fn begin(&mut self) {
        self.error = None;
        self.notice = None;
        self.prepared = None;
    }

    fn item_at<'a>(&self, store: &'a SuggestionsFeed, index: usize) -> Option<&'a Item> {
        let key = self.order.get(index)?;
        store.item(key)
    }

    pub(super) fn selected_key(&self) -> Option<ItemKey> {
        self.order.get(self.selected).cloned()
    }

    /// The group an item sits under; empty when it names no repo and resolved to no Project.
    fn group_key<'a>(&self, store: &'a SuggestionsFeed, index: usize) -> &'a str {
        let item = self
            .order
            .get(index)
            .and_then(|key| self.group_rows.get(key))
            .and_then(|row| store.item(&row.anchor))
            .or_else(|| self.item_at(store, index));
        item.and_then(item_group).map_or("", |(key, _)| key)
    }

    /// Headings show only once some item has a group.
    fn has_groups(&self, store: &SuggestionsFeed) -> bool {
        (0..self.order.len()).any(|i| !self.group_key(store, i).is_empty())
    }

    /// Rebuilds `order`, grouped by repo in first-seen order with ungrouped
    /// last (snapshot order holds within a group), keeping the selection on
    /// `key` when it is still listed.
    fn reorder(&mut self, store: &SuggestionsFeed, key: Option<ItemKey>) {
        let listed: Vec<_> = store
            .snapshot
            .iter()
            .flat_map(|s| &s.items)
            .filter(|i| store.is_listed(i, self.show_dismissed))
            .map(|i| (i.provider_id.clone(), i.id.clone()))
            .collect();
        let groups = display_groups(store, &listed);
        if self.order_origin != store.origin() {
            self.expanded.clear();
            self.order_origin = store.origin();
        }
        self.expanded
            .retain(|key| groups.iter().any(|g| &g.key == key));
        // A rank change must not silently retarget the selected member.
        if let Some(selected) = &key {
            if let Some(group) = groups
                .iter()
                .find(|g| &g.anchor != selected && g.members.contains(selected))
            {
                self.expanded.insert(group.key.clone());
            }
        }
        let mut membership = HashMap::new();
        self.group_rows.clear();
        for (index, group) in groups.iter().enumerate() {
            for member in &group.members {
                membership.insert(member.clone(), index);
            }
        }
        let mut emitted = HashSet::new();
        self.order.clear();
        for member in listed {
            let Some(&group_index) = membership.get(&member) else {
                self.order.push(member);
                continue;
            };
            if !emitted.insert(group_index) {
                continue;
            }
            let group = &groups[group_index];
            let row = GroupRow {
                key: group.key.clone(),
                anchor: group.anchor.clone(),
                count: group.members.len(),
            };
            self.order.push(group.anchor.clone());
            self.group_rows.insert(group.anchor.clone(), row.clone());
            if self.expanded.contains(&group.key) {
                for member in group
                    .members
                    .iter()
                    .filter(|member| *member != &group.anchor)
                {
                    self.order.push(member.clone());
                    self.group_rows.insert(member.clone(), row.clone());
                }
            }
        }
        // Assign the whole card to its anchor's heading, after flattening by
        // snapshot rank. A cross-repo member must not split that heading.
        let mut headings = Vec::new();
        let mut ranked = Vec::with_capacity(self.order.len());
        for member in std::mem::take(&mut self.order) {
            let anchor = self
                .group_rows
                .get(&member)
                .map_or(&member, |row| &row.anchor);
            let heading = store.item(anchor).and_then(item_group).map(|(key, _)| key);
            let rank = if let Some(heading) = heading {
                if let Some(rank) = headings.iter().position(|h| *h == heading) {
                    rank
                } else {
                    headings.push(heading);
                    headings.len() - 1
                }
            } else {
                usize::MAX
            };
            ranked.push((rank, member));
        }
        ranked.sort_by_key(|(rank, _)| *rank);
        self.order = ranked.into_iter().map(|(_, member)| member).collect();
        let kept = key.and_then(|key| self.order.iter().position(|k| *k == key));
        self.selected =
            kept.unwrap_or_else(|| self.selected.min(self.order.len().saturating_sub(1)));
        // Keep the batch intent until Enter, even if every mark became invalid.
        // Otherwise Enter would fall through to starting the selected item.
        if self
            .marked
            .iter()
            .any(|target| !self.order.contains(&target.key) || store.target(&target.key) != *target)
        {
            self.notice = Some("Hidden or changed marked suggestions will not start.".into());
        }
    }

    fn expand_group(&mut self, store: &SuggestionsFeed, expanded: Option<bool>) {
        let Some(key) = self.selected_key() else {
            return;
        };
        let Some(row) = self.group_rows.get(&key) else {
            return;
        };
        let expanded = expanded.unwrap_or_else(|| !self.expanded.contains(&row.key));
        let anchor = row.anchor.clone();
        if expanded {
            self.expanded.insert(row.key.clone());
            self.reorder(store, Some(key));
        } else {
            self.expanded.remove(&row.key);
            self.reorder(store, Some(anchor));
        }
        self.detail_scroll = 0;
    }

    fn sync(&mut self, store: &SuggestionsFeed) {
        self.reorder(store, self.selected_key());
    }

    fn select(&mut self, index: usize) {
        self.selected = index.min(self.order.len().saturating_sub(1));
        self.detail_scroll = 0;
    }

    /// Routes a wheel tick with the pointer at `(col, row)`: the detail scrolls
    /// under it, and anywhere else in the pane moves the selection, like Home's
    /// list. At the detail's ends the tick carries on into the selection.
    pub(super) fn handle_wheel(&mut self, down: bool, col: u16, row: u16) -> bool {
        const STEP: u16 = 3;
        if self.help {
            return false;
        }
        let pos = Position::from((col, row));
        if self.detail_area.get().contains(pos) {
            let max = self.detail_scroll_max.get();
            // Paging can leave the offset past the current limit; normalise it so a
            // downward tick never moves the text up.
            let from = self.detail_scroll.min(max);
            let target = if down {
                from.saturating_add(STEP).min(max)
            } else {
                from.saturating_sub(STEP)
            };
            if target != self.detail_scroll {
                self.detail_scroll = target;
                return true;
            }
        }
        if self.order.is_empty() {
            return false;
        }
        let next = if down {
            (self.selected + 1).min(self.order.len() - 1)
        } else {
            self.selected.saturating_sub(1)
        };
        if next == self.selected {
            return false;
        }
        self.select(next);
        true
    }

    /// `block` says why the daemon refuses mutations, or `None` when it allows them.
    /// `now` keeps a held key from confirming its own confirmation press.
    pub(super) fn handle_key(
        &mut self,
        key: KeyEvent,
        block: Option<MutationBlock>,
        store: &mut SuggestionsFeed,
        now: Instant,
    ) -> SuggestionsAction {
        let mutations_allowed = block.is_none();
        if self.help {
            self.help = false;
            return SuggestionsAction::Continue;
        }
        // Any key but the confirming Enter cancels a permanent dismissal in waiting,
        // including one this mode does not bind.
        let forever_pending = self.take_forever_pending();
        let Some(code) = self.unstrict(key) else {
            return SuggestionsAction::Continue;
        };
        // The second step of a permanent dismissal: Enter, which key repeat cannot
        // produce, on the item the `X` was pressed on and while its ask still holds.
        // Enter never falls through to Start while an ask is open.
        if code == KeyCode::Enter && self.marked.is_empty() && forever_pending.is_some() {
            if let Some(block) = block {
                self.error = Some(block_note(block).to_string());
                return SuggestionsAction::Continue;
            }
            let confirmed = forever_pending.as_ref().is_some_and(|(pending, armed)| {
                now.saturating_duration_since(*armed) < FOREVER_ARM_TTL
                    && self.selected_key().as_ref() == Some(&pending.key)
                    && store.target(&pending.key) == *pending
            });
            if confirmed {
                if let Some(item) = self.item_at(store, self.selected) {
                    let key = (item.provider_id.clone(), item.id.clone());
                    self.begin();
                    store.dismiss(&key, true, true);
                }
            } else {
                self.notice = Some("Dismissing for good was not confirmed. Press X again.".into());
            }
            return SuggestionsAction::Continue;
        }
        match code {
            KeyCode::Char('?') => self.help = true,
            KeyCode::Esc | KeyCode::Char('q') => return SuggestionsAction::Unfocus,
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select(self.selected + 1),
            KeyCode::Right => self.expand_group(store, Some(true)),
            KeyCode::Left => self.expand_group(store, Some(false)),
            KeyCode::Tab => self.expand_group(store, None),
            KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(8),
            KeyCode::PageDown => self.detail_scroll = self.detail_scroll.saturating_add(8),
            KeyCode::Char('d') => {
                let key = self.selected_key();
                self.show_dismissed = !self.show_dismissed;
                self.reorder(store, key);
            }
            KeyCode::Char('r') => {
                self.begin();
                if mutations_allowed {
                    store.refresh();
                }
                store.reload();
            }
            KeyCode::Char('h') => match block {
                Some(block) => self.error = Some(block_note(block).to_string()),
                None if store.snapshot.is_some() => {
                    let shown = !store.shown_on_home();
                    self.begin();
                    self.notice = Some(
                        if shown {
                            "Showing the Suggested row on Home…"
                        } else {
                            "Hiding the Suggested row from Home…"
                        }
                        .into(),
                    );
                    store.show_on_home(shown);
                }
                None => {}
            },
            KeyCode::Char('t') => {
                let untrusted = self.item_at(store, self.selected).is_some_and(|i| {
                    store
                        .blocked_prompt(i)
                        .is_some_and(|(_, code)| code.as_deref() == Some(FOLDER_NOT_TRUSTED))
                });
                if untrusted && !self.pretrusted {
                    match block {
                        Some(block) => self.error = Some(block_note(block).to_string()),
                        None => return SuggestionsAction::TurnOnPreTrust,
                    }
                }
            }
            KeyCode::Char('z') if mutations_allowed => {
                if let Some(item) = self.item_at(store, self.selected) {
                    let (key, dismissed) =
                        ((item.provider_id.clone(), item.id.clone()), !item.dismissed);
                    self.begin();
                    store.dismiss(&key, dismissed, false);
                }
            }
            KeyCode::Char('z') => {
                self.error = block.map(|b| block_note(b).to_string());
            }
            KeyCode::Char('X') if mutations_allowed => {
                if let Some(item) = self.item_at(store, self.selected) {
                    let key = (item.provider_id.clone(), item.id.clone());
                    let permanent = item.dismissal == Some(DismissScope::Item);
                    let target = store.target(&key);
                    self.begin();
                    if permanent {
                        self.notice = Some(format!(
                            "Dismissed for good already; {} restores it.",
                            self.key_label('z')
                        ));
                    } else if !self.marked.is_empty() {
                        self.notice =
                            Some("Enter starts the marked items; unmark them first.".into());
                    } else {
                        // A held key repeats ordinary presses, so the ask waits for
                        // Enter rather than for a second press of this key.
                        self.forever_pending = Some((target, now));
                        self.notice = Some(format!(
                            "Press Enter to dismiss {}/{} for good.",
                            key.0, key.1
                        ));
                    }
                }
            }
            KeyCode::Char('X') => {
                self.error = block.map(|b| block_note(b).to_string());
            }
            KeyCode::Char(' ') => {
                if let Some(block) = block {
                    self.error = Some(block_note(block).to_string());
                    return SuggestionsAction::Continue;
                }
                let Some(key) = self.selected_key() else {
                    return SuggestionsAction::Continue;
                };
                if !self
                    .item_at(store, self.selected)
                    .is_some_and(item_startable)
                {
                    self.notice =
                        Some("Only an open suggestion that is not started can be marked.".into());
                } else if let Some(at) = self.marked.iter().position(|k| k.key == key) {
                    self.marked.remove(at);
                } else {
                    self.marked.push(store.target(&key));
                }
                self.begin();
                self.notice = (!self.marked.is_empty())
                    .then(|| format!("{} marked. Enter starts them.", self.marked.len()));
            }
            KeyCode::Char('a') => {
                if let Some(block) = block {
                    self.error = Some(block_note(block).to_string());
                    return SuggestionsAction::Continue;
                }
                let Some(item) = self.item_at(store, self.selected) else {
                    return SuggestionsAction::Continue;
                };
                let (provider_id, criterion) = (item.provider_id.clone(), item.criterion.clone());
                match store.auto_start_on(&provider_id, &criterion) {
                    None => {
                        self.notice = Some("This kind has no auto start setting.".into());
                    }
                    Some(true) => {
                        self.begin();
                        self.notice = Some("Turning auto start off…".into());
                        store.set_auto_start(provider_id, criterion, false);
                    }
                    Some(false) => {
                        return SuggestionsAction::ConfirmAutoStart {
                            yolo: item.start.as_ref().is_some_and(|s| s.yolo),
                            provider_id,
                            criterion,
                        };
                    }
                }
            }
            KeyCode::Enter if !self.marked.is_empty() => {
                if let Some(block) = block {
                    self.error = Some(block_note(block).to_string());
                    return SuggestionsAction::Continue;
                }
                if store.batch.is_some() {
                    self.notice = Some("A batch is still starting. Your marks are kept.".into());
                    return SuggestionsAction::Continue;
                }
                let keys: Vec<ActionTarget> = std::mem::take(&mut self.marked)
                    .into_iter()
                    .filter(|target| {
                        self.order.contains(&target.key)
                            && store.target(&target.key) == *target
                            && store.item(&target.key).is_some_and(item_startable)
                    })
                    .collect();
                self.begin();
                if keys.is_empty() {
                    self.notice = Some("The marked suggestions can no longer start.".into());
                } else {
                    self.notice = Some(format!("Starting {}…", keys.len()));
                    store.start_batch(keys);
                }
            }
            KeyCode::Enter | KeyCode::Char('e' | 'N') => {
                let review = code != KeyCode::Enter;
                let another = code == KeyCode::Char('N');
                let Some(key) = self.selected_key() else {
                    return SuggestionsAction::Continue;
                };
                let Some(item) = self.item_at(store, self.selected) else {
                    self.notice = Some("Suggestions changed. Reload and try again.".into());
                    return SuggestionsAction::Continue;
                };
                if let Some(started) = item.started_session.as_ref().filter(|_| !another) {
                    if self.retries(store, item, block) {
                        return SuggestionsAction::TryAgain(store.target(&key), started.id.clone());
                    }
                    return SuggestionsAction::OpenSession(started.id.clone());
                }
                if let Some(block) = block {
                    self.error = Some(block_note(block).to_string());
                    return SuggestionsAction::Continue;
                }
                if item.stale {
                    self.notice = Some(STALE_NOTE.to_string());
                    return SuggestionsAction::Continue;
                }
                if !review {
                    self.begin();
                    self.notice = Some("Starting…".into());
                    store.start(key);
                    return SuggestionsAction::Continue;
                }
                self.prepare(key, another, store);
            }
            _ => {}
        }
        SuggestionsAction::Continue
    }

    /// The non-strict key a key press stands for, or `None` for a bare letter
    /// strict mode reserves. Navigation keys and `q` do not move.
    fn unstrict(&self, key: KeyEvent) -> Option<KeyCode> {
        if !self.strict {
            return Some(key.code);
        }
        match key.code {
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(KeyCode::Char('N'))
            }
            KeyCode::Char(c @ ('E' | 'D' | 'H' | 'R' | 'T' | 'Z' | 'A')) => {
                Some(KeyCode::Char(c.to_ascii_lowercase()))
            }
            // `Ctrl+X` dismisses the update bar, and a terminal on the legacy
            // encoding sends the same byte for `Ctrl+Shift+X`, so dismiss forever
            // takes `Ctrl+F` instead.
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(KeyCode::Char('X'))
            }
            KeyCode::Char('x' | 'X' | 'f' | 'F') => None,
            KeyCode::Char('e' | 'd' | 'h' | 'r' | 't' | 'z' | 'a' | 'N') => None,
            code => Some(code),
        }
    }

    /// How a key reads in the current mode: `z` shows as `Z`, `N` and `X` as
    /// `Ctrl+N` and `Ctrl+F` in strict mode.
    fn key_label(&self, c: char) -> String {
        match (self.strict, c) {
            (false, c) => c.to_string(),
            (true, 'N') => "Ctrl+N".to_string(),
            (true, 'X') => "Ctrl+F".to_string(),
            (true, c) => c.to_ascii_uppercase().to_string(),
        }
    }

    /// Asks for `key`'s prefill; the dialog opens when it arrives.
    pub(super) fn prepare(&mut self, key: ItemKey, another: bool, store: &mut SuggestionsFeed) {
        self.prepare_target(store.target(&key), another, store);
    }

    pub(super) fn prepare_target(
        &mut self,
        target: ActionTarget,
        another: bool,
        store: &mut SuggestionsFeed,
    ) {
        self.begin();
        store.failed = None;
        self.preparing = Some(target.key.clone());
        self.prepare_another = another;
        if another {
            crate::tui::telemetry::report_feature_use(
                crate::telemetry::feature_use::FeatureUse::SuggestStartAnother,
            );
        }
        store.prepare(target);
    }

    /// The prefill a prepare resolved, for the caller to open the dialog with.
    pub(super) fn take_prepared(&mut self) -> Option<Start> {
        self.prepared.take()
    }

    /// Takes what a store poll holds for this view. True when state changed.
    pub(super) fn apply(&mut self, store: &mut SuggestionsFeed, polled: &mut FeedPoll) -> bool {
        let mut changed = false;
        if polled.changed {
            self.sync(store);
            if let Some(on) = store.daemon_pre_trust() {
                self.pretrusted = on;
            }
            changed = true;
        }
        if polled.refreshed {
            self.notice = Some("Refresh requested.".into());
            changed = true;
        }
        if polled.pretrusted {
            self.pretrusted = true;
            self.notice =
                Some("Pre-trust is on: new Sessions start with their folder trusted.".into());
            changed = true;
        }
        if let Some(error) = polled.error.take() {
            self.notice = None;
            match self.preparing.take() {
                Some(key) if polled.prepare_failed.as_ref() == Some(&key) => {
                    store.failed = Some((key, error));
                }
                Some(key) => {
                    self.preparing = Some(key);
                    self.error = Some(error);
                }
                None => self.error = Some(error),
            }
            changed = true;
        }
        // Only the row still preparing opens, in the mode its own key asked for.
        if matches!(&polled.start, Some((key, _)) if self.preparing.as_ref() == Some(key)) {
            if let Some((_, mut start)) = polled.start.take() {
                self.preparing = None;
                if self.prepare_another {
                    start.suggestion = None;
                    start.suggestion_trigger = None;
                }
                self.prepared = Some(start);
                changed = true;
            }
        }
        changed
    }

    /// Whether Enter on `item` trashes its blocked Session and starts it again:
    /// a one-click start still open at the source, blocked on folder trust,
    /// with pre-trust on, no other retry waiting, and a daemon that accepts the Trash.
    fn retries(&self, store: &SuggestionsFeed, item: &Item, block: Option<MutationBlock>) -> bool {
        block.is_none()
            && self.pretrusted
            && !self.retry_pending
            && !item.stale
            && item
                .started_session
                .as_ref()
                .is_some_and(Started::one_click)
            && store
                .blocked_prompt(item)
                .is_some_and(|(_, code)| code.as_deref() == Some(FOLDER_NOT_TRUSTED))
    }

    /// The keys that apply to the selected row; `?` lists them all.
    fn row_keys(&self, store: &SuggestionsFeed, block: Option<MutationBlock>) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(item) = self.item_at(store, self.selected) {
            let key = (item.provider_id.clone(), item.id.clone());
            if let Some(row) = self.group_rows.get(&key) {
                keys.push(
                    if self.expanded.contains(&row.key) {
                        "← collapse"
                    } else {
                        "→ expand"
                    }
                    .into(),
                );
            }
            if item.started_session.is_some() {
                let retry = self.retries(store, item, block);
                keys.push(if retry { "↵ try again" } else { "↵ open" }.to_string());
            } else if block.is_none() && !item.stale {
                let retry = store.failed.as_ref().is_some_and(|(k, _)| *k == key);
                keys.push(match (retry, self.marked.len()) {
                    (_, n) if n > 0 => format!("↵ start {n} marked"),
                    (true, _) => "↵ try again".to_string(),
                    _ => "↵ start".to_string(),
                });
                keys.push(format!("{} change first", self.key_label('e')));
            }
            if block.is_none()
                && store
                    .auto_start_on(&item.provider_id, &item.criterion)
                    .is_some()
            {
                keys.push(format!("{} auto start", self.key_label('a')));
            }
            if block.is_none() {
                if !item.stale {
                    keys.push(format!("{} another", self.key_label('N')));
                }
                let verb = if item.dismissed { "restore" } else { "dismiss" };
                keys.push(format!("{} {verb}", self.key_label('z')));
                if item.dismissal != Some(DismissScope::Item) {
                    keys.push(format!("{} forever", self.key_label('X')));
                }
            }
        }
        if block.is_some() {
            keys.push(format!("{} reload", self.key_label('r')));
        }
        keys.push("? all keys".to_string());
        keys.push("Esc back".to_string());
        keys
    }

    /// Every key of the view, for the `?` overlay.
    fn help_lines(&self, store: &SuggestionsFeed) -> Vec<(String, &'static str)> {
        let dismissed = if self.show_dismissed {
            "hide dismissed"
        } else {
            "show dismissed"
        };
        vec![
            ("j/k".to_string(), "select"),
            (
                "←/→ or Tab".to_string(),
                "collapse or expand grouped suggestions",
            ),
            (
                "↵".to_string(),
                "start with the preset, or open a started one",
            ),
            (
                self.key_label('e'),
                "change first: the New session dialog, prefilled",
            ),
            (
                self.key_label('N'),
                "another session for the item, without its link",
            ),
            (
                "Space".to_string(),
                "mark or unmark; Enter then starts every marked one",
            ),
            (
                self.key_label('a'),
                "turn auto start on or off for the item's kind",
            ),
            (self.key_label('z'), "dismiss or restore"),
            (
                self.key_label('X'),
                "dismiss forever, not just this trigger",
            ),
            (self.key_label('d'), dismissed),
            (
                self.key_label('t'),
                "turn on pre-trust for a Session blocked on it",
            ),
            (self.key_label('r'), "refresh the providers, then reload"),
            (
                self.key_label('h'),
                if store.shown_on_home() {
                    "hide the Suggested row from Home"
                } else {
                    "show the Suggested row on Home"
                },
            ),
            ("PgUp/PgDn".to_string(), "scroll the detail"),
            ("Ctrl+K".to_string(), "open in the provider"),
            ("Esc".to_string(), "back to the list on the left"),
        ]
    }

    /// Lines above the list, word-wrapped to `width`: why the list may be
    /// stale or partial.
    fn list_notices(
        &self,
        store: &SuggestionsFeed,
        block: Option<MutationBlock>,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let mut notes: Vec<(String, Style)> = Vec::new();
        let waiting = Style::default().fg(theme.waiting);
        if let Some(blocked) = block {
            notes.push((block_note(blocked).to_string(), waiting));
        }
        if let Some(profile) = &store.foreign_profile {
            notes.push((
                format!(
                    "Suggestions are published under profile {profile}. Switch to it to see them."
                ),
                waiting,
            ));
        }
        let failures = store.provider_failures();
        for (name, error, fix) in &failures {
            notes.push((
                format!("{name} couldn't refresh: {error}"),
                Style::default().fg(theme.error),
            ));
            if let Some(fix) = fix {
                notes.push((format!("  {fix}"), Style::default().fg(theme.text)));
            }
        }
        if !failures.is_empty() {
            let shown = if self.order.is_empty() {
                ""
            } else {
                "Shown from the last refresh. "
            };
            notes.push((
                format!("{shown}{} retries.", self.key_label('r')),
                Style::default().fg(theme.dimmed),
            ));
        }
        if store.snapshot.is_some() && !store.shown_on_home() {
            notes.push((
                format!(
                    "Not shown on Home. {} shows the Suggested row there.",
                    self.key_label('h')
                ),
                Style::default().fg(theme.dimmed),
            ));
        }
        for provider in store
            .snapshot
            .iter()
            .flat_map(|s| &s.providers)
            .filter(|p| !p.enabled)
        {
            notes.push((
                format!(
                    "{0} suggestions are hidden because {0} is off in Settings › Suggestions.",
                    provider.name
                ),
                Style::default().fg(theme.dimmed),
            ));
        }
        let mut lines: Vec<Line<'static>> = notes
            .into_iter()
            .flat_map(|(text, style)| {
                let words: Vec<String> = plain_line(&text).split(' ').map(str::to_string).collect();
                word_rows(&words, " ", width)
                    .into_iter()
                    .map(move |row| Line::from(Span::styled(truncate_to_width(&row, width), style)))
            })
            .collect();
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines
    }

    /// The divider's text: each enabled provider's status.
    fn divider_status(store: &SuggestionsFeed) -> String {
        let items = store.snapshot.iter().flat_map(|s| &s.items);
        let statuses: Vec<String> = store
            .snapshot
            .iter()
            .flat_map(|s| &s.providers)
            .filter(|p| p.enabled)
            .map(|p| {
                let any = items.clone().any(|i| i.provider_id == p.id);
                plain_line(&provider_status(p, any))
            })
            .collect();
        statuses.join(" · ")
    }

    pub(super) fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        store: &SuggestionsFeed,
        mutation_block: Option<MutationBlock>,
        // `None` while the pane has the keys; otherwise the key that gives it them.
        focus_key: Option<&str>,
    ) {
        let focused = focus_key.is_none();
        frame.render_widget(Clear, area);
        let border = if focused { theme.accent } else { theme.border };
        let block = Block::default()
            .title(" Suggested sessions ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(theme.background).fg(theme.text))
            .border_style(Style::default().fg(border));
        let bordered = block.inner(area);
        frame.render_widget(block, area);
        // A one-cell margin inside the border.
        let inner = Rect {
            x: bordered.x + 1,
            y: bordered.y + 1,
            width: bordered.width.saturating_sub(2),
            height: bordered.height.saturating_sub(2),
        };
        let width = inner.width.max(1);
        let dim = Style::default().fg(theme.dimmed);

        let detail = self.detail_lines(store, theme, width as usize);
        let mut units = if self.help {
            vec!["any key closes".to_string()]
        } else {
            match focus_key {
                None => self.row_keys(store, mutation_block),
                Some("") => Vec::new(),
                Some(key) => vec![format!("{key} browse")],
            }
        };
        let mut footer: Vec<Line> = Vec::new();
        if let Some(error) = &self.error {
            footer.push(Line::from(Span::styled(
                plain(error),
                Style::default().fg(theme.error),
            )));
        }
        if let Some(notice) = &self.notice {
            footer.push(Line::from(Span::styled(
                plain(notice),
                Style::default().fg(theme.hint),
            )));
        }
        let footer_rows = |footer: &[Line], units: &[String]| -> u16 {
            let messages: usize = footer.iter().map(|l| wrapped_line_count(l, width)).sum();
            (messages + key_rows(units, width as usize).len() + 1) as u16
        };
        let split = |units: &[String]| -> (Rect, Rect, Rect, Rect) {
            let footer_height = footer_rows(&footer, units).min(inner.height.saturating_sub(1));
            let [body, footer_area] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(footer_height)])
                    .areas(inner);
            let [list_area, detail_area] =
                Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)])
                    .areas(body);
            (body, footer_area, list_area, detail_area)
        };
        let detail_rows: usize = detail.iter().map(|l| wrapped_line_count(l, width)).sum();
        let visible_before_hints = split(&units).3.height.saturating_sub(1) as usize;
        if focused && !self.help && self.detail_scroll > 0 {
            units.insert(units.len() - 2, "PgUp back".to_string());
        }
        if focused && !self.help && detail_rows > visible_before_hints + self.detail_scroll as usize
        {
            units.insert(units.len() - 2, "PgDn more".to_string());
        }
        // `?` lists Esc too, so it goes first when the key line would wrap.
        if key_rows(&units, width as usize).len() > 1 {
            units.retain(|unit| unit != "Esc back");
        }
        let (body, footer_area, list_area, detail_area) = split(&units);
        // The divider row is drawn above the text, so only the rect below it holds
        // the detail and counts as the detail for the wheel.
        let detail_text = Rect {
            y: detail_area.y + 1,
            height: detail_area.height.saturating_sub(1),
            ..detail_area
        };
        self.list_area.set(list_area);
        self.detail_area.set(detail_text);
        // The hints above can add a footer row, so the limit follows the final viewport.
        self.detail_scroll_max
            .set(detail_rows.saturating_sub(detail_text.height as usize) as u16);

        if self.help {
            let key_width = self
                .help_lines(store)
                .iter()
                .map(|(k, _)| rendered_width(k))
                .max()
                .unwrap_or(0);
            let mut lines = vec![Line::from(Span::styled(
                "Keys",
                Style::default().add_modifier(Modifier::BOLD),
            ))];
            lines.extend(self.help_lines(store).into_iter().map(|(key, what)| {
                Line::from(vec![
                    Span::styled(
                        format!("  {}", fixed_width(&key, key_width)),
                        Style::default().fg(theme.accent),
                    ),
                    Span::raw(format!("   {what}")),
                ])
            }));
            frame.render_widget(Paragraph::new(lines), body);
        } else {
            self.render_list(frame, list_area, theme, store, mutation_block);
            // The divider joins the frame's border, with each provider's status on it.
            let status = Self::divider_status(store);
            let status = if status.is_empty() {
                String::new()
            } else {
                format!(
                    " {} ",
                    truncate_to_width(&status, area.width.saturating_sub(5) as usize)
                )
            };
            let rule = (area.width as usize).saturating_sub(3 + rendered_width(&status));
            let border = Style::default().fg(border);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("├─", border),
                    Span::styled(status, dim),
                    Span::styled(format!("{}┤", "─".repeat(rule)), border),
                ])),
                Rect {
                    x: area.x,
                    width: area.width,
                    height: 1,
                    ..detail_area
                },
            );
            frame.render_widget(
                Paragraph::new(detail)
                    .wrap(Wrap { trim: false })
                    .scroll((self.detail_scroll, 0)),
                detail_text,
            );
        }
        footer.insert(0, Line::from(""));
        footer.extend(
            key_rows(&units, width as usize)
                .into_iter()
                .map(|row| Line::from(Span::styled(row, dim))),
        );
        frame.render_widget(
            Paragraph::new(footer).wrap(Wrap { trim: true }),
            footer_area,
        );
    }

    fn render_list(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        store: &SuggestionsFeed,
        mutation_block: Option<MutationBlock>,
    ) {
        let width = area.width as usize;
        let dim = Style::default().fg(theme.dimmed);
        let mut lines = self.list_notices(store, mutation_block, theme, width);
        let headed = self.has_groups(store);
        let mut selected_rows = (0, 0);
        for index in 0..self.order.len() {
            let Some(item) = self.item_at(store, index) else {
                continue;
            };
            let item_key = (item.provider_id.clone(), item.id.clone());
            let first = lines.len();
            let group = self.group_key(store, index);
            if headed && (index == 0 || group != self.group_key(store, index - 1)) {
                let name = item_group(item).map_or("No project", |(_, name)| name);
                let repo = item
                    .mapping_key
                    .as_deref()
                    .filter(|repo| *repo != name)
                    .map(|repo| format!("  {repo}"))
                    .unwrap_or_default();
                let count = (0..self.order.len())
                    .filter(|&i| self.group_key(store, i) == group)
                    .count()
                    .to_string();
                let label_width = width.saturating_sub(count.len() + 1);
                let name = format!("▾ {}", plain_line(name));
                let repo = plain_line(&repo);
                let repo_width = label_width.saturating_sub(rendered_width(&name));
                lines.push(Line::from(vec![
                    Span::styled(
                        truncate_to_width(&name, label_width),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(fixed_width(&repo, repo_width), dim),
                    Span::styled(format!(" {count}"), dim),
                ]));
            }
            let current = index == self.selected;
            let group_prefix = self
                .group_rows
                .get(&item_key)
                .map(|row| {
                    if item_key == row.anchor {
                        format!(
                            "{}{} ",
                            if self.expanded.contains(&row.key) {
                                "▾"
                            } else {
                                "▸"
                            },
                            row.count
                        )
                    } else {
                        "  ↳ ".into()
                    }
                })
                .unwrap_or_default();
            let marker = format!(
                "{}{}",
                if self.marked.iter().any(|target| target.key == item_key) {
                    "✓ "
                } else {
                    "  "
                },
                if current { "› " } else { "  " }
            );
            let state = match (item.dismissed, store.is_recent(&item_key)) {
                (false, _) => String::new(),
                (true, true) => format!(" [dismissed, {} to undo]", self.key_label('z')),
                (true, false) => " [dismissed]".to_string(),
            };
            let title_style = if item.dismissed || item.stale {
                dim
            } else if current {
                Style::default()
                    .fg(theme.title)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            // The heading names the repo, so "owner/repo#12" shows as "#12".
            let source_ref = store
                .source_ref(item)
                .map(|r| {
                    let short = item
                        .mapping_key
                        .as_deref()
                        .filter(|k| *k == group)
                        .and_then(|k| r.strip_prefix(k));
                    plain_line(short.filter(|r| r.starts_with('#')).unwrap_or(r))
                })
                .unwrap_or_default();
            let ref_width = rendered_width(&source_ref);
            let title_width = width.saturating_sub(2 + ref_width + usize::from(ref_width > 0));
            let (icon, icon_style) = status_icon(store, item, theme);
            lines.push(Line::from(vec![
                Span::styled(format!("{icon} "), icon_style),
                Span::styled(
                    fixed_width(
                        &plain_line(&format!("{marker}{group_prefix}{}{state}", item.title)),
                        title_width,
                    ),
                    title_style,
                ),
                Span::styled(
                    if ref_width > 0 {
                        format!(" {source_ref}")
                    } else {
                        String::new()
                    },
                    dim,
                ),
            ]));
            lines.push(self.subtitle(store, item, headed, group, mutation_block, theme));
            selected_rows = if current {
                (first, lines.len())
            } else {
                selected_rows
            };
            lines.push(Line::from(""));
        }
        let setup = store
            .providers_enabled()
            .filter(|_| self.order.is_empty())
            .and_then(|enabled| {
                setup_lines(
                    &enabled,
                    store.snapshot.as_ref().is_some_and(|s| s.setup_offered),
                )
            });
        if let Some(setup) = setup {
            for line in setup {
                lines.push(Line::from(Span::styled(*line, dim)));
            }
        } else if self.order.is_empty() {
            let message = match (&store.snapshot, store.busy) {
                (None, true) => "Loading suggestions…".to_string(),
                (None, false) => {
                    format!(
                        "No suggestions loaded. Press {} to reload.",
                        self.key_label('r')
                    )
                }
                (Some(_), _) => "Nothing to suggest right now.".to_string(),
            };
            lines.push(Line::from(Span::styled(message, dim)));
            if store.snapshot.is_some() {
                let status = Self::divider_status(store);
                let checked = if status.is_empty() {
                    String::new()
                } else {
                    format!("{status} · ")
                };
                lines.push(Line::from(Span::styled(
                    format!("{checked}{} checks again.", self.key_label('r')),
                    dim,
                )));
            }
        }
        let height = area.height as usize;
        let mut offset = selected_rows.1.saturating_sub(height);
        offset = offset.min(selected_rows.0);
        frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), area);
    }

    /// The line under an item's title: why it cannot go on, else its reason
    /// and Session.
    fn subtitle(
        &self,
        store: &SuggestionsFeed,
        item: &Item,
        headed: bool,
        group: &str,
        block: Option<MutationBlock>,
        theme: &Theme,
    ) -> Line<'static> {
        let error = Style::default().fg(theme.error);
        let item_key = (item.provider_id.clone(), item.id.clone());
        if let Some((_, message)) = store.failed.as_ref().filter(|(key, _)| *key == item_key) {
            return Line::from(Span::styled(
                plain_line(&format!(
                    "        Couldn't start: {message} · Enter tries again"
                )),
                error,
            ));
        }
        if let Some((_, code)) = store.blocked_prompt(item) {
            let next = match code.as_deref() {
                _ if self.retries(store, item, block) => "Enter tries again".to_string(),
                Some(FOLDER_NOT_TRUSTED) if !self.pretrusted => {
                    format!("{} turn on pre-trust", self.key_label('t'))
                }
                Some(FOLDER_NOT_TRUSTED | FOLDER_TRUST_REFUSED) => {
                    "trust the folder in the Session · Enter opens it".to_string()
                }
                Some(BYPASS_NOT_ACCEPTED) => {
                    "accept Bypass Permissions once in the Session · Enter opens it".to_string()
                }
                _ => "Enter opens it".to_string(),
            };
            return Line::from(Span::styled(
                format!("        Prompt not typed · {next}"),
                error,
            ));
        }
        let mut parts = vec![item.reason.clone()];
        if item_startable(item)
            && self
                .group_rows
                .get(&item_key)
                .is_some_and(|row| row.anchor != item_key)
        {
            parts.push("Manual start".into());
        }
        // A heading already names the Project, or says there is none.
        let named = item
            .resolved_project
            .as_ref()
            .map(|p| p.name.clone())
            .or_else(|| item.project.clone());
        if !(headed && item_group(item).is_some_and(|(key, _)| key == group)) {
            parts.extend(named.or_else(|| (!headed).then(|| "No project".to_string())));
        }
        if let Some(author) = item.author.as_deref().filter(|a| !a.trim().is_empty()) {
            parts.push(format!("by {}", plain_line(author)));
        }
        if let Some(s) = &item.started_session {
            parts.push(if s.archived {
                "Archived: Enter opens".to_string()
            } else {
                format!("Session {}: Enter opens", s.status.to_lowercase())
            });
        }
        Line::from(Span::styled(
            plain_line(&format!("        {}", parts.join(" · "))),
            Style::default().fg(theme.dimmed),
        ))
    }

    /// The detail under the divider: what stops the item, what Enter starts,
    /// the prompt, then the source text. The title is on the selected row.
    fn detail_lines(
        &self,
        store: &SuggestionsFeed,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        // Prompt and source text keep a two-cell hanging indent when they wrap.
        let indented = |text: &str| -> Vec<Line<'static>> {
            text.lines()
                .flat_map(|line| {
                    let words: Vec<String> = line.split(' ').map(str::to_string).collect();
                    word_rows(&words, " ", width.saturating_sub(2).max(1))
                })
                .map(|row| Line::from(format!("  {row}")))
                .collect()
        };
        let Some(item) = self.item_at(store, self.selected) else {
            return Vec::new();
        };
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut detail: Vec<Line> = vec![Line::from("")];
        if let Some((_, message)) = store
            .failed
            .as_ref()
            .filter(|(key, _)| (&key.0, &key.1) == (&item.provider_id, &item.id))
        {
            detail.push(Line::from(Span::styled(
                plain(&format!("Couldn't start: {message} · Enter tries again")),
                Style::default().fg(theme.error),
            )));
        }
        if let Some((message, _)) = store.blocked_prompt(item) {
            detail.push(Line::from(Span::styled(
                plain(&format!("Prompt not typed: {message}")),
                Style::default().fg(theme.error),
            )));
        }
        if let Some(note) = item
            .auto_note
            .as_deref()
            .filter(|_| item.started_session.is_none())
        {
            detail.push(Line::from(Span::styled(
                plain(note),
                Style::default().fg(theme.dimmed),
            )));
        }
        if let Some(line) = store.preset_line(item) {
            detail.push(Line::from(Span::styled(
                plain(&line),
                Style::default().fg(theme.accent),
            )));
        }
        if detail.len() > 1 {
            detail.push(Line::from(""));
        }
        if let Some(author) = item.author.as_deref().filter(|a| !a.trim().is_empty()) {
            detail.push(Line::from(Span::styled("Author", bold)));
            detail.extend(indented(&plain_line(author)));
            detail.push(Line::from(""));
        }
        detail.push(Line::from(Span::styled("Prompt", bold)));
        detail.extend(indented(&plain(&store.effective_prompt(item))));
        let preview = plain(&item.preview);
        if !preview.trim().is_empty() {
            detail.push(Line::from(""));
            detail.push(Line::from(Span::styled("Source text", bold)));
            detail.extend(indented(&preview));
        }
        detail
    }
}

/// How often the Home list reloads the suggestions snapshot.
const FEED_RELOAD: std::time::Duration = std::time::Duration::from_secs(60);
/// How often the feed reloads while a provider shows "refreshing…".
const REFRESHING_RELOAD: std::time::Duration = std::time::Duration::from_secs(2);

/// Most items the daemon takes in one batch start.
const MAX_START_BATCH: usize = 25;

/// A set of marked suggestions started through the daemon's batch start.
struct Batch {
    pending: Vec<ActionTarget>,
    started: usize,
    /// Left for a hooks review the user has to read.
    review: usize,
    failed: usize,
    first_failure: Option<String>,
}

/// What a start answer means for the batch it belongs to.
pub(super) struct BatchStep {
    /// The note to leave on the item's row, when it did not start.
    pub failure: Option<String>,
    /// The sum-up, once the last answer is in.
    pub summary: Option<String>,
}

/// One worker response, with the tally for its own batch (never another Start).
pub(super) struct StartReceipt {
    pub target: ActionTarget,
    pub answer: StartAnswer,
    pub batch: Option<BatchStep>,
}

pub(super) struct FeedPoll {
    pub changed: bool,
    /// The daemon accepted a refresh request.
    pub refreshed: bool,
    /// A prepared suggestion, with its key.
    pub start: Option<(ItemKey, Start)>,
    /// What the daemon answered to each start, with the item it was for.
    pub started: Vec<StartReceipt>,
    /// Failure of a user-initiated request; background reloads only log.
    pub error: Option<String>,
    /// The item whose prepare `error` belongs to; `None` for a reload, refresh or dismiss.
    pub prepare_failed: Option<ItemKey>,
    /// The daemon turned on pre-trust.
    pub pretrusted: bool,
}

/// The one suggestions store, owned by `HomeView`: snapshot, worker and
/// in-flight state behind both the Suggested row and its pane, which
/// keeps only its own UI state.
pub(super) struct SuggestionsFeed {
    snapshot: Option<Snapshot>,
    /// The profile the TUI shows; snapshots of another profile are not shown.
    profile: Option<String>,
    /// The other profile the daemon's suggestions belong to, while it differs.
    foreign_profile: Option<String>,
    prepare_key: Option<ActionTarget>,
    start_key: Option<ActionTarget>,
    /// The hooks review on screen: its item, the fingerprint it shows and the origin it was issued for.
    held_trust: Option<(ActionTarget, serde_json::Value)>,
    /// The Home row setting the `ShowOnHome` in flight asks for.
    home_in_flight: Option<bool>,
    /// The origin the pre-trust confirmation on screen was opened for.
    held_pre_trust: Option<Origin>,
    /// The kind and origin the auto start confirmation on screen was opened for.
    held_auto_start: Option<(String, String, Option<Origin>)>,
    /// The batch being started: what is still waiting for an answer, and the tally.
    batch: Option<Batch>,
    /// The actual chunk sent to the sequential worker. Invalidating a batch
    /// clears this, so an old reply cannot consume a newly queued batch.
    in_flight_batch: Option<Vec<ActionTarget>>,
    /// The last start or prepare that failed, shown on its row in the pane
    /// until the next try.
    pub(super) failed: Option<(ItemKey, String)>,
    /// Why a Session's first prompt was not typed, by Session id: the
    /// daemon's plain message and its `initial_prompt_error_code`, if any.
    pub(super) blocked_prompts: std::collections::HashMap<String, (String, Option<String>)>,
    /// The next hooks review follows a `trust_changed` answer.
    hooks_changed: bool,
    /// The in-flight request came from the user (prepare or dismiss), so its
    /// failure is worth showing.
    in_flight_user: bool,
    busy: bool,
    /// User requests that arrived while another request was in flight.
    queued: std::collections::VecDeque<Req>,
    /// The dismiss or restore request in flight, to clear only its own pending entry on failure.
    in_flight_dismiss: Option<(ItemKey, bool, bool)>,
    /// Dismiss requests not yet answered by a snapshot showing them.
    dismissing: Vec<ItemKey>,
    /// Restore requests not yet answered by a snapshot showing them.
    restoring: Vec<ItemKey>,
    /// Items dismissed in the last [`UNDO_WINDOW`], kept listed so `z` undoes them.
    recent: Vec<(ItemKey, std::time::Instant)>,
    loaded_at: Option<std::time::Instant>,
    load_attempt_at: Option<std::time::Instant>,
    worker: Worker<Req, Res>,
}

impl SuggestionsFeed {
    pub(super) fn new() -> Self {
        // Tests must not reach a developer's real daemon.
        #[cfg(test)]
        let worker = Worker::spawn("test-suggestions-feed", |req| {
            failed(&req, "no daemon in tests".into())
        });
        #[cfg(not(test))]
        let worker = spawn_worker();
        Self::with_worker(worker)
    }

    fn with_worker(worker: Worker<Req, Res>) -> Self {
        Self {
            snapshot: None,
            profile: None,
            foreign_profile: None,
            prepare_key: None,
            start_key: None,
            held_trust: None,
            held_pre_trust: None,
            held_auto_start: None,
            batch: None,
            in_flight_batch: None,
            home_in_flight: None,
            failed: None,
            blocked_prompts: std::collections::HashMap::new(),
            hooks_changed: false,
            in_flight_user: false,
            busy: false,
            queued: std::collections::VecDeque::new(),
            in_flight_dismiss: None,
            dismissing: Vec::new(),
            restoring: Vec::new(),
            recent: Vec::new(),
            loaded_at: None,
            load_attempt_at: None,
            worker,
        }
    }

    fn send(&mut self, req: Req, user: bool) {
        self.busy = true;
        self.in_flight_user = user;
        match &req {
            Req::Load => self.load_attempt_at = Some(std::time::Instant::now()),
            Req::ShowOnHome { shown, .. } => self.home_in_flight = Some(*shown),
            Req::Prepare {
                provider_id,
                id,
                trigger,
                origin,
            } => {
                self.prepare_key = Some(ActionTarget {
                    key: (provider_id.clone(), id.clone()),
                    trigger: trigger.clone(),
                    origin: origin.clone(),
                })
            }
            Req::Start {
                provider_id,
                id,
                trigger,
                origin,
                ..
            } => {
                self.start_key = Some(ActionTarget {
                    key: (provider_id.clone(), id.clone()),
                    trigger: trigger.clone(),
                    origin: origin.clone(),
                })
            }
            Req::StartBatch { items, .. } => self.in_flight_batch = Some(items.clone()),
            Req::Dismiss {
                provider_id,
                id,
                dismissed,
                forever,
                ..
            } => {
                self.in_flight_dismiss =
                    Some(((provider_id.clone(), id.clone()), *dismissed, *forever))
            }
            _ => {}
        }
        self.worker.request(req);
    }

    /// Sends a user request now, or behind the request in flight.
    fn submit(&mut self, req: Req) {
        if self.busy {
            self.queued.push_back(req);
        } else {
            self.send(req, true);
        }
    }

    /// Where the list on screen came from; `None` before the first load.
    pub(super) fn origin(&self) -> Option<Origin> {
        self.snapshot.as_ref().map(|s| Origin {
            daemon: s.daemon.clone(),
            profile: s.profile.clone(),
        })
    }

    fn target(&self, key: &ItemKey) -> ActionTarget {
        let trigger = self
            .provider(&key.0)
            .filter(|p| p.groups.is_some())
            .and_then(|_| self.item(key))
            .and_then(|item| item.trigger.clone());
        ActionTarget {
            key: key.clone(),
            trigger,
            origin: self.origin(),
        }
    }

    fn item(&self, key: &ItemKey) -> Option<&Item> {
        self.snapshot
            .iter()
            .flat_map(|s| &s.items)
            .find(|i| i.provider_id == key.0 && i.id == key.1)
    }

    /// The item's `source_ref`, unless it is blank or the user hid references.
    fn source_ref<'a>(&self, item: &'a Item) -> Option<&'a str> {
        let shown = self
            .snapshot
            .as_ref()
            .is_none_or(|s| s.prefs.show_source_ref);
        (shown && !item.source_ref.is_empty()).then_some(item.source_ref.as_str())
    }

    /// Whether the provider is listed: items of an unlisted provider are not
    /// shown anywhere.
    fn provider(&self, id: &str) -> Option<&Provider> {
        self.snapshot
            .as_ref()?
            .providers
            .iter()
            .find(|p| p.id == id)
    }

    /// Shows an item as started by session `session_id` before the next
    /// snapshot confirms it, so returning to it offers Open, not a second Start.
    pub(super) fn link_started(&mut self, key: &ItemKey, session_id: &str) {
        if let Some(item) = self.snapshot.as_mut().and_then(|s| {
            s.items
                .iter_mut()
                .find(|i| (&i.provider_id, &i.id) == (&key.0, &key.1))
        }) {
            item.started_session = Some(Started {
                id: session_id.to_owned(),
                status: "Starting".into(),
                archived: false,
                initial_prompt: None,
                started_via: None,
            });
        }
        self.reload();
    }

    /// The prompt a one-click Start sent for the Session `session_id`, kept with
    /// the item's link: what to offer copying when the Session did not get it.
    pub(super) fn started_prompt(&self, session_id: &str) -> Option<String> {
        self.snapshot
            .iter()
            .flat_map(|s| &s.items)
            .find_map(|item| {
                let started = item.started_session.as_ref()?;
                (started.id == session_id)
                    .then(|| started.initial_prompt.clone())
                    .flatten()
            })
    }

    /// Sets the profile the TUI shows, `None` while it shows every profile
    /// (nothing to compare). Any change drops the snapshot and a pending
    /// prepare and reloads at once.
    pub(super) fn set_profile(&mut self, profile: Option<String>) {
        let switched = self.profile != profile;
        let left_a_profile = self.profile.is_some();
        self.profile = profile;
        if switched {
            // A snapshot that names no profile cannot be told apart, so it stays.
            let foreign = self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.profile.is_some() && s.profile != self.profile);
            if foreign {
                self.snapshot = None;
            }
            self.foreign_profile = None;
            self.held_trust = None;
            self.loaded_at = None;
            self.load_attempt_at = None;
            // Adopting the first profile keeps requests bound to a compatible
            // snapshot. Leaving it invalidates their replies and queued starts
            // even if the user later returns to exactly the same profile.
            if left_a_profile || foreign {
                self.abandon_starts();
            }
        }
    }

    pub(super) fn is_recent(&self, key: &ItemKey) -> bool {
        self.recent.iter().any(|(k, _)| k == key)
    }

    /// Moves each dismissal the snapshot now shows into the undo window, and
    /// drops each restore it now shows. Others wait for their own answer.
    fn settle_dismissals(&mut self) {
        let dismissing = std::mem::take(&mut self.dismissing);
        for key in dismissing {
            match self.item(&key).map(|i| i.dismissed) {
                Some(true) => {
                    self.recent.retain(|(k, _)| *k != key);
                    self.recent.push((key, std::time::Instant::now()));
                }
                Some(false) => self.dismissing.push(key),
                None => {}
            }
        }
        let restoring = std::mem::take(&mut self.restoring);
        for key in restoring {
            if self.item(&key).is_some_and(|i| i.dismissed) {
                self.restoring.push(key);
            } else {
                self.recent.retain(|(k, _)| *k != key);
            }
        }
    }

    /// Ends undo windows that ran out. True when one did.
    fn expire_recent(&mut self) -> bool {
        let before = self.recent.len();
        self.recent.retain(|(_, at)| at.elapsed() < UNDO_WINDOW);
        self.recent.len() != before
    }

    /// Whether the pane lists `item`: undismissed, dismissed within the
    /// undo window, or any when dismissed ones are shown. Stale items are listed.
    fn is_listed(&self, item: &Item, show_dismissed: bool) -> bool {
        show_dismissed
            || !item.dismissed
            || self.is_recent(&(item.provider_id.clone(), item.id.clone()))
    }

    /// Whether Home shows the Suggested row: the last `h` still on its way
    /// to the daemon, else its "Show in the sidebar" pref.
    pub(super) fn shown_on_home(&self) -> bool {
        self.queued
            .iter()
            .rev()
            .find_map(|req| match req {
                Req::ShowOnHome { shown, .. } => Some(*shown),
                _ => None,
            })
            .or(self.home_in_flight)
            .unwrap_or_else(|| self.snapshot.as_ref().is_some_and(|s| s.prefs.sidebar))
    }

    /// Sets that pref through the daemon, then reloads the list.
    pub(super) fn show_on_home(&mut self, shown: bool) {
        let origin = self.origin();
        self.submit(Req::ShowOnHome { shown, origin });
    }

    /// `(provider_id, id)` of every suggestion of a listed provider that is
    /// open, not started and undismissed, or dismissed within the undo window,
    /// in snapshot order. A started one is listed as its Session.
    pub(super) fn keys(&self) -> Vec<ItemKey> {
        let keys: Vec<_> = self
            .snapshot
            .iter()
            .flat_map(|s| &s.items)
            .filter(|i| {
                (!i.dismissed || self.is_recent(&(i.provider_id.clone(), i.id.clone())))
                    && !i.stale
                    && i.started_session.is_none()
                    && self.provider(&i.provider_id).is_some()
            })
            .map(|i| (i.provider_id.clone(), i.id.clone()))
            .collect();
        let groups = display_groups(self, &keys);
        let mut seen = HashSet::new();
        keys.into_iter()
            .filter_map(|key| {
                let Some(group) = groups.iter().find(|g| g.members.contains(&key)) else {
                    return Some(key);
                };
                seen.insert(group.key.clone()).then(|| group.anchor.clone())
            })
            .collect()
    }

    /// Enabled providers that failed their last refresh, as `(name, error,
    /// fix)`; `fix` is the advice of the first failing setup check that has one.
    pub(super) fn provider_failures(&self) -> Vec<(String, String, Option<String>)> {
        self.snapshot
            .iter()
            .flat_map(|s| &s.providers)
            .filter(|p| p.enabled)
            .filter_map(|p| {
                let fix = p
                    .checks
                    .iter()
                    .find(|c| c.status == "fail" && !c.fix.trim().is_empty())
                    .map(|c| plain_line(&c.fix));
                Some((plain(&p.name), plain(p.error.as_deref()?), fix))
            })
            .collect()
    }

    pub(super) fn has_provider_failure(&self) -> bool {
        !self.provider_failures().is_empty()
    }

    /// The prompt Enter sends, as the daemon resolved it, or the plugin's draft
    /// when the daemon resolved none. A resolution without a prompt is one the
    /// daemon refused as too long, so the refusal shows instead of a draft Start would not send.
    fn effective_prompt(&self, item: &Item) -> String {
        match item.start.as_ref() {
            None => item.draft.prompt.clone(),
            Some(start) => start.prompt.clone().unwrap_or_else(|| {
                format!(
                    "Not sent: the expanded prompt exceeds {} bytes.",
                    crate::session::MAX_INITIAL_PROMPT_BYTES
                )
            }),
        }
    }

    /// "Starts with Claude Code · Structured · worktree", from what Start will create.
    fn preset_line(&self, item: &Item) -> Option<String> {
        let start = item.start.as_ref()?;
        let agent =
            crate::acp::agent_registry::display_name_for(&start.agent).unwrap_or(&start.agent);
        let mut parts = vec![
            plain_line(agent),
            if start.view == "structured" {
                "Structured"
            } else {
                "Terminal"
            }
            .to_owned(),
        ];
        for (on, label) in [
            (start.worktree, "worktree"),
            (start.sandbox, "sandbox"),
            (start.yolo, "yolo"),
        ] {
            if on {
                parts.push(label.to_owned());
            }
        }
        Some(format!("Starts with {}", parts.join(" · ")))
    }

    /// Provider display name for `id`, sanitized for one line, falling back to
    /// the id when no provider in the loaded snapshot carries a name.
    pub(super) fn provider_label(&self, id: &str) -> String {
        self.provider(id)
            .map_or_else(|| plain_line(id), |p| plain_line(&p.name))
    }

    /// The provider's name and the item's `source_url` when it is an
    /// http(s) address; core validates it, this is a second check before
    /// anything is opened.
    pub(super) fn source_link(&self, key: &ItemKey) -> Option<(String, Option<String>)> {
        let item = self.item(key)?;
        let provider = self.provider(&key.0)?;
        let url = crate::util::is_http_url(&item.source_url).then(|| item.source_url.clone());
        Some((plain(&provider.name), url))
    }

    /// Reloads when the snapshot is stale and nothing is in flight, sooner
    /// while a provider refreshes. Never while `connected` is false, and a
    /// failed load waits the same interval.
    pub(super) fn tick(&mut self, connected: bool) {
        let refreshing = self
            .snapshot
            .iter()
            .flat_map(|s| &s.providers)
            .any(|p| p.refreshing);
        let every = if refreshing {
            REFRESHING_RELOAD
        } else {
            FEED_RELOAD
        };
        let due = |at: Option<std::time::Instant>| at.is_none_or(|at| at.elapsed() >= every);
        if connected && !self.busy && due(self.loaded_at) && due(self.load_attempt_at) {
            self.send(Req::Load, false);
        }
    }

    /// Each plugin provider's `enabled` flag as the daemon reports it, without
    /// the built-in agent provider; None until a snapshot loads.
    pub(super) fn providers_enabled(&self) -> Option<Vec<bool>> {
        self.snapshot.as_ref().map(|s| {
            s.providers
                .iter()
                .filter(|p| p.id != crate::plugin::suggestions::AGENT_PROVIDER_ID)
                .map(|p| p.enabled)
                .collect()
        })
    }

    /// True while a request is in flight: its answer is not yet processed.
    #[cfg(test)]
    pub(super) fn is_busy_for_test(&self) -> bool {
        self.busy
    }

    /// The Session `key` is linked to.
    #[cfg(test)]
    pub(super) fn started_session_for_test(&self, key: &ItemKey) -> Option<String> {
        let item = self.item(key)?;
        item.started_session.as_ref().map(|s| s.id.clone())
    }

    #[cfg(test)]
    pub(super) fn set_snapshot_for_test(&mut self, snapshot: serde_json::Value) {
        self.snapshot = Some(serde_json::from_value(snapshot).unwrap());
    }

    /// Test feed whose worker records each request as text on `sink` and
    /// answers it from `snapshot`; a prepare resolves to `/tmp`.
    #[cfg(test)]
    pub(super) fn recording_for_test(
        snapshot: serde_json::Value,
        sink: std::sync::mpsc::Sender<String>,
    ) -> Self {
        let started = StartAnswer::Started {
            session_id: "s-new".into(),
            title: "Prepared title".into(),
        };
        Self::recording_start_for_test(snapshot, sink, started)
    }

    /// [`recording_for_test`](Self::recording_for_test) whose start answers `started`.
    #[cfg(test)]
    pub(super) fn recording_start_for_test(
        snapshot: serde_json::Value,
        sink: std::sync::mpsc::Sender<String>,
        started: StartAnswer,
    ) -> Self {
        let worker = Worker::spawn("test-suggestions-feed", move |req| {
            let parse = || serde_json::from_value(snapshot.clone()).map_err(text);
            // The test may stop recording while the worker still has requests to answer.
            match req {
                Req::Load => {
                    _ = sink.send("load".into());
                    Res::Snapshot(parse())
                }
                Req::Dismiss {
                    provider_id,
                    id,
                    dismissed,
                    forever,
                    trigger,
                    ..
                } => {
                    let shown = trigger
                        .as_ref()
                        .map(|t| format!(" on {t}"))
                        .unwrap_or_default();
                    let message = if forever {
                        format!("dismiss forever {provider_id}/{id}{shown}")
                    } else {
                        format!("dismiss {provider_id}/{id} {dismissed}{shown}")
                    };
                    _ = sink.send(message);
                    Res::Snapshot(parse())
                }
                Req::Prepare {
                    provider_id,
                    id,
                    trigger,
                    ..
                } => {
                    let shown = trigger
                        .as_ref()
                        .map(|t| format!(" on {t}"))
                        .unwrap_or_default();
                    _ = sink.send(format!("prepare {provider_id}/{id}{shown}"));
                    Res::Prepared(Ok(Prepared {
                        title: "Prepared title".into(),
                        initial_prompt: "Prepared prompt".into(),
                        tool: "claude".into(),
                        customized: true,
                        project: Some(PreparedProject {
                            path: "/tmp".into(),
                        }),
                        extra_projects: vec![PreparedProject {
                            path: "/tmp/extra".into(),
                        }],
                        view: Some("terminal".into()),
                        worktree: true,
                        sandbox: false,
                        yolo: true,
                    }))
                }
                Req::Start {
                    provider_id,
                    id,
                    trigger,
                    review_fingerprint,
                    ..
                } => {
                    let approved = review_fingerprint.map_or(String::new(), |f| format!(" {f}"));
                    let shown = trigger
                        .as_ref()
                        .map(|t| format!(" on {t}"))
                        .unwrap_or_default();
                    _ = sink.send(format!("start {provider_id}/{id}{approved}{shown}"));
                    Res::Started(Ok(started.clone()))
                }
                Req::StartBatch { items, .. } => {
                    let keys: Vec<String> = items
                        .iter()
                        .map(|target| {
                            let (p, i) = &target.key;
                            let shown = target
                                .trigger
                                .as_ref()
                                .map(|t| format!(" on {t}"))
                                .unwrap_or_default();
                            format!("{p}/{i}{shown}")
                        })
                        .collect();
                    _ = sink.send(format!("start-batch {}", keys.join(" ")));
                    Res::StartedBatch(Ok(items
                        .into_iter()
                        .map(|target| (target.key, started.clone()))
                        .collect()))
                }
                Req::Refresh { .. } => Res::Refreshed(Ok(())),
                Req::PreTrust { .. } => {
                    _ = sink.send("pre-trust".into());
                    Res::PreTrusted(Ok(()))
                }
                Req::ShowOnHome { shown, .. } => {
                    _ = sink.send(format!("show on home {shown}"));
                    Res::Snapshot(parse())
                }
                Req::AutoStart {
                    provider_id,
                    criterion,
                    enabled,
                    ..
                } => {
                    _ = sink.send(format!("auto-start {provider_id}/{criterion} {enabled}"));
                    Res::Snapshot(parse())
                }
            }
        });
        Self::with_worker(worker)
    }

    /// A reload the user asked for, so its failure is shown.
    pub(super) fn reload(&mut self) {
        self.submit(Req::Load);
    }

    pub(super) fn refresh(&mut self) {
        self.submit(Req::Refresh {
            origin: self.origin(),
        });
    }

    pub(super) fn dismiss(&mut self, key: &ItemKey, dismissed: bool, forever: bool) {
        let pending = if dismissed {
            &mut self.dismissing
        } else {
            &mut self.restoring
        };
        if !pending.contains(key) {
            pending.push(key.clone());
        }
        let trigger = if dismissed && !forever {
            self.item(key).and_then(|item| item.trigger.clone())
        } else {
            self.target(key).trigger
        };
        self.submit(Req::Dismiss {
            provider_id: key.0.clone(),
            id: key.1.clone(),
            dismissed,
            forever,
            trigger,
            origin: self.origin(),
        });
    }

    /// Starts the item with its preset, behind the request in flight.
    pub(super) fn start(&mut self, key: ItemKey) {
        self.start_from(self.target(&key));
    }

    pub(super) fn start_from(&mut self, target: ActionTarget) {
        self.failed = None;
        self.submit_start(target, None);
    }

    /// The daemon's `pre_trust_agent_folders` as of the last load, when it answered.
    pub(super) fn daemon_pre_trust(&self) -> Option<bool> {
        self.snapshot.as_ref()?.pre_trust
    }

    /// Whether auto start is on for a kind; `None` when the daemon names no such kind
    /// or the kind cannot auto start.
    pub(super) fn auto_start_on(&self, provider_id: &str, criterion: &str) -> Option<bool> {
        if provider_id == crate::plugin::suggestions::AGENT_PROVIDER_ID {
            return None;
        }
        let provider = self
            .snapshot
            .as_ref()?
            .providers
            .iter()
            .find(|p| p.id == provider_id)?;
        let source = provider.sources.iter().find(|s| s.criterion == criterion)?;
        Some(source.auto_start.is_some())
    }

    pub(super) fn set_auto_start(&mut self, provider_id: String, criterion: String, enabled: bool) {
        let origin = self.origin();
        self.submit(Req::AutoStart {
            provider_id,
            criterion,
            enabled,
            origin,
        });
    }

    /// Binds the auto start confirmation about to open to the list on screen.
    pub(super) fn hold_auto_start(&mut self, provider_id: String, criterion: String) {
        self.held_auto_start = Some((provider_id, criterion, self.origin()));
    }

    /// Turns auto start on for the kind the confirmation was opened for, unless
    /// the list has changed or gone since.
    pub(super) fn confirm_auto_start(&mut self) -> Result<(), &'static str> {
        let Some((provider_id, criterion, held)) = self.held_auto_start.take() else {
            return Err("Nothing to turn on.");
        };
        if held != self.origin() {
            return Err("The suggestions list changed, so auto start was not turned on.");
        }
        self.submit(Req::AutoStart {
            provider_id,
            criterion,
            enabled: true,
            origin: held,
        });
        Ok(())
    }

    /// Drop only work belonging to the abandoned batch, never any single Start.
    fn abandon_batch(&mut self) {
        self.batch = None;
        self.in_flight_batch = None;
        self.queued
            .retain(|req| !matches!(req, Req::StartBatch { .. }));
    }

    /// The worker still finishes an already sent request; its reply must no
    /// longer be attributed to this view or to any future request.
    fn abandon_starts(&mut self) {
        self.prepare_key = None;
        self.start_key = None;
        self.held_trust = None;
        self.abandon_batch();
        self.queued
            .retain(|req| !matches!(req, Req::Prepare { .. } | Req::Start { .. }));
    }

    /// Starts every key through the daemon's batch start, each as a one-click start.
    fn start_batch(&mut self, keys: Vec<ActionTarget>) {
        if self.batch.is_some() || keys.is_empty() {
            return;
        }
        let origin = self.origin();
        self.failed = None;
        self.batch = Some(Batch {
            pending: keys.clone(),
            started: 0,
            review: 0,
            failed: 0,
            first_failure: None,
        });
        for items in keys.chunks(MAX_START_BATCH) {
            self.submit(Req::StartBatch {
                items: items.to_vec(),
                origin: origin.clone(),
            });
        }
    }

    /// Count an answer only after matching it to the sent batch chunk.
    fn batch_answer(&mut self, target: &ActionTarget, answer: &StartAnswer) -> Option<BatchStep> {
        let batch = self.batch.as_mut()?;
        batch
            .pending
            .remove(batch.pending.iter().position(|pending| pending == target)?);
        let failure = match answer {
            StartAnswer::Started { .. } | StartAnswer::AlreadyStarted(_) => {
                batch.started += 1;
                None
            }
            StartAnswer::NeedsTrust { .. } | StartAnswer::TrustChanged => {
                batch.review += 1;
                Some("Needs a hooks review".to_string())
            }
            StartAnswer::NoProject => {
                batch.failed += 1;
                let reason = "Its repo is not linked to a Project yet".to_string();
                batch.first_failure.get_or_insert_with(|| reason.clone());
                Some(reason)
            }
            StartAnswer::Failed(reason) => {
                batch.failed += 1;
                batch.first_failure.get_or_insert_with(|| reason.clone());
                Some(reason.clone())
            }
        };
        let summary = batch.pending.is_empty().then(|| {
            let mut parts = Vec::new();
            if batch.started > 0 {
                parts.push(format!("started {}", batch.started));
            }
            if batch.review > 0 {
                parts.push(format!(
                    "{} need a hooks review (Enter on each)",
                    batch.review
                ));
            }
            if batch.failed > 0 {
                let why = batch
                    .first_failure
                    .as_deref()
                    .map(|f| format!(": {f}"))
                    .unwrap_or_default();
                parts.push(format!("{} could not start{why}", batch.failed));
            }
            let text = parts.join(", ");
            let mut chars = text.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
                + "."
        });
        if summary.is_some() {
            self.batch = None;
        }
        Some(BatchStep { failure, summary })
    }

    /// Binds the pre-trust confirmation about to open to the list on screen;
    /// false when no list is loaded.
    pub(super) fn hold_pre_trust(&mut self) -> bool {
        self.held_pre_trust = self.origin();
        self.held_pre_trust.is_some()
    }

    /// Turns on pre-trust for the daemon and profile the confirmation was
    /// opened for, unless the list has changed or gone since.
    pub(super) fn turn_on_pre_trust(&mut self) -> Result<(), &'static str> {
        let held = self.held_pre_trust.take();
        if held.is_none() || held != self.origin() {
            return Err("The suggestions list changed, so pre-trust was not turned on.");
        }
        self.submit(Req::PreTrust { origin: held });
        Ok(())
    }

    /// Remembers the hooks review shown for `key`, bound to the list on screen.
    pub(super) fn hold_trust(&mut self, target: ActionTarget, fingerprint: serde_json::Value) {
        self.held_trust = Some((target, fingerprint));
    }

    /// Asks for a fresh review after the daemon found the hooks changed.
    pub(super) fn restart_after_trust_change(&mut self, target: ActionTarget) {
        self.hooks_changed = true;
        self.start_from(target);
    }

    pub(super) fn take_hooks_changed(&mut self) -> bool {
        std::mem::take(&mut self.hooks_changed)
    }

    /// Why the Session `item` was started as did not get its prompt.
    fn blocked_prompt(&self, item: &Item) -> Option<&(String, Option<String>)> {
        self.blocked_prompts.get(&item.started_session.as_ref()?.id)
    }

    pub(super) fn drop_held_trust(&mut self) {
        self.held_trust = None;
    }

    pub(super) fn has_held_trust(&self) -> bool {
        self.held_trust.is_some()
    }

    /// Starts again with the hooks the user approved, to the daemon and profile the review came from.
    pub(super) fn approve_held_trust(&mut self) {
        if let Some((target, fingerprint)) = self.held_trust.take() {
            self.submit_start(target, Some(fingerprint));
        }
    }

    fn submit_start(
        &mut self,
        target: ActionTarget,
        review_fingerprint: Option<serde_json::Value>,
    ) {
        let key = &target.key;
        let pending = (self.busy && self.start_key.as_ref().is_some_and(|a| &a.key == key))
            || self.queued.iter().any(|req| {
                matches!(req, Req::Start { provider_id, id, .. }
                    if (provider_id, id) == (&key.0, &key.1))
            });
        // A second Enter while the first answer is pending must not start twice.
        if pending {
            return;
        }
        self.submit(Req::Start {
            provider_id: target.key.0,
            id: target.key.1,
            trigger: target.trigger,
            review_fingerprint,
            origin: target.origin,
        });
    }

    /// Asks for `key`'s prefill. A second press while the first answer is
    /// pending must not queue a second dialog.
    fn prepare(&mut self, target: ActionTarget) {
        let key = &target.key;
        let pending = (self.busy && self.prepare_key.as_ref().is_some_and(|a| &a.key == key))
            || self.queued.iter().any(|req| {
                matches!(req, Req::Prepare { provider_id, id, .. }
                    if (provider_id, id) == (&key.0, &key.1))
            });
        if pending {
            return;
        }
        self.submit(Req::Prepare {
            provider_id: target.key.0,
            id: target.key.1,
            trigger: target.trigger,
            origin: target.origin,
        });
    }

    pub(super) fn poll(&mut self) -> FeedPoll {
        let mut out = FeedPoll {
            changed: self.expire_recent(),
            refreshed: false,
            start: None,
            started: Vec::new(),
            error: None,
            prepare_failed: None,
            pretrusted: false,
        };
        let res = match self.worker.try_recv() {
            Ok(res) => res,
            Err(TryRecvError::Disconnected) if self.busy => {
                self.busy = false;
                self.queued.clear();
                self.abandon_starts();
                self.home_in_flight = None;
                out.error = Some("The suggestions worker stopped".into());
                return out;
            }
            Err(_) => return out,
        };
        self.busy = false;
        self.home_in_flight = None;
        let user = std::mem::take(&mut self.in_flight_user);
        let in_flight_dismiss = self.in_flight_dismiss.take();
        let in_flight_batch = self.in_flight_batch.take();
        let req_kind = match &res {
            Res::Snapshot(_) => ResKind::Snapshot,
            Res::Prepared(_) => ResKind::Prepare,
            Res::Started(_) => ResKind::Start,
            Res::StartedBatch(_) => ResKind::StartBatch,
            _ => ResKind::Other,
        };
        match res {
            Res::Snapshot(Ok(snapshot))
                if self
                    .profile
                    .as_deref()
                    .zip(snapshot.profile.as_deref())
                    .is_some_and(|(shown, published)| shown != published) =>
            {
                // The daemon's store belongs to another profile: showing,
                // dismissing or preparing from it would act on the wrong one.
                self.foreign_profile = snapshot.profile;
                self.snapshot = None;
                self.abandon_starts();
                self.loaded_at = Some(std::time::Instant::now());
                out.changed = true;
            }
            Res::Snapshot(Ok(snapshot)) => {
                self.foreign_profile = None;
                let before = self.origin();
                self.snapshot = Some(snapshot);
                if before.is_some() && before != self.origin() {
                    // Work queued for the list that was replaced must not reach the new one.
                    let now = self.origin();
                    self.queued
                        .retain(|req| req.origin().is_none_or(|o| Some(o) == now.as_ref()));
                    self.dismissing.clear();
                    self.restoring.clear();
                    self.held_trust = None;
                    self.abandon_starts();
                }
                self.settle_dismissals();
                self.loaded_at = Some(std::time::Instant::now());
                out.changed = true;
            }
            Res::Prepared(Ok(prepared)) => {
                if let Some(target) = self.prepare_key.take() {
                    if self.target(&target.key) == target {
                        let start = start_for(self.snapshot.as_ref(), &target, prepared);
                        out.start = Some((target.key, start));
                    } else {
                        out.prepare_failed = Some(target.key);
                        out.error = Some("The suggestion changed. Reload and try again.".into());
                    }
                } else {
                    // A profile switch dropped the request this answers.
                    out.error = Some("Profile changed, suggestion not started".into());
                }
            }
            Res::Started(Ok(answer)) => match self.start_key.take() {
                Some(target) => out.started.push(StartReceipt {
                    target,
                    answer,
                    batch: None,
                }),
                None => {
                    out.error =
                        Some("Suggestions changed while starting. Reload to see the result.".into())
                }
            },
            Res::StartedBatch(Ok(answers)) => {
                if let Some(items) = in_flight_batch {
                    // A missing, repeated or unexpected result cannot be counted
                    // as success or used to start the remaining chunks blindly.
                    let expected: HashSet<_> = items.iter().map(|target| &target.key).collect();
                    let received: HashSet<_> = answers.iter().map(|(key, _)| key).collect();
                    let complete = expected.len() == items.len()
                        && received.len() == answers.len()
                        && expected == received
                        && self.batch.as_ref().is_some_and(|batch| {
                            items.iter().all(|target| batch.pending.contains(target))
                        });
                    if !complete {
                        self.abandon_batch();
                        out.error =
                            Some("Incomplete batch response. Reload before retrying.".into());
                    } else {
                        for (key, answer) in answers {
                            let Some(target) =
                                items.iter().find(|target| target.key == key).cloned()
                            else {
                                continue;
                            };
                            if let Some(batch) = self.batch_answer(&target, &answer) {
                                out.started.push(StartReceipt {
                                    target,
                                    answer,
                                    batch: Some(batch),
                                });
                            }
                        }
                    }
                } else {
                    out.error = Some(
                        "Suggestions changed while starting. Reload to see the result.".into(),
                    );
                }
            }
            Res::Snapshot(Err(e))
            | Res::Refreshed(Err(e))
            | Res::Prepared(Err(e))
            | Res::Started(Err(e))
            | Res::StartedBatch(Err(e))
            | Res::PreTrusted(Err(e)) => {
                let e = if matches!(req_kind, ResKind::StartBatch) {
                    if in_flight_batch.is_some() {
                        self.abandon_batch();
                        format!("Could not confirm the batch result: {e}. Reload before retrying.")
                    } else {
                        "Suggestions changed while starting. Reload to see the result.".into()
                    }
                } else if matches!(req_kind, ResKind::Start) && self.start_key.take().is_none() {
                    "Suggestions changed while starting. Reload to see the result.".into()
                } else {
                    e
                };
                if matches!(req_kind, ResKind::Prepare) {
                    out.prepare_failed = self.prepare_key.take().map(|target| target.key);
                }
                if let (ResKind::Snapshot, Some((key, dismissed, _))) =
                    (req_kind, in_flight_dismiss)
                {
                    // A failed dismiss or restore leaves the undo window as it was.
                    let pending = if dismissed {
                        &mut self.dismissing
                    } else {
                        &mut self.restoring
                    };
                    pending.retain(|k| *k != key);
                }
                if user {
                    out.error = Some(e);
                } else {
                    tracing::debug!(target: "tui.suggestions", error = %e, "suggestions reload failed");
                }
            }
            Res::DismissKept(e) => {
                // The daemon accepted it: show it from the snapshot we have and
                // open the undo window, even though the reload failed.
                if let (Some((key, dismissed, forever)), Some(snapshot)) =
                    (&in_flight_dismiss, self.snapshot.as_mut())
                {
                    if let Some(item) = snapshot
                        .items
                        .iter_mut()
                        .find(|i| (&i.provider_id, &i.id) == (&key.0, &key.1))
                    {
                        item.dismissed = *dismissed;
                        item.dismissal = dismissed.then_some(if *forever {
                            DismissScope::Item
                        } else {
                            DismissScope::Trigger
                        });
                    }
                    self.settle_dismissals();
                    out.changed = true;
                }
                if user {
                    out.error = Some(format!("Saved, but the list did not reload: {e}"));
                } else {
                    tracing::debug!(target: "tui.suggestions", error = %e, "suggestions reload failed");
                }
            }
            Res::Refreshed(Ok(())) => out.refreshed = true,
            Res::PreTrusted(Ok(())) => out.pretrusted = true,
        }
        if let Some(next) = self.queued.pop_front() {
            self.send(next, true);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, project: Option<&str>, dismissed: bool) -> Item {
        Item {
            provider_id: "p".into(),
            id: id.into(),
            title: id.into(),
            reason: "reason".into(),
            source_url: "https://example.test/x".into(),
            source_ref: format!("ref-{id}"),
            preview: "preview text".into(),
            author: None,
            project: project.map(str::to_owned),
            dismissed,
            dismissal: dismissed.then_some(DismissScope::Trigger),
            trigger: Some(format!("trigger-{id}")),
            draft: Draft {
                prompt: "do the thing".into(),
            },
            started_session: None,
            resolved_project: None,
            mapping_key: None,
            start: None,
            stale: false,
            criterion: "assigned".into(),
            auto_note: None,
        }
    }

    struct Rig {
        view: SuggestionsView,
        store: SuggestionsFeed,
    }

    /// Prefs with the Home row shown, so renders carry no notice about it.
    fn shown_prefs() -> Prefs {
        Prefs {
            sidebar: true,
            ..Prefs::default()
        }
    }

    fn view_with(items: Vec<Item>, worker: Worker<Req, Res>) -> Rig {
        let mut store = SuggestionsFeed::with_worker(worker);
        store.snapshot = Some(Snapshot {
            daemon: None,
            pre_trust: None,
            setup_offered: false,
            profile: None,
            providers: vec![Provider {
                id: "p".into(),
                name: "GitHub".into(),
                error: None,
                enabled: true,
                updated_at: Some(crate::time::Timestamp::now().as_unix_secs() - 120),
                refreshing: false,
                checks: vec![],
                sources: vec![],
                groups: None,
            }],
            items,
            prefs: shown_prefs(),
        });
        let view = SuggestionsView::new(&store);
        Rig { view, store }
    }

    fn idle_worker() -> Worker<Req, Res> {
        Worker::spawn("test-suggestions", |_| unreachable!("no request expected"))
    }

    fn press(rig: &mut Rig, code: KeyCode, mutations: bool) -> SuggestionsAction {
        press_blocked(rig, code, (!mutations).then_some(MutationBlock::ReadOnly))
    }

    fn press_blocked(
        rig: &mut Rig,
        code: KeyCode,
        block: Option<MutationBlock>,
    ) -> SuggestionsAction {
        rig.view.handle_key(
            KeyEvent::new(code, KeyModifiers::NONE),
            block,
            &mut rig.store,
            Instant::now(),
        )
    }

    fn render_text(rig: &Rig) -> String {
        render_text_blocked(rig, None)
    }

    fn render_text_blocked(rig: &Rig, block: Option<MutationBlock>) -> String {
        render_sized(rig, block, 100, 24)
    }

    fn render_sized(rig: &Rig, block: Option<MutationBlock>, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                rig.view.render(
                    frame,
                    frame.area(),
                    &Theme::default(),
                    &rig.store,
                    block,
                    None,
                )
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The rendered row holding `needle`, trimmed of the border.
    fn row<'a>(text: &'a str, needle: &str) -> &'a str {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} in {text}"))
            .trim_matches(|c: char| c == '│' || c.is_whitespace())
    }

    fn ids(rig: &Rig) -> Vec<String> {
        rig.view.order.iter().map(|k| k.1.clone()).collect()
    }

    /// Seeded results are queued before the worker thread starts and a dead
    /// worker disconnects shortly after a request, so a bounded retry loop
    /// only covers scheduling.
    fn poll_until_settled(rig: &mut Rig) -> bool {
        for _ in 0..200 {
            let mut polled = rig.store.poll();
            if rig.view.apply(&mut rig.store, &mut polled) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    fn prepared(project: Option<&str>) -> Prepared {
        Prepared {
            title: "t".into(),
            initial_prompt: "final prompt".into(),
            tool: "claude".into(),
            customized: false,
            project: project.map(|path| PreparedProject { path: path.into() }),
            extra_projects: Vec::new(),
            view: None,
            worktree: false,
            sandbox: false,
            yolo: false,
        }
    }

    #[test]
    fn start_sanitises_every_provider_string_but_keeps_prompt_newlines() {
        let hostile = |s: &str| format!("{s}\u{1b}[31m\u{202e}x");
        let mut it = item("a", Some("repo"), false);
        it.source_ref = hostile("ref");
        it.reason = hostile("why\nmore");
        it.preview = hostile("body");
        let snapshot = Snapshot {
            daemon: None,
            pre_trust: None,
            setup_offered: false,
            profile: None,
            providers: vec![Provider {
                id: "p".into(),
                name: hostile("GitHub"),
                error: None,
                enabled: true,
                updated_at: None,
                refreshing: false,
                checks: vec![],
                sources: vec![],
                groups: None,
            }],
            items: vec![it],
            prefs: shown_prefs(),
        };
        let mut prep = prepared(Some("/repo"));
        prep.title = hostile("a\nb");
        prep.initial_prompt = format!("{}\nsecond line", hostile("go"));

        let start = start_for(
            Some(&snapshot),
            &ActionTarget {
                key: ("p".into(), "a".into()),
                trigger: None,
                origin: None,
            },
            prep,
        );
        let clean = |s: &str| format!("{s}\u{fffd}[31m\u{fffd}x");
        assert_eq!(start.provider, clean("GitHub"));
        assert_eq!(start.source_ref, clean("ref"));
        assert_eq!(start.reason, clean("why\u{fffd}more"));
        assert_eq!(start.source_text.as_deref(), Some(clean("body").as_str()));
        assert_eq!(start.title, clean("a\u{fffd}b"));
        assert_eq!(
            start.initial_prompt,
            format!("{}\nsecond line", clean("go"))
        );
    }

    #[test]
    fn selection_follows_the_item_across_a_snapshot_replace() {
        let mut rig = view_with(
            vec![item("a", Some("p1"), false), item("b", Some("p2"), false)],
            idle_worker(),
        );
        press(&mut rig, KeyCode::Char('j'), true);
        assert_eq!(rig.view.selected_key().unwrap().1, "b");
        rig.store.snapshot = Some(Snapshot {
            daemon: None,
            pre_trust: None,
            setup_offered: false,
            profile: None,
            providers: vec![],
            items: vec![
                item("new", Some("p0"), false),
                item("a", Some("p1"), false),
                item("b", Some("p2"), false),
            ],
            prefs: shown_prefs(),
        });
        rig.view.sync(&rig.store);
        assert_eq!(rig.view.selected_key().unwrap().1, "b");
    }

    fn grouped_rig(worker: Worker<Req, Res>) -> Rig {
        let mut rig = view_with(
            vec![
                item("base", Some("acme/repo"), false),
                item("solo", Some("acme/repo"), false),
                item("top", Some("acme/repo"), false),
            ],
            worker,
        );
        let provider = &mut rig.store.snapshot.as_mut().unwrap().providers[0];
        provider.groups = Some(vec![crate::daemon::suggestions::Group {
            member_ids: vec!["base".into(), "top".into()],
            anchor_order: vec!["top".into(), "base".into()],
        }]);
        rig.view = SuggestionsView::new(&rig.store);
        rig
    }

    #[test]
    fn a_group_renders_at_its_best_rank_and_hidden_marks_do_not_start() {
        let mut rig = grouped_rig(idle_worker());
        assert_eq!(ids(&rig), ["top", "solo"]);
        let collapsed = render_text(&rig);
        assert!(row(&collapsed, "▸2 top").contains("top"));
        assert!(!collapsed.contains("ref-base"));
        press(&mut rig, KeyCode::Right, true);
        assert_eq!(ids(&rig), ["top", "base", "solo"]);
        let expanded = render_text(&rig);
        assert!(row(&expanded, "▾2 top").contains("top"));
        assert!(row(&expanded, "↳ base").contains("base"));
        assert!(expanded.contains("Manual start"));
        eprintln!("Collapsed group:\n{collapsed}\nExpanded group:\n{expanded}");

        press(&mut rig, KeyCode::Down, true);
        press(&mut rig, KeyCode::Char(' '), true);
        press(&mut rig, KeyCode::Left, true);
        assert_eq!(ids(&rig), ["top", "solo"]);
        press(&mut rig, KeyCode::Enter, true);
        assert_eq!(
            rig.view.notice.as_deref(),
            Some("The marked suggestions can no longer start.")
        );
        assert!(!rig.store.busy, "hidden member and anchor must not start");
    }

    #[test]
    fn cross_repo_group_keeps_its_best_rank_and_one_heading() {
        let mut items = vec![
            item("a", Some("x"), false),
            item("c", Some("x"), false),
            item("b", Some("y"), false),
            item("d", Some("y"), false),
        ];
        for (index, it) in items.iter_mut().enumerate() {
            let repo = format!("owner/{}", it.project.as_deref().unwrap());
            it.source_ref = format!("{repo}#{}", index + 1);
            it.mapping_key = Some(repo);
        }
        let mut rig = view_with(items, idle_worker());
        rig.store.snapshot.as_mut().unwrap().providers[0].groups =
            Some(vec![crate::daemon::suggestions::Group {
                member_ids: vec!["a".into(), "b".into()],
                anchor_order: vec!["b".into(), "a".into()],
            }]);
        rig.view = SuggestionsView::new(&rig.store);
        assert_eq!(ids(&rig), ["b", "d", "c"]);
        press(&mut rig, KeyCode::Right, true);
        assert_eq!(ids(&rig), ["b", "a", "d", "c"]);
        let text = render_sized(&rig, None, 100, 36);
        assert_eq!(text.matches("▾ y").count(), 1, "{text}");
        assert_eq!(text.matches("▾ x").count(), 1, "{text}");
        assert!(row(&text, "↳ a").contains("owner/x#1"), "{text}");
    }

    #[test]
    fn prepare_keeps_its_member_and_occurrence_when_the_anchor_changes() {
        let (sent, received) = std::sync::mpsc::channel();
        let worker = Worker::spawn("group-prepare", move |req| {
            let Req::Prepare { id, trigger, .. } = req else {
                panic!("unexpected request")
            };
            sent.send((id, trigger)).unwrap();
            Res::Prepared(Ok(prepared(Some("/repo"))))
        });
        let mut rig = grouped_rig(worker);
        rig.store.snapshot.as_mut().unwrap().profile = Some("work".into());
        press(&mut rig, KeyCode::Char('e'), true);
        assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("top".into(), Some("trigger-top".into()))
        );
        rig.store.snapshot.as_mut().unwrap().providers[0]
            .groups
            .as_mut()
            .unwrap()[0]
            .anchor_order = vec!["base".into(), "top".into()];
        rig.view.sync(&rig.store);
        assert_eq!(rig.view.selected_key().unwrap().1, "top");
        assert_eq!(ids(&rig), ["base", "top", "solo"]);
        assert!(poll_until_settled(&mut rig));
        let start = rig.view.take_prepared().unwrap();
        let origin = start.suggestion.unwrap();
        assert_eq!(origin.id, "top");
        assert_eq!(origin.profile.as_deref(), Some("work"));
        assert_eq!(start.suggestion_trigger.as_deref(), Some("trigger-top"));
    }

    #[test]
    fn mutating_keys_are_refused_when_read_only() {
        let mut rig = view_with(vec![item("a", None, false)], idle_worker());
        press(&mut rig, KeyCode::Char('z'), false);
        assert!(!rig.store.busy);
        assert!(rig.view.error.is_some());
    }

    fn started(id: &str, status: &str) -> Option<Started> {
        Some(Started {
            id: id.into(),
            status: status.into(),
            archived: false,
            initial_prompt: None,
            started_via: None,
        })
    }

    #[test]
    fn a_started_item_opens_its_session_and_start_another_does_not_link() {
        let mut linked = item("a", Some("repo"), false);
        linked.started_session = started("sess-1", "Running");
        let worker = Worker::seeded_for_test("t", Res::Prepared(Ok(prepared(Some("/repo")))));
        let mut rig = view_with(vec![linked], worker);
        assert!(render_text(&rig).contains("Session running"));
        let SuggestionsAction::OpenSession(id) = press(&mut rig, KeyCode::Enter, true) else {
            panic!("expected the linked session to open");
        };
        assert_eq!(id, "sess-1");

        press(&mut rig, KeyCode::Char('N'), true);
        assert!(poll_until_settled(&mut rig));
        let start = rig.view.take_prepared().expect("the prefill is ready");
        assert!(start.suggestion.is_none());
    }

    #[test]
    fn a_plain_start_carries_the_suggestion_reference() {
        let worker = Worker::seeded_for_test("t", Res::Prepared(Ok(prepared(Some("/repo")))));
        let mut rig = view_with(vec![item("a", Some("repo"), false)], worker);
        press(&mut rig, KeyCode::Char('e'), true);
        assert!(poll_until_settled(&mut rig));
        let start = rig.view.take_prepared().expect("the prefill is ready");
        let origin = start.suggestion.unwrap();
        assert_eq!(
            (origin.provider_id.as_str(), origin.id.as_str()),
            ("p", "a")
        );
    }

    fn blocked_rig(code: &str) -> Rig {
        let mut started = item("a", None, false);
        started.started_session = Some(Started {
            id: "s1".into(),
            status: "Idle".into(),
            archived: false,
            initial_prompt: None,
            started_via: Some("start".into()),
        });
        let mut rig = view_with(vec![started], idle_worker());
        rig.store.blocked_prompts.insert(
            "s1".into(),
            (
                "Claude Code is asking whether to trust this folder.".into(),
                Some(code.into()),
            ),
        );
        rig
    }

    #[test]
    fn an_untrusted_folder_offers_pre_trust_then_try_again() {
        let mut rig = blocked_rig("agent_folder_not_trusted");
        let text = render_text(&rig);
        assert!(text.contains("Prompt not typed"), "{text}");
        assert!(text.contains("t turn on pre-trust"), "{text}");
        assert!(
            text.contains("asking whether to trust this folder"),
            "{text}"
        );
        assert!(matches!(
            press(&mut rig, KeyCode::Char('t'), false),
            SuggestionsAction::Continue
        ));
        assert!(matches!(
            press(&mut rig, KeyCode::Char('t'), true),
            SuggestionsAction::TurnOnPreTrust
        ));

        rig.view.pretrusted = true;
        assert!(render_text(&rig).contains("Enter tries again"));
        let key = ("p".to_string(), "a".to_string());
        assert!(matches!(
            press(&mut rig, KeyCode::Enter, true),
            SuggestionsAction::TryAgain(k, s) if k.key == key && s == "s1"
        ));
    }

    #[test]
    fn a_session_not_made_by_one_click_start_stale_or_refused_trust_is_opened_not_retried() {
        let mut rig = blocked_rig("agent_folder_not_trusted");
        rig.view.pretrusted = true;
        for (via, stale, code) in [
            (None, false, FOLDER_NOT_TRUSTED),
            (Some("wizard"), false, FOLDER_NOT_TRUSTED),
            (Some("start"), true, FOLDER_NOT_TRUSTED),
            (Some("start"), false, FOLDER_TRUST_REFUSED),
        ] {
            rig.store.blocked_prompts.get_mut("s1").unwrap().1 = Some(code.into());
            let item = &mut rig.store.snapshot.as_mut().unwrap().items[0];
            item.stale = stale;
            item.started_session.as_mut().unwrap().started_via = via.map(Into::into);
            let text = render_text(&rig);
            assert!(text.contains("trust the folder in the Session"), "{text}");
            assert!(!text.contains("Enter tries again"), "{text}");
            assert!(
                text.contains("↵ open") && !text.contains("↵ try again"),
                "{text}"
            );
            assert!(matches!(
                press(&mut rig, KeyCode::Enter, true),
                SuggestionsAction::OpenSession(s) if s == "s1"
            ));
        }
    }

    fn dismissed_snapshot(rig: &mut Rig, dismissed: bool) {
        rig.store.snapshot = Some(Snapshot {
            daemon: None,
            pre_trust: None,
            setup_offered: false,
            profile: None,
            providers: vec![],
            items: vec![item("a", None, dismissed)],
            prefs: shown_prefs(),
        });
    }

    #[test]
    fn a_failed_restore_keeps_the_undo_window() {
        let worker = Worker::seeded_for_test("t", Res::Snapshot(Err("boom".into())));
        let mut rig = view_with(vec![item("a", None, true)], worker);
        let key = ("p".to_string(), "a".to_string());
        rig.store
            .recent
            .push((key.clone(), std::time::Instant::now()));
        rig.view.sync(&rig.store);
        rig.store.restoring.push(key.clone());
        rig.store.busy = true;
        rig.store.in_flight_user = true;
        rig.store.in_flight_dismiss = Some((key.clone(), false, false));
        let mut failed = FeedPoll {
            changed: false,
            refreshed: false,
            start: None,
            started: Vec::new(),
            error: None,
            prepare_failed: None,
            pretrusted: false,
        };
        for _ in 0..200 {
            failed = rig.store.poll();
            if failed.error.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(failed.error.as_deref(), Some("boom"));
        assert_eq!(
            rig.store.recent.len(),
            1,
            "an API hiccup does not lose the undo"
        );
        assert!(rig.store.restoring.is_empty());
        assert_eq!(ids(&rig), ["a"]);

        rig.store.restoring.push(key);
        dismissed_snapshot(&mut rig, false);
        rig.store.settle_dismissals();
        assert!(
            rig.store.recent.is_empty(),
            "dropped once the restore succeeded"
        );
    }

    #[test]
    fn an_accepted_dismiss_enters_the_undo_window_even_if_the_reload_fails() {
        let worker = Worker::seeded_for_test("t", Res::DismissKept("offline".into()));
        let mut rig = view_with(vec![item("a", None, false)], worker);
        let key = ("p".to_string(), "a".to_string());
        rig.store.dismissing.push(key.clone());
        rig.store.busy = true;
        rig.store.in_flight_user = true;
        rig.store.in_flight_dismiss = Some((key.clone(), true, false));
        let mut polled = rig.store.poll();
        for _ in 0..200 {
            if polled.error.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            polled = rig.store.poll();
        }
        assert!(polled.changed);
        assert!(polled.error.unwrap().contains("did not reload: offline"));
        assert!(rig.store.is_recent(&key), "the undo is offered");
        assert!(rig.store.dismissing.is_empty());
        rig.view.sync(&rig.store);
        assert_eq!(ids(&rig), ["a"], "listed while the undo window runs");
    }

    #[test]
    fn start_answers_follow_the_daemons_typed_outcomes() {
        use serde_json::json;
        let hooks = json!({
            "error": "hooks_need_trust",
            "commands": { "on_create": ["make setup"], "on_launch": [], "on_destroy": [] },
            "needs_mcp_trust": true,
            "mcp_summaries": ["github: npx server"],
            "review_fingerprint": { "project_path": "/repo", "hooks": "abc" },
        });
        let cases = [
            (
                201,
                json!({ "session_id": "s1", "title": "T" }),
                StartAnswer::Started {
                    session_id: "s1".into(),
                    title: "T".into(),
                },
            ),
            (
                409,
                json!({ "error": "already_started", "session_id": "s2" }),
                StartAnswer::AlreadyStarted(Some("s2".into())),
            ),
            (
                409,
                json!({ "error": "already_started", "session_id": null }),
                StartAnswer::AlreadyStarted(None),
            ),
            (
                409,
                hooks,
                StartAnswer::NeedsTrust {
                    commands: vec!["on create: make setup".into()],
                    mcp_summaries: vec!["github: npx server".into()],
                    fingerprint: json!({ "project_path": "/repo", "hooks": "abc" }),
                },
            ),
            (
                409,
                json!({ "error": "trust_changed" }),
                StartAnswer::TrustChanged,
            ),
            (
                400,
                json!({ "error": "no_project" }),
                StartAnswer::NoProject,
            ),
            (
                422,
                json!({ "error": "start_failed", "reason": "Docker isn't running", "hint": "Start it." }),
                StartAnswer::Failed("Docker isn't running Start it.".into()),
            ),
            (
                409,
                json!({ "error": "profile_mismatch", "message": "This Daemon serves profile" }),
                StartAnswer::Failed(ORIGIN_CHANGED.into()),
            ),
            (
                400,
                json!({ "error": "stale" }),
                StartAnswer::Failed("That suggestion is no longer open. Reload with r.".into()),
            ),
        ];
        for (status, body, expected) in cases {
            assert_eq!(start_answer(status, &body), expected, "{body}");
        }
    }

    #[test]
    fn a_refused_profile_reads_as_a_changed_list() {
        let refused = |code| crate::daemon::DaemonClientError::Status {
            status: reqwest::StatusCode::CONFLICT,
            code,
            body: "This Daemon serves profile \"a\"".into(),
            truncated: false,
        };
        assert_eq!(
            refusal(refused(Some(crate::daemon::ApiErrorCode::ProfileMismatch))),
            ORIGIN_CHANGED
        );
        assert_ne!(refusal(refused(None)), ORIGIN_CHANGED);
    }

    #[test]
    fn the_pane_shows_the_prompt_and_yolo_the_daemon_resolved() {
        let mut resolved = item("a", Some("repo"), false);
        resolved.start = Some(crate::daemon::suggestions::ItemStart {
            agent: "claude".into(),
            view: "terminal".into(),
            worktree: false,
            sandbox: false,
            yolo: true,
            prompt: Some("review PR 42".into()),
        });
        let mut unresolved = item("b", Some("repo"), false);
        unresolved.start =
            resolved
                .start
                .clone()
                .map(|start| crate::daemon::suggestions::ItemStart {
                    yolo: false,
                    prompt: None,
                    ..start
                });
        let rig = view_with(vec![resolved, unresolved], idle_worker());
        let item = |id: &str| rig.store.item(&("p".into(), id.into())).unwrap();
        assert_eq!(rig.store.effective_prompt(item("a")), "review PR 42");
        assert!(rig.store.preset_line(item("a")).unwrap().ends_with("yolo"));
        assert!(rig
            .store
            .effective_prompt(item("b"))
            .starts_with("Not sent: the expanded prompt exceeds"));
        assert!(!rig.store.preset_line(item("b")).unwrap().contains("yolo"));
    }

    #[test]
    fn a_stale_item_cannot_start_and_says_why() {
        let mut stale = item("a", None, false);
        stale.stale = true;
        let mut rig = view_with(vec![stale], idle_worker());
        assert!(matches!(
            press(&mut rig, KeyCode::Enter, true),
            SuggestionsAction::Continue
        ));
        assert!(!rig.store.busy, "no prepare was sent");
        assert!(render_text(&rig).contains("No longer open at the source"));
    }

    #[test]
    fn a_failed_prepare_stays_on_its_row() {
        let worker =
            Worker::seeded_for_test("t", Res::Prepared(Err("branch already exists".into())));
        let mut rig = view_with(vec![item("a", Some("repo"), false)], worker);
        rig.store.in_flight_user = true;
        press(&mut rig, KeyCode::Char('e'), true);
        assert!(poll_until_settled(&mut rig));
        assert!(
            rig.view.error.is_none(),
            "the failure is on the row, not the footer"
        );
        assert!(render_text(&rig).contains("Couldn't start: branch already exists"));
        assert!(rig.store.failed.is_some());
    }

    #[test]
    fn a_prepare_answered_after_a_profile_switch_reports_instead_of_vanishing() {
        let worker = Worker::seeded_for_test("t", Res::Prepared(Ok(prepared(Some("/repo")))));
        let mut rig = view_with(vec![item("a", Some("repo"), false)], worker);
        rig.store.profile = Some("default".into());
        press(&mut rig, KeyCode::Enter, true);
        rig.store.set_profile(Some("work".into()));
        assert!(poll_until_settled(&mut rig));
        assert!(rig.view.prepared.is_none());
        assert!(render_text(&rig).contains("Profile changed, suggestion not started"));
    }

    #[test]
    fn a_prepare_answer_opens_only_for_the_row_still_preparing_in_its_own_mode() {
        for a_fails in [false, true] {
            let (gate_tx, gate) = std::sync::mpsc::channel::<()>();
            let worker = Worker::spawn("t", move |req| {
                gate.recv().expect("test releases each prepare answer");
                match req {
                    Req::Prepare { id, .. } if id == "a" && a_fails => {
                        Res::Prepared(Err("a failed".into()))
                    }
                    Req::Prepare { .. } => Res::Prepared(Ok(prepared(Some("/repo")))),
                    _ => unreachable!("only prepares expected"),
                }
            });
            let mut rig = view_with(
                vec![
                    item("a", Some("repo"), false),
                    item("b", Some("repo"), false),
                ],
                worker,
            );
            press(&mut rig, KeyCode::Char('e'), true);
            press(&mut rig, KeyCode::Char('j'), true);
            press(&mut rig, KeyCode::Char('N'), true);

            let mut opened = Vec::new();
            for _ in 0..2 {
                // Each answer moves the prepare in flight on: a to b, then b to none.
                let before = rig.store.prepare_key.clone();
                gate_tx.send(()).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while rig.store.prepare_key == before {
                    assert!(std::time::Instant::now() < deadline, "{a_fails}: no answer");
                    let mut polled = rig.store.poll();
                    rig.view.apply(&mut rig.store, &mut polled);
                    opened.extend(rig.view.take_prepared());
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            let [start] = opened.as_slice() else {
                panic!("{a_fails}: one dialog expected, got {}", opened.len());
            };
            assert_eq!(start.source_ref, "ref-b", "{a_fails}");
            assert!(start.suggestion.is_none(), "{a_fails}: b opens as New");
            assert!(
                rig.store.failed.is_none(),
                "{a_fails}: a's error is not b's"
            );
        }
    }

    #[test]
    fn read_only_and_offline_explain_themselves_and_still_allow_open() {
        let mut linked = item("a", None, false);
        linked.started_session = started("sess-1", "Idle");
        let mut rig = view_with(vec![item("b", None, false), linked], idle_worker());
        for (block, note) in [
            (
                MutationBlock::ReadOnly,
                "Read-only daemon: you can browse, not start or dismiss.",
            ),
            (
                MutationBlock::Offline,
                "Disconnected. Suggestions show from the last fetch; reconnect to start one.",
            ),
        ] {
            assert!(render_text_blocked(&rig, Some(block)).contains(note));
            let SuggestionsAction::Continue = press_blocked(&mut rig, KeyCode::Enter, Some(block))
            else {
                panic!("Start must be refused");
            };
            assert_eq!(rig.view.error.as_deref(), Some(note));
            assert!(!rig.store.busy);
        }
        press(&mut rig, KeyCode::Char('j'), true);
        let SuggestionsAction::OpenSession(id) =
            press_blocked(&mut rig, KeyCode::Enter, Some(MutationBlock::Offline))
        else {
            panic!("a linked session still opens");
        };
        assert_eq!(id, "sess-1");
    }

    #[test]
    fn provider_text_is_plain_in_every_row_and_line() {
        let hostile = "\u{1b}[31mred\u{1b}[0m\u{202e}live\u{7}";
        let mut bad = item("a", Some("repo"), false);
        bad.title = format!("T {hostile}");
        bad.reason = format!("R {hostile}");
        bad.project = Some(format!("P {hostile}"));
        let mut rig = view_with(vec![bad], idle_worker());
        let provider = &mut rig.store.snapshot.as_mut().unwrap().providers[0];
        provider.name = format!("N {hostile}");
        provider.error = Some(format!("E {hostile}"));
        let text = render_text(&rig);
        assert!(text.contains("T \u{fffd}[31mred"), "{text}");
        for bad in ['\u{1b}', '\u{202e}', '\u{7}'] {
            assert!(!text.contains(bad), "{bad:?} reached the terminal: {text}");
        }
    }

    #[test]
    fn the_home_feed_never_offers_a_stale_item() {
        let mut stale = item("old", None, false);
        stale.stale = true;
        let rig = view_with(vec![item("fresh", None, false), stale], idle_worker());
        assert_eq!(rig.store.keys(), [("p".to_string(), "fresh".to_string())]);
    }

    #[test]
    fn failed_request_keeps_the_last_snapshot() {
        let worker = Worker::seeded_for_test("t", Res::Snapshot(Err("daemon down".into())));
        let mut rig = view_with(vec![item("a", None, false)], worker);
        rig.store.reload();
        assert!(poll_until_settled(&mut rig));
        assert_eq!(rig.view.error.as_deref(), Some("daemon down"));
        assert_eq!(ids(&rig), ["a"]);
    }

    #[test]
    fn z_hides_this_trigger_and_x_hides_the_item_for_good() {
        let (sink, requests) = std::sync::mpsc::channel();
        let snapshot = || {
            serde_json::json!({
                "providers": [{ "id": "p", "name": "GitHub" }],
                "items": [{
                    "provider_id": "p", "id": "a", "title": "a", "reason": "r",
                    "source_url": "https://example.test/a", "source_ref": "#a",
                    "preview": "", "trigger": "t1", "draft": { "prompt": "x" }
                }],
            })
        };
        let mut store = SuggestionsFeed::recording_for_test(snapshot(), sink);
        store.set_snapshot_for_test(snapshot());
        let mut view = SuggestionsView::new(&store);
        let press = |view: &mut SuggestionsView, store: &mut SuggestionsFeed, key: KeyCode| {
            view.handle_key(
                KeyEvent::new(key, KeyModifiers::NONE),
                None,
                store,
                Instant::now(),
            );
        };
        let timeout = std::time::Duration::from_secs(5);
        press(&mut view, &mut store, KeyCode::Char('z'));
        assert_eq!(
            requests.recv_timeout(timeout).unwrap(),
            "dismiss p/a true on t1",
            "the occurrence the list showed travels with the dismissal"
        );
        // Let the answer land so the next key is not queued behind it.
        let deadline = std::time::Instant::now() + timeout;
        while store.is_busy_for_test() {
            assert!(std::time::Instant::now() < deadline);
            store.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        press(&mut view, &mut store, KeyCode::Char('X'));
        assert!(requests.try_recv().is_err(), "one X only asks");
        assert!(
            view.notice.as_deref().is_some_and(|n| n.contains("Enter")),
            "{:?}",
            view.notice
        );
        press(&mut view, &mut store, KeyCode::Enter);
        assert_eq!(
            requests.recv_timeout(timeout).unwrap(),
            "dismiss forever p/a"
        );
    }

    /// One suggestion, listed under a daemon and profile, recording what it asks for.
    fn forever_rig(
        stale: bool,
    ) -> (
        SuggestionsView,
        SuggestionsFeed,
        std::sync::mpsc::Receiver<String>,
    ) {
        let (sink, requests) = std::sync::mpsc::channel();
        let snapshot = serde_json::json!({
            "providers": [{ "id": "p", "name": "GitHub" }],
            "items": [{
                "provider_id": "p", "id": "a", "title": "a", "reason": "r",
                "source_url": "https://example.test/a", "source_ref": "#a",
                "preview": "", "draft": { "prompt": "x" }, "stale": stale
            }],
        });
        let mut store = SuggestionsFeed::recording_for_test(snapshot.clone(), sink);
        store.set_snapshot_for_test(snapshot);
        let view = SuggestionsView::new(&store);
        (view, store, requests)
    }

    #[test]
    fn a_held_x_never_confirms_dismissing_forever() {
        let (mut view, mut store, requests) = forever_rig(false);
        let x = KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE);
        let at = Instant::now();
        // Auto-repeat reports ordinary presses, however long the terminal's repeat
        // delay is; only the Enter that follows starts a dismissal.
        for gap in [30, 900, 1500] {
            view.handle_key(x, None, &mut store, at + Duration::from_millis(gap));
        }
        assert!(requests.try_recv().is_err(), "a held X only asks");
        assert!(view.forever_pending.is_some());
        view.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            None,
            &mut store,
            at + Duration::from_millis(1600),
        );
        assert_eq!(
            requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            "dismiss forever p/a"
        );
    }

    #[test]
    fn a_forgotten_ask_expires_before_enter_can_confirm_it() {
        let (mut view, mut store, requests) = forever_rig(true);
        let at = Instant::now();
        view.handle_key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            None,
            &mut store,
            at,
        );
        view.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            None,
            &mut store,
            at + FOREVER_ARM_TTL,
        );
        assert!(requests.try_recv().is_err(), "the ask expired");
        assert!(view.forever_pending.is_none());
    }

    #[test]
    fn view_shows_prompt_and_preview_as_plain_text() {
        let mut hostile = item("a", Some("repo"), false);
        hostile.draft.prompt = "run \u{1b}[31mrm -rf\u{1b}[0m now".into();
        let rig = view_with(vec![hostile], idle_worker());
        let text = render_text(&rig);
        assert!(row(&text, "› a").ends_with(" ref-a"), "{text}");
        for expected in [
            "reason · repo",
            "Source text",
            "preview text",
            "Prompt",
            "run \u{fffd}[31mrm -rf\u{fffd}[0m now",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn a_created_session_links_its_item_at_once_and_reloads() {
        let (sink, requests) = std::sync::mpsc::channel();
        let mut store = SuggestionsFeed::recording_for_test(
            serde_json::json!({
                "providers": [{ "id": "p", "name": "GitHub" }],
                "items": [{
                    "provider_id": "p", "id": "a", "title": "A", "reason": "r",
                    "source_url": "https://example.test/a", "source_ref": "#a",
                    "preview": "", "draft": { "prompt": "x" }
                }],
            }),
            sink,
        );
        store.set_snapshot_for_test(serde_json::json!({
            "providers": [{ "id": "p", "name": "GitHub" }],
            "items": [{
                "provider_id": "p", "id": "a", "title": "A", "reason": "r",
                "source_url": "https://example.test/a", "source_ref": "#a",
                "preview": "", "draft": { "prompt": "x" }
            }],
        }));
        let key = ("p".to_string(), "a".to_string());
        assert_eq!(store.started_session_for_test(&key), None);
        store.link_started(&key, "sess-1");
        assert_eq!(
            store.started_session_for_test(&key).as_deref(),
            Some("sess-1")
        );
        assert_eq!(
            requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            "load"
        );
    }

    #[test]
    fn a_snapshot_of_another_profile_is_not_shown_and_says_so() {
        let published = |profile: &str| Snapshot {
            daemon: None,
            pre_trust: None,
            setup_offered: false,
            profile: Some(profile.into()),
            providers: vec![],
            items: vec![item("a", None, false)],
            prefs: shown_prefs(),
        };
        let worker = Worker::seeded_for_test("t", Res::Snapshot(Ok(published("default"))));
        let mut rig = view_with(vec![], worker);
        rig.store.snapshot = None;
        rig.store.set_profile(Some("work".into()));
        rig.store.busy = true;
        let mut polled = rig.store.poll();
        for _ in 0..200 {
            if polled.changed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            polled = rig.store.poll();
        }
        assert!(
            rig.store.snapshot.is_none(),
            "the other profile's items are not kept"
        );
        assert!(render_text(&rig).contains("published under profile default"));

        // The same profile is shown.
        rig.store.busy = false;
        rig.store.set_profile(Some("default".into()));
        assert!(rig.store.foreign_profile.is_none());
    }

    #[test]
    fn any_profile_change_drops_the_snapshot_and_a_pending_prepare() {
        let mut rig = view_with(
            vec![item("a", None, false)],
            Worker::seeded_for_test("t", Res::Snapshot(Err("x".into()))),
        );
        rig.store.prepare_key = Some(rig.store.target(&("t".into(), "a".into())));
        rig.store.snapshot.as_mut().unwrap().profile = Some("default".into());
        rig.store.profile = Some("default".into());
        rig.store.set_profile(Some("work".into()));
        assert!(rig.store.snapshot.is_none());
        assert!(rig.store.prepare_key.is_none());
    }

    #[test]
    fn a_queued_dismiss_is_dropped_when_the_list_reloads_from_another_origin() {
        let (sink, seen) = std::sync::mpsc::channel();
        let worker = Worker::spawn("t", move |req| match req {
            Req::Load => {
                sink.send("load".to_string())
                    .expect("test observes the reload");
                Res::Snapshot(Ok(Snapshot {
                    daemon: Some("http://b".into()),
                    pre_trust: None,
                    setup_offered: false,
                    profile: Some("B".into()),
                    providers: Vec::new(),
                    items: vec![item("a", None, false)],
                    prefs: shown_prefs(),
                }))
            }
            _ => {
                sink.send("mutation".to_string())
                    .expect("test observes an unexpected mutation");
                Res::Refreshed(Ok(()))
            }
        });
        let mut rig = view_with(vec![item("a", None, false)], worker);
        let snapshot = rig.store.snapshot.as_mut().unwrap();
        snapshot.daemon = Some("http://a".into());
        snapshot.profile = Some("A".into());
        rig.store.reload();
        press(&mut rig, KeyCode::Char('z'), true);
        assert!(poll_until_settled(&mut rig));
        assert!(rig.store.queued.is_empty());
        assert!(rig.store.dismissing.is_empty());
        assert!(!rig.store.is_busy_for_test());
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), ["load"]);
    }

    /// Hold a real worker request until the test supplies its reply: transitions
    /// and further keypresses therefore happen before the first result.
    fn held_starts() -> (
        Rig,
        std::sync::mpsc::Receiver<Req>,
        std::sync::mpsc::Sender<Res>,
    ) {
        let (seen, requests) = std::sync::mpsc::channel();
        let (answers, reply) = std::sync::mpsc::channel();
        let worker = Worker::spawn("held-starts", move |req| {
            let closed = failed(&req, "fixture closed".into());
            if seen.send(req).is_err() {
                return closed;
            }
            match reply.recv_timeout(Duration::from_secs(5)) {
                Ok(response) => response,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => closed,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("fixture reply timed out")
                }
            }
        });
        let mut rig = view_with(vec![item("a", None, false), item("b", None, false)], worker);
        // A legacy daemon may not name the publishing profile, so an A→B→A
        // change can leave exactly the same item visible throughout.
        rig.store.set_profile(Some("A".into()));
        (rig, requests, answers)
    }

    fn next_start_result(store: &mut SuggestionsFeed) -> FeedPoll {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let polled = store.poll();
            if polled.changed || !polled.started.is_empty() || polled.error.is_some() || !store.busy
            {
                return polled;
            }
            assert!(Instant::now() < deadline, "worker result did not arrive");
            std::thread::yield_now();
        }
    }

    fn reply_started(id: &str) -> StartAnswer {
        StartAnswer::Started {
            session_id: id.into(),
            title: id.into(),
        }
    }

    fn round_trip_profile(store: &mut SuggestionsFeed) {
        store.set_profile(Some("B".into()));
        store.set_profile(Some("A".into()));
    }

    #[test]
    fn profile_round_trip_discards_the_old_batch_even_for_the_same_target() {
        let (mut rig, requests, answers) = held_starts();
        let key = ("p".into(), "a".into());
        let target = rig.store.target(&key);
        rig.store.start_batch(vec![target.clone()]);
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));

        round_trip_profile(&mut rig.store);
        assert!(rig.store.target(&key) == target, "same visible occurrence");
        rig.store.start_batch(vec![target.clone()]);
        answers
            .send(Res::StartedBatch(Ok(vec![(key, reply_started("old"))])))
            .unwrap();
        let old = next_start_result(&mut rig.store);
        assert!(
            old.started.is_empty(),
            "old batch result attributed to the new batch"
        );
        assert!(rig
            .store
            .batch
            .as_ref()
            .is_some_and(|batch| batch.pending == [target]));
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
    }

    #[test]
    fn a_second_batch_keeps_its_marks_until_the_first_settles() {
        let (mut rig, requests, answers) = held_starts();
        press(&mut rig, KeyCode::Char(' '), true);
        press(&mut rig, KeyCode::Enter, true);
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
        press(&mut rig, KeyCode::Down, true);
        press(&mut rig, KeyCode::Char(' '), true);
        press(&mut rig, KeyCode::Enter, true);
        assert_eq!(rig.view.marked.len(), 1, "disjoint marks were lost");
        assert_eq!(rig.view.marked[0].key.1, "b");
        assert_eq!(rig.store.batch.as_ref().unwrap().pending[0].key.1, "a");
        assert!(!rig
            .store
            .queued
            .iter()
            .any(|req| matches!(req, Req::StartBatch { .. })));
        answers
            .send(Res::StartedBatch(Ok(vec![(
                ("p".into(), "a".into()),
                reply_started("first"),
            )])))
            .unwrap();
        let first = next_start_result(&mut rig.store);
        assert_eq!(first.started.len(), 1);
        assert_eq!(
            first.started[0].batch.as_ref().unwrap().summary.as_deref(),
            Some("Started 1.")
        );
        press(&mut rig, KeyCode::Enter, true);
        let Req::StartBatch { items, .. } = requests.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected second batch")
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key.1, "b");
        assert!(rig.view.marked.is_empty());
    }

    #[test]
    fn a_cancelled_batch_transport_error_cannot_erase_the_new_batch() {
        let (mut rig, requests, answers) = held_starts();
        let target = rig.store.target(&("p".into(), "a".into()));
        rig.store.start_batch(vec![target.clone()]);
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
        round_trip_profile(&mut rig.store);
        rig.store.start_batch(vec![target.clone()]);
        answers
            .send(Res::StartedBatch(Err("connection lost".into())))
            .unwrap();
        let old = next_start_result(&mut rig.store);
        assert!(old.started.is_empty());
        assert!(
            rig.store
                .batch
                .as_ref()
                .is_some_and(|batch| batch.pending == [target]),
            "the stale transport error erased the new batch"
        );
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
    }

    #[test]
    fn profile_round_trip_discards_the_old_single_start() {
        let (mut rig, requests, answers) = held_starts();
        let key = ("p".into(), "a".into());
        rig.store.start(key.clone());
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::Start { .. }
        ));
        round_trip_profile(&mut rig.store);
        rig.store.start(key);
        answers
            .send(Res::Started(Ok(reply_started("old"))))
            .unwrap();
        let old = next_start_result(&mut rig.store);
        assert!(
            old.started.is_empty(),
            "old individual result attributed after profile round trip"
        );
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::Start { .. }
        ));
    }

    #[test]
    fn an_individual_transport_error_does_not_consume_a_batch_item() {
        let (mut rig, requests, answers) = held_starts();
        let key = ("p".into(), "a".into());
        rig.store.start(key.clone());
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::Start { .. }
        ));
        let target = rig.store.target(&key);
        rig.store.start_batch(vec![target.clone()]);
        answers
            .send(Res::Started(Err("connection lost".into())))
            .unwrap();
        let first = next_start_result(&mut rig.store);
        assert!(first.error.is_some());
        assert!(
            rig.store
                .batch
                .as_ref()
                .is_some_and(|batch| batch.pending == [target]),
            "the individual error consumed the independently queued batch item"
        );
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
    }

    #[test]
    fn foreign_snapshot_cancels_the_batch_waiting_behind_it() {
        let (mut rig, requests, answers) = held_starts();
        rig.store.reload();
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::Load
        ));
        let target = rig.store.target(&("p".into(), "a".into()));
        rig.store.start_batch(vec![target]);
        let mut foreign = rig.store.snapshot.clone().unwrap();
        foreign.profile = Some("B".into());
        answers.send(Res::Snapshot(Ok(foreign))).unwrap();
        let reply = next_start_result(&mut rig.store);
        assert!(reply.changed);
        assert!(rig.store.snapshot.is_none());
        assert!(rig.store.batch.is_none());
        assert!(rig.store.queued.is_empty());
        assert!(!rig.store.busy, "must not dispatch a stale chunk");
    }

    #[test]
    fn a_profile_switch_cannot_start_a_row_from_a_dropped_snapshot() {
        let (mut rig, _requests, _answers) = held_starts();
        rig.store.snapshot.as_mut().unwrap().profile = Some("A".into());
        rig.store.set_profile(Some("B".into()));
        assert!(rig.store.snapshot.is_none());
        assert!(
            rig.view.selected_key().is_some(),
            "view has not yet synchronized"
        );
        press(&mut rig, KeyCode::Enter, true);
        assert!(!rig.store.busy, "no unbound Start from the old row");
        press(&mut rig, KeyCode::Char('e'), true);
        assert!(!rig.store.busy, "no unbound Prepare from the old row");
    }

    #[test]
    fn an_individual_success_cannot_be_tallied_for_a_batch_with_the_same_key() {
        let (mut rig, requests, answers) = held_starts();
        let key = ("p".into(), "a".into());
        rig.store.start(key.clone());
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::Start { .. }
        ));
        let target = rig.store.target(&key);
        rig.store.start_batch(vec![target.clone()]);
        answers
            .send(Res::Started(Ok(reply_started("single"))))
            .unwrap();
        let first = next_start_result(&mut rig.store);
        assert_eq!(first.started.len(), 1);
        assert!(first.started[0].batch.is_none());
        assert!(rig
            .store
            .batch
            .as_ref()
            .is_some_and(|batch| batch.pending == [target]));
        assert!(matches!(
            requests.recv_timeout(Duration::from_secs(5)).unwrap(),
            Req::StartBatch { .. }
        ));
        answers
            .send(Res::StartedBatch(Ok(vec![(key, reply_started("batch"))])))
            .unwrap();
        let second = next_start_result(&mut rig.store);
        assert_eq!(second.started.len(), 1);
        assert_eq!(
            second.started[0].batch.as_ref().unwrap().summary.as_deref(),
            Some("Started 1.")
        );
        assert!(rig.store.batch.is_none());
    }

    #[test]
    fn an_incomplete_batch_response_never_emits_partial_results_or_dispatches_the_next_chunk() {
        let (mut rig, requests, answers) = held_starts();
        let targets = (0..=MAX_START_BATCH)
            .map(|index| rig.store.target(&("p".into(), index.to_string())))
            .collect();
        rig.store.start_batch(targets);
        let Req::StartBatch { items, .. } = requests.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected first chunk")
        };
        assert_eq!(items.len(), MAX_START_BATCH);
        answers
            .send(Res::StartedBatch(Ok(vec![(
                items[0].key.clone(),
                reply_started("partial"),
            )])))
            .unwrap();
        let first = next_start_result(&mut rig.store);
        assert!(first.started.is_empty());
        assert!(first
            .error
            .as_deref()
            .is_some_and(|message| message.contains("Incomplete batch response")));
        assert!(rig.store.batch.is_none());
        assert!(rig.store.queued.is_empty());
        assert!(!rig.store.busy);
    }

    #[test]
    fn a_request_is_refused_by_another_daemon_or_profile_but_not_by_its_own() {
        let origin = Origin {
            daemon: Some("http://a".into()),
            profile: Some("A".into()),
        };
        assert!(origin_error(&origin, "http://a", Some("A")).is_none());
        assert!(origin_error(&origin, "http://b", Some("A")).is_some());
        assert!(origin_error(&origin, "http://a", Some("B")).is_some());
        let unbound = Origin {
            daemon: None,
            profile: None,
        };
        assert!(origin_error(&unbound, "http://b", Some("B")).is_none());
    }
}
