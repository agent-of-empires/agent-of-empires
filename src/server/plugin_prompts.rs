//! Plugin prompts: a plugin's MCP tool asks the user of the calling session to allow something
//! from inside one tool call (`mcp.call.confirm`). The host shows it in that session's
//! transcript, returns the answer to the worker and applies nothing itself. Held in memory: a
//! Daemon or worker restart ends the call, and with it the prompt.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aoe_daemon_client::{
    PluginPromptDetail, PluginPromptInfo, PluginPromptSession, PluginPromptVerbatim,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::plugin::host_api::DispatchError;
use crate::plugin::protocol::codes;
use crate::server::state::AppState;
use aoe_plugin_api::MCP_CONFIRM_METHOD as METHOD;

const MAX_TITLE: usize = 80;
const MAX_SUMMARY: usize = 300;
const MAX_LABEL: usize = 40;
const MAX_VALUE: usize = 500;
const MAX_DETAILS: usize = 12;
const MAX_SESSIONS: usize = 4;
const MAX_VERBATIM_BYTES: usize = 10 * 1024;
const MAX_VERBATIM_LINES: usize = 200;
const MAX_PLUGIN_NAME: usize = 40;
const MAX_TOOL: usize = 160;

const MIN_WAIT: u64 = 30;
const MAX_WAIT: u64 = 540;
const DEFAULT_WAIT: u64 = 300;
/// Left of the call's ceiling for the worker to apply and reply after the answer.
const REPLY_MARGIN: Duration = Duration::from_secs(30);
/// Below this, the call ends before a user could read and answer the prompt.
const MIN_ANSWER_TIME: Duration = Duration::from_secs(10);

const OPEN_PER_PLUGIN_SESSION: usize = 1;
const OPEN_PER_SESSION: usize = 3;
const OPEN_PER_PLUGIN: usize = 8;
const RATE_PER_PLUGIN_SESSION: usize = 10;
const RATE_PER_PLUGIN: usize = 60;
const RATE_WINDOW: Duration = Duration::from_secs(3600);
const DENY_COOLDOWN: Duration = Duration::from_secs(120);

/// How the prompt ended, as the worker hears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Accepted,
    Denied,
    TimedOut,
    Cancelled,
    Unavailable,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Denied => "denied",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Unavailable => "unavailable",
        }
    }
}

/// One `mcp.tools.call` a worker is handling, keyed by the envelope id the worker sees.
struct OpenCall {
    plugin: String,
    session: Option<String>,
    tool: String,
    deadline: Instant,
    asked: bool,
}

struct Entry {
    session: String,
    plugin: String,
    call: String,
    info: PluginPromptInfo,
    expires: Instant,
    answer: oneshot::Sender<bool>,
}

#[derive(Default)]
struct Inner {
    calls: HashMap<String, OpenCall>,
    prompts: HashMap<u64, Entry>,
    opened: HashMap<(String, String), VecDeque<Instant>>,
    opened_by_plugin: HashMap<String, VecDeque<Instant>>,
    denied: HashMap<(String, String), Instant>,
}

pub struct PluginPrompts {
    inner: Mutex<Inner>,
    last_id: AtomicU64,
}

impl Default for PluginPrompts {
    /// Ids start at a random point, so an answer meant for an earlier Daemon's prompt does not
    /// match a new one, whatever the clock did. Below 2^52 they stay exact as JavaScript numbers.
    fn default() -> Self {
        use rand::RngExt;
        Self {
            inner: Mutex::default(),
            last_id: AtomicU64::new(rand::rng().random_range(0..1 << 52)),
        }
    }
}

/// Removes the call when its request ends; prompts opened under it are withdrawn, which wakes
/// their waiter with `cancelled`.
pub(crate) struct CallGuard {
    state: Arc<AppState>,
    id: String,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        let mut inner = self.state.plugin_prompts.lock();
        inner.calls.remove(&self.id);
        inner.prompts.retain(|_, e| e.call != self.id);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AskError {
    UnknownCall,
    NoSession,
    AlreadyAsked,
    TooManyPending,
    RateLimited { retry_after: Duration },
    CallEnding,
}

/// A validated, sanitized prompt, before the host gives it an id.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Draft {
    pub title: String,
    pub summary: Option<String>,
    pub details: Vec<PluginPromptDetail>,
    pub verbatim: Option<PluginPromptVerbatim>,
    pub sessions: Vec<PluginPromptSession>,
    pub wait: Duration,
}

/// What [`PluginPrompts::ask`] opened.
pub(crate) struct Asked {
    pub id: u64,
    pub session: String,
    pub expires: Instant,
    pub answer: oneshot::Receiver<bool>,
}

fn trim_window(times: &mut VecDeque<Instant>, now: Instant) {
    while times
        .front()
        .is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW)
    {
        times.pop_front();
    }
}

impl Inner {
    /// Drops rate history and deny cooldowns that no longer limit anything, so sessions that
    /// never ask again leave nothing behind.
    fn sweep(&mut self, now: Instant) {
        for times in self
            .opened
            .values_mut()
            .chain(self.opened_by_plugin.values_mut())
        {
            trim_window(times, now);
        }
        self.opened.retain(|_, t| !t.is_empty());
        self.opened_by_plugin.retain(|_, t| !t.is_empty());
        self.denied
            .retain(|_, at| now.duration_since(*at) < DENY_COOLDOWN);
    }
}

fn retry_after(times: &VecDeque<Instant>, now: Instant) -> Duration {
    times.front().map_or(Duration::ZERO, |first| {
        RATE_WINDOW.saturating_sub(now.duration_since(*first))
    })
}

impl PluginPrompts {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a forwarded `mcp.tools.call` so its worker may ask during it.
    pub(crate) fn open_call(
        state: &Arc<AppState>,
        id: &str,
        plugin: &str,
        session: Option<&str>,
        tool: String,
        deadline: Instant,
    ) -> CallGuard {
        state.plugin_prompts.lock().calls.insert(
            id.to_string(),
            OpenCall {
                plugin: plugin.to_string(),
                session: session.map(str::to_string),
                tool,
                deadline,
                asked: false,
            },
        );
        CallGuard {
            state: state.clone(),
            id: id.to_string(),
        }
    }

    /// Opens a prompt on call `call` of `plugin`, checking the caps and rates.
    pub(crate) fn ask(
        &self,
        call: &str,
        plugin: &str,
        plugin_name: &str,
        draft: Draft,
        now: Instant,
    ) -> Result<Asked, AskError> {
        let mut inner = self.lock();
        let inner = &mut *inner;
        inner.sweep(now);
        let open = inner
            .calls
            .get(call)
            .filter(|c| c.plugin == plugin)
            .ok_or(AskError::UnknownCall)?;
        let session = open.session.clone().ok_or(AskError::NoSession)?;
        if open.asked {
            return Err(AskError::AlreadyAsked);
        }
        let wait = draft
            .wait
            .min(open.deadline.saturating_duration_since(now + REPLY_MARGIN));
        if wait < MIN_ANSWER_TIME {
            return Err(AskError::CallEnding);
        }
        let key = (plugin.to_string(), session.clone());
        if let Some(at) = inner.denied.get(&key) {
            let since = now.duration_since(*at);
            if since < DENY_COOLDOWN {
                return Err(AskError::RateLimited {
                    retry_after: DENY_COOLDOWN - since,
                });
            }
        }
        let open_for = |f: &dyn Fn(&Entry) -> bool| inner.prompts.values().filter(|e| f(e)).count();
        if open_for(&|e| e.plugin == plugin && e.session == session) >= OPEN_PER_PLUGIN_SESSION
            || open_for(&|e| e.session == session) >= OPEN_PER_SESSION
            || open_for(&|e| e.plugin == plugin) >= OPEN_PER_PLUGIN
        {
            return Err(AskError::TooManyPending);
        }
        for (times, limit) in [
            (inner.opened.get(&key), RATE_PER_PLUGIN_SESSION),
            (inner.opened_by_plugin.get(plugin), RATE_PER_PLUGIN),
        ] {
            if let Some(times) = times.filter(|t| t.len() >= limit) {
                return Err(AskError::RateLimited {
                    retry_after: retry_after(times, now),
                });
            }
        }
        inner
            .opened_by_plugin
            .entry(plugin.to_string())
            .or_default()
            .push_back(now);
        inner.opened.entry(key).or_default().push_back(now);
        let open = inner.calls.get_mut(call).expect("checked above");
        open.asked = true;
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        let created = std::time::SystemTime::now();
        let info = PluginPromptInfo {
            id,
            plugin_id: plugin.to_string(),
            plugin_name: plugin_name.to_string(),
            tool: clean_line(&open.tool).chars().take(MAX_TOOL).collect(),
            title: draft.title,
            summary: draft.summary,
            details: draft.details,
            verbatim: draft.verbatim,
            sessions: draft.sessions,
            created_at: crate::time::Timestamp::from(created).to_rfc3339(),
            expires_at: crate::time::Timestamp::from(created + wait).to_rfc3339(),
        };
        let (answer, receiver) = oneshot::channel();
        inner.prompts.insert(
            id,
            Entry {
                session: session.clone(),
                plugin: plugin.to_string(),
                call: call.to_string(),
                info,
                expires: now + wait,
                answer,
            },
        );
        Ok(Asked {
            id,
            session,
            expires: now + wait,
            answer: receiver,
        })
    }

    /// The prompts waiting on `session`'s user, oldest first.
    pub(crate) fn for_session(&self, session: &str) -> Vec<PluginPromptInfo> {
        let mut out: Vec<PluginPromptInfo> = self
            .lock()
            .prompts
            .values()
            .filter(|e| e.session == session)
            .map(|e| e.info.clone())
            .collect();
        out.sort_by_key(|i| i.id);
        out
    }

    pub(crate) fn has_open(&self, session: &str) -> bool {
        self.lock().prompts.values().any(|e| e.session == session)
    }

    /// Whether call `call` has a prompt open, so the host keeps the agent's call alive.
    pub(crate) fn waits_on_call(&self, call: &str) -> bool {
        self.lock().prompts.values().any(|e| e.call == call)
    }

    pub(crate) fn is_open(&self, id: u64) -> bool {
        self.lock().prompts.contains_key(&id)
    }

    /// Settles prompt `id` of `session` with the user's answer; false when it is not open or
    /// has expired, even if its waiter has not run yet. `clock` is read under the lock.
    pub(crate) fn resolve(
        &self,
        session: &str,
        id: u64,
        accept: bool,
        clock: impl FnOnce() -> Instant,
    ) -> bool {
        let mut inner = self.lock();
        let now = clock();
        if inner
            .prompts
            .get(&id)
            .is_none_or(|e| e.session != session || now >= e.expires)
        {
            return false;
        }
        let entry = inner.prompts.remove(&id).expect("checked above");
        if entry.answer.send(accept).is_err() {
            return false;
        }
        if !accept {
            inner.denied.insert((entry.plugin, entry.session), now);
        }
        true
    }

    /// Withdraws prompt `id` without an answer.
    pub(crate) fn forget(&self, id: u64) {
        self.lock().prompts.remove(&id);
    }
}

/// Replaces characters that could hide or reorder text with a visible `⟦U+XXXX⟧`.
fn hidden(c: char) -> bool {
    let u = c as u32;
    c.is_control()
        || matches!(u,
            0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180E
            | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
            | 0xFEFF | 0xFFA0 | 0xFFF9..=0xFFFB | 0xFDD0..=0xFDEF
            | 0xE000..=0xF8FF | 0xE0000..=0xE0FFF | 0xF0000..=0x10FFFF)
        || (u & 0xFFFE) == 0xFFFE
}

fn escape_into(out: &mut String, c: char) {
    if hidden(c) {
        out.push_str(&format!("⟦U+{:04X}⟧", c as u32));
    } else {
        out.push(c);
    }
}

/// One line: line breaks and tabs become spaces, runs of whitespace collapse.
pub(crate) fn clean_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\r' | '\n' | '\t' | '\u{0085}' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c => escape_into(&mut out, c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Several lines: `\n` and `\t` stay, other breaks become `\n`.
pub(crate) fn clean_text(s: &str) -> String {
    let s = s.replace("\r\n", "\n");
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            c => escape_into(&mut out, c),
        }
    }
    out.trim_end().to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDetail {
    label: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVerbatim {
    label: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSession {
    label: String,
    session_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParams {
    request_id: String,
    title: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    details: Vec<RawDetail>,
    #[serde(default)]
    verbatim: Option<RawVerbatim>,
    #[serde(default)]
    sessions: Vec<RawSession>,
    #[serde(default)]
    timeout_s: Option<u64>,
}

fn invalid(field: &str, message: String) -> DispatchError {
    let mut error = DispatchError::with_kind(codes::INVALID_PARAMS, "invalid_params", message);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), json!(field));
    }
    error
}

fn bounded(field: &str, value: String, max: usize) -> Result<String, DispatchError> {
    if value.chars().count() > max {
        return Err(invalid(
            field,
            format!("`{field}` is longer than {max} characters"),
        ));
    }
    Ok(value)
}

/// Checks and sanitizes the params; `live` says whether a session id may be named.
fn draft_of(params: &Value, live: impl Fn(&str) -> bool) -> Result<(String, Draft), DispatchError> {
    let raw: RawParams = serde_json::from_value(params.clone())
        .map_err(|e| invalid("params", format!("invalid {METHOD} params: {e}")))?;
    let title = bounded("title", clean_line(&raw.title), MAX_TITLE)?;
    if title.is_empty() {
        return Err(invalid("title", "`title` is empty".into()));
    }
    let summary = raw
        .summary
        .map(|s| bounded("summary", clean_line(&s), MAX_SUMMARY))
        .transpose()?
        .filter(|s| !s.is_empty());
    if raw.details.len() > MAX_DETAILS {
        return Err(invalid(
            "details",
            format!("at most {MAX_DETAILS} `details`"),
        ));
    }
    let details = raw
        .details
        .into_iter()
        .map(|d| {
            Ok(PluginPromptDetail {
                label: bounded("details.label", clean_line(&d.label), MAX_LABEL)?,
                value: bounded("details.value", clean_line(&d.value), MAX_VALUE)?,
            })
        })
        .collect::<Result<Vec<_>, DispatchError>>()?;
    let verbatim = raw
        .verbatim
        .map(|v| {
            let text = clean_text(&v.text);
            if text.len() > MAX_VERBATIM_BYTES || text.lines().count() > MAX_VERBATIM_LINES {
                return Err(invalid(
                    "verbatim.text",
                    format!(
                        "`verbatim.text` exceeds {MAX_VERBATIM_BYTES} bytes or {MAX_VERBATIM_LINES} lines"
                    ),
                ));
            }
            Ok(PluginPromptVerbatim {
                label: bounded("verbatim.label", clean_line(&v.label), MAX_LABEL)?,
                text,
            })
        })
        .transpose()?;
    if raw.sessions.len() > MAX_SESSIONS {
        return Err(invalid(
            "sessions",
            format!("at most {MAX_SESSIONS} `sessions`"),
        ));
    }
    let sessions = raw
        .sessions
        .into_iter()
        .map(|s| {
            if !live(&s.session_id) {
                return Err(invalid(
                    "sessions.session_id",
                    "`sessions` names a session that is not a live session of this profile".into(),
                ));
            }
            Ok(PluginPromptSession {
                label: bounded("sessions.label", clean_line(&s.label), MAX_LABEL)?,
                session_id: s.session_id,
            })
        })
        .collect::<Result<Vec<_>, DispatchError>>()?;
    let wait = match raw.timeout_s {
        None => DEFAULT_WAIT,
        Some(s) if (MIN_WAIT..=MAX_WAIT).contains(&s) => s,
        Some(_) => {
            return Err(invalid(
                "timeout_s",
                format!("`timeout_s` must be {MIN_WAIT} to {MAX_WAIT}"),
            ))
        }
    };
    Ok((
        raw.request_id,
        Draft {
            title,
            summary,
            details,
            verbatim,
            sessions,
            wait: Duration::from_secs(wait),
        },
    ))
}

fn plugin_name(plugin: &str) -> String {
    let name = crate::plugin::registry()
        .active()
        .find(|p| p.manifest.id.as_str() == plugin)
        .map(|p| clean_line(&p.manifest.name))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| plugin.to_string());
    name.chars().take(MAX_PLUGIN_NAME).collect()
}

fn ask_error(error: AskError) -> DispatchError {
    match error {
        AskError::UnknownCall => DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "unknown_call",
            "`request_id` is not an open mcp.tools.call of this worker",
        ),
        AskError::NoSession => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "no_session",
            "the call has no calling session to ask",
        ),
        AskError::AlreadyAsked => DispatchError::with_kind(
            codes::CONFLICT,
            "already_asked",
            "this tool call already asked the user",
        ),
        AskError::TooManyPending => DispatchError::with_kind(
            codes::RATE_LIMITED,
            "too_many_pending",
            "too many plugin prompts are waiting",
        ),
        AskError::CallEnding => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "call_ending",
            "the tool call ends before the user could answer",
        ),
        AskError::RateLimited { retry_after } => {
            let mut error = DispatchError::with_kind(
                codes::RATE_LIMITED,
                "rate_limited",
                "too many plugin prompts; wait before asking again",
            );
            if let Some(Value::Object(data)) = error.data.as_mut() {
                data.insert("retry_after_s".into(), json!(retry_secs(retry_after)));
            }
            error
        }
    }
}

/// Whole seconds to wait, rounded up so a worker that waits exactly that long is let through.
fn retry_secs(retry_after: Duration) -> u64 {
    (retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0)).max(1)
}

async fn publish(state: &Arc<AppState>) {
    if let Err(error) = state.runtime.publish(state).await {
        tracing::debug!(target: "server.runtime", %error, "runtime publish after a plugin prompt failed");
    }
}

/// Shows the session as waiting while prompt `id` is open, like a question to the user. A
/// session trashed or archived since the checks in `confirm` gets the prompt withdrawn instead.
async fn mark_waiting(state: &AppState, session: &str, id: u64) {
    let mut instances = state.instances.write().await;
    if !state.plugin_prompts.is_open(id) {
        return;
    }
    if !live_session(&instances, session) {
        state.plugin_prompts.forget(id);
        return;
    }
    crate::server::mcp::requests::hold_waiting(state, &mut instances, session);
}

fn live_session(instances: &[crate::session::Instance], id: &str) -> bool {
    instances
        .iter()
        .any(|i| i.id == id && !i.is_trashed() && !i.is_archived())
}

impl crate::plugin::ask_user::AskUser for crate::server::session_service::SessionService {
    fn confirm<'a>(
        &'a self,
        plugin: &'a str,
        held: &'a (dyn Fn(&str) -> bool + Send + Sync),
        params: &'a Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, DispatchError>> {
        Box::pin(async move {
            let state = self.native_state().map_err(|_| {
                DispatchError::with_kind(
                    codes::SERVICE_UNAVAILABLE,
                    "service_unavailable",
                    "the daemon has no user to ask",
                )
            })?;
            confirm(&state, plugin, held, params).await
        })
    }
}

/// `mcp.call.confirm`: opens a prompt on the worker's open call `request_id` and waits for it.
/// `held` says whether `request_id` is still a request this worker instance received.
async fn confirm(
    state: &Arc<AppState>,
    plugin: &str,
    held: impl Fn(&str) -> bool,
    params: &Value,
) -> Result<Value, DispatchError> {
    if state.read_only {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "read_only",
            "the daemon is read-only",
        ));
    }
    if crate::server::api::cityhall_block(state).is_some() {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "cityhall_mode",
            "CityHall mode has no user to ask",
        ));
    }
    let Some(request_id) = params.as_object().map(|p| {
        p.get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }) else {
        return Err(invalid(
            "params",
            format!("{METHOD} params must be an object"),
        ));
    };
    let asker = state
        .plugin_prompts
        .lock()
        .calls
        .get(request_id)
        .filter(|c| c.plugin == plugin)
        .and_then(|c| c.session.clone());
    let (call, draft) = {
        let instances = state.instances.read().await;
        if let Some(asker) = &asker {
            if !live_session(&instances, asker) {
                return Err(DispatchError::with_kind(
                    codes::FAILED_PRECONDITION,
                    "session_unavailable",
                    "the calling session is trashed, archived or gone",
                ));
            }
            if !instances
                .iter()
                .any(|i| &i.id == asker && i.is_structured())
            {
                return Err(DispatchError::with_kind(
                    codes::FAILED_PRECONDITION,
                    "not_structured",
                    "only the structured view can show the prompt",
                ));
            }
        }
        let profile = asker
            .as_deref()
            .and_then(|s| instances.iter().find(|i| i.id == s))
            .map(|i| i.source_profile.clone());
        draft_of(params, |id| {
            live_session(&instances, id)
                && instances
                    .iter()
                    .find(|i| i.id == id)
                    .is_some_and(|i| Some(&i.source_profile) == profile.as_ref())
        })?
    };
    if !held(&call) {
        return Err(ask_error(AskError::UnknownCall));
    }
    let name = plugin_name(plugin);
    let asked = state
        .plugin_prompts
        .ask(&call, plugin, &name, draft, Instant::now())
        .map_err(ask_error)?;
    let outcome = wait(
        state,
        &asked.session,
        asked.id,
        &name,
        asked.expires,
        asked.answer,
    )
    .await;
    tracing::info!(
        target: "plugin.mcp",
        %plugin,
        session = %asked.session,
        prompt = asked.id,
        outcome = outcome.as_str(),
        "plugin prompt settled"
    );
    Ok(json!({ "prompt_id": asked.id.to_string(), "outcome": outcome.as_str() }))
}

/// Withdraws the prompt when the wait ends, whatever ended it, and moves the session back.
struct Settle {
    state: Arc<AppState>,
    session: String,
    id: u64,
    notified: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Settle {
    fn drop(&mut self) {
        self.state.plugin_prompts.forget(self.id);
        let (state, session, id) = (self.state.clone(), self.session.clone(), self.id);
        // No alert starts once the prompt is settled; the clear covers those already sent.
        let notified = self.notified.take().inspect(tokio::task::JoinHandle::abort);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                crate::server::mcp::requests::restore_running(&state, &session).await;
                publish(&state).await;
                if let Some(notified) = notified {
                    _ = notified.await;
                }
                crate::server::acp_ws::trigger_plugin_prompt_clear_push(&state, &session, id).await;
            });
        }
    }
}

async fn wait(
    state: &Arc<AppState>,
    session: &str,
    id: u64,
    plugin_name: &str,
    expires: Instant,
    mut answer: oneshot::Receiver<bool>,
) -> Outcome {
    let mut settle = Settle {
        state: state.clone(),
        session: session.to_string(),
        id,
        notified: None,
    };
    let outcome = settle_outcome(
        state,
        session,
        id,
        plugin_name,
        expires,
        &mut answer,
        &mut settle,
    )
    .await;
    let answered = matches!(outcome, Outcome::Accepted | Outcome::Denied);
    if !answered && !live_session(&state.instances.read().await, session) {
        return Outcome::Unavailable;
    }
    outcome
}

fn answered(answer: Result<bool, oneshot::error::RecvError>) -> Outcome {
    match answer {
        Ok(true) => Outcome::Accepted,
        Ok(false) => Outcome::Denied,
        Err(_) => Outcome::Cancelled,
    }
}

/// At the deadline: an answer `resolve` took before it stands even when the timer fired first,
/// and a withdrawn call stays `cancelled`. Closing makes any later `resolve` fail instead of
/// reporting a lost answer.
fn at_deadline(answer: &mut oneshot::Receiver<bool>) -> Outcome {
    use oneshot::error::TryRecvError;
    match answer.try_recv() {
        Ok(accept) => answered(Ok(accept)),
        Err(TryRecvError::Closed) => Outcome::Cancelled,
        Err(TryRecvError::Empty) => {
            answer.close();
            answer
                .try_recv()
                .map_or(Outcome::TimedOut, |a| answered(Ok(a)))
        }
    }
}

async fn settle_outcome(
    state: &Arc<AppState>,
    session: &str,
    id: u64,
    plugin_name: &str,
    expires: Instant,
    answer: &mut oneshot::Receiver<bool>,
    settle: &mut Settle,
) -> Outcome {
    // A publication is never dropped half way: it runs to the end on its own task.
    let mut shown = tokio::spawn({
        let (state, session) = (state.clone(), session.to_string());
        async move {
            mark_waiting(&state, &session, id).await;
            publish(&state).await;
        }
    });
    tokio::select! {
        _ = &mut shown => {}
        result = &mut *answer => return answered(result),
        () = tokio::time::sleep_until(expires.into()) => return at_deadline(answer),
    }
    let title = state
        .plugin_prompts
        .for_session(session)
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| p.title);
    settle.notified = title.map(|title| {
        let (state, session, ask) = (
            state.clone(),
            session.to_string(),
            format!("{plugin_name}: {title}"),
        );
        tokio::spawn(async move {
            crate::server::acp_ws::trigger_plugin_prompt_push(&state, &session, &ask, id).await;
        })
    });
    match tokio::time::timeout_at(expires.into(), &mut *answer).await {
        Err(_) => at_deadline(answer),
        Ok(result) => answered(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Status;

    fn draft(title: &str) -> Draft {
        Draft {
            title: title.into(),
            summary: None,
            details: Vec::new(),
            verbatim: None,
            sessions: Vec::new(),
            wait: Duration::from_secs(300),
        }
    }

    fn store_with_call(id: &str, plugin: &str, session: Option<&str>) -> PluginPrompts {
        let store = PluginPrompts::default();
        store.lock().calls.insert(
            id.into(),
            OpenCall {
                plugin: plugin.into(),
                session: session.map(Into::into),
                tool: "srv.tool".into(),
                deadline: Instant::now() + Duration::from_secs(600),
                asked: false,
            },
        );
        store
    }

    #[test]
    fn a_prompt_binds_to_the_call_of_its_own_plugin_and_session() {
        let now = Instant::now();
        let store = store_with_call("h-1", "acme.a", Some("s1"));
        assert_eq!(
            store.ask("h-1", "acme.b", "B", draft("x"), now).err(),
            Some(AskError::UnknownCall)
        );
        assert_eq!(
            store.ask("h-9", "acme.a", "A", draft("x"), now).err(),
            Some(AskError::UnknownCall)
        );
        let asked = store.ask("h-1", "acme.a", "A", draft("x"), now).unwrap();
        assert_eq!(asked.session, "s1");
        assert_eq!(
            store.ask("h-1", "acme.a", "A", draft("x"), now).err(),
            Some(AskError::AlreadyAsked)
        );
        let token = store_with_call("h-2", "acme.a", None);
        assert_eq!(
            token.ask("h-2", "acme.a", "A", draft("x"), now).err(),
            Some(AskError::NoSession)
        );
    }

    #[test]
    fn caps_rates_and_the_deny_cooldown_hold() {
        let now = Instant::now();
        let store = PluginPrompts::default();
        let call = |id: &str, plugin: &str, session: &str| {
            store.lock().calls.insert(
                id.into(),
                OpenCall {
                    plugin: plugin.into(),
                    session: Some(session.into()),
                    tool: "srv.tool".into(),
                    deadline: now + Duration::from_secs(600),
                    asked: false,
                },
            );
        };
        call("a", "acme.a", "s1");
        call("b", "acme.a", "s1");
        let first = store.ask("a", "acme.a", "A", draft("x"), now).unwrap();
        assert_eq!(
            store.ask("b", "acme.a", "A", draft("x"), now).err(),
            Some(AskError::TooManyPending),
            "one open prompt per plugin and session"
        );
        assert!(store.resolve("s1", first.id, false, || now));
        assert!(matches!(
            store.ask("b", "acme.a", "A", draft("x"), now + Duration::from_secs(60)),
            Err(AskError::RateLimited { retry_after }) if retry_after == Duration::from_secs(60)
        ));
        let later = now + DENY_COOLDOWN;
        let mut opened = 1;
        for n in 0.. {
            let id = format!("r{n}");
            call(&id, "acme.a", "s1");
            match store.ask(&id, "acme.a", "A", draft("x"), later) {
                Ok(asked) => {
                    opened += 1;
                    assert!(store.resolve("s1", asked.id, true, || later));
                }
                Err(AskError::RateLimited { .. }) => break,
                Err(other) => panic!("{other:?}"),
            }
        }
        assert_eq!(opened, RATE_PER_PLUGIN_SESSION);
        for i in 0..OPEN_PER_SESSION {
            let id = format!("x{i}");
            call(&id, &format!("acme.p{i}"), "s9");
            store
                .ask(&id, &format!("acme.p{i}"), "P", draft("x"), now)
                .unwrap();
        }
        call("x9", "acme.p9", "s9");
        assert_eq!(
            store.ask("x9", "acme.p9", "P", draft("x"), now).err(),
            Some(AskError::TooManyPending),
            "three open plugin prompts per session"
        );
    }

    #[test]
    fn ending_the_call_withdraws_its_prompt_and_a_late_answer_settles_nothing() {
        let now = Instant::now();
        let store = store_with_call("h-1", "acme.a", Some("s1"));
        let mut asked = store.ask("h-1", "acme.a", "A", draft("x"), now).unwrap();
        assert!(store.waits_on_call("h-1"));
        assert!(
            !store.resolve("s2", asked.id, true, || now),
            "another session"
        );
        {
            let mut inner = store.lock();
            inner.calls.remove("h-1");
            inner.prompts.retain(|_, e| e.call != "h-1");
        }
        assert!(asked.answer.try_recv().is_err());
        assert!(!store.resolve("s1", asked.id, true, || now));
        assert!(store.for_session("s1").is_empty());
    }

    #[test]
    fn the_retry_delay_rounds_up() {
        for (wait, secs) in [(0, 1), (1_000, 1), (1_900, 2), (2_000, 2), (119_001, 120)] {
            assert_eq!(retry_secs(Duration::from_millis(wait)), secs, "{wait} ms");
        }
    }

    #[test]
    fn the_deadline_keeps_answers_and_withdrawals_apart() {
        let (tx, mut rx) = oneshot::channel::<bool>();
        drop(tx);
        assert_eq!(at_deadline(&mut rx), Outcome::Cancelled, "a withdrawn call");
        let (tx, mut rx) = oneshot::channel();
        tx.send(true).unwrap();
        assert_eq!(
            at_deadline(&mut rx),
            Outcome::Accepted,
            "an answer taken in time"
        );
        let (tx, mut rx) = oneshot::channel();
        assert_eq!(at_deadline(&mut rx), Outcome::TimedOut);
        assert!(tx.send(true).is_err(), "and a later answer is refused");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_archive_withdraws_an_unanswered_prompt_but_keeps_a_given_answer() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("asker", "/tmp/asker");
        inst.runtime = crate::session::View::Structured;
        inst.archived_at = Some(crate::time::Timestamp::now());
        let session = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let now = Instant::now();
        let _call = PluginPrompts::open_call(
            &state,
            "h-1",
            "acme.a",
            Some(&session),
            "srv.t".into(),
            now + Duration::from_secs(600),
        );
        let asked = state
            .plugin_prompts
            .ask("h-1", "acme.a", "A", draft("x"), now)
            .unwrap();
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            wait(&state, &session, asked.id, "A", asked.expires, asked.answer),
        )
        .await
        .expect("ends without waiting for the deadline");
        assert_eq!(outcome, Outcome::Unavailable);
        assert!(!state.plugin_prompts.is_open(asked.id));

        let _call = PluginPrompts::open_call(
            &state,
            "h-2",
            "acme.b",
            Some(&session),
            "srv.t".into(),
            now + Duration::from_secs(600),
        );
        let asked = state
            .plugin_prompts
            .ask("h-2", "acme.b", "B", draft("x"), now)
            .unwrap();
        assert!(state
            .plugin_prompts
            .resolve(&session, asked.id, false, || now));
        let outcome = wait(&state, &session, asked.id, "B", asked.expires, asked.answer).await;
        assert_eq!(
            outcome,
            Outcome::Denied,
            "an answer given before the archive stands"
        );
    }

    #[test]
    fn the_wait_leaves_room_for_the_reply_and_ends_answers() {
        let now = Instant::now();
        let store = PluginPrompts::default();
        let call = |id: &str, plugin: &str, session: &str, left: u64| {
            store.lock().calls.insert(
                id.into(),
                OpenCall {
                    plugin: plugin.into(),
                    session: Some(session.into()),
                    tool: "srv.tool".into(),
                    deadline: now + Duration::from_secs(left),
                    asked: false,
                },
            );
        };
        call("h-1", "acme.a", "s1", 100);
        let asked = store.ask("h-1", "acme.a", "A", draft("x"), now).unwrap();
        assert_eq!(asked.expires, now + Duration::from_secs(70));
        assert!(
            !store.resolve("s1", asked.id, true, || asked.expires),
            "an answer at the deadline comes too late, whether or not the waiter ran"
        );

        call("h-2", "acme.b", "s2", 100);
        let unheard = store.ask("h-2", "acme.b", "B", draft("x"), now).unwrap();
        drop(unheard.answer);
        assert!(
            !store.resolve("s2", unheard.id, false, || now),
            "a deny nobody receives is not an answer"
        );
        assert!(store.lock().denied.is_empty(), "and starts no cooldown");

        call("h-3", "acme.c", "s3", 39);
        assert_eq!(
            store.ask("h-3", "acme.c", "C", draft("x"), now).err(),
            Some(AskError::CallEnding),
            "no prompt when the call ends before anyone could answer"
        );
        assert!(
            !store
                .lock()
                .opened
                .contains_key(&("acme.c".into(), "s3".into())),
            "and no quota spent"
        );

        store
            .ask("h-3", "acme.c", "C", draft("x"), now + RATE_WINDOW)
            .err();
        let inner = store.lock();
        assert!(
            inner.opened.is_empty() && inner.opened_by_plugin.is_empty(),
            "history older than the window is dropped"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_confirm_waits_for_the_users_answer_in_the_calling_session() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("asker", "/tmp/asker");
        inst.status = Status::Running;
        inst.runtime = crate::session::View::Structured;
        let session = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let status = || async { state.instances.read().await[0].status };
        let deadline = Instant::now() + Duration::from_secs(600);
        let call = PluginPrompts::open_call(
            &state,
            "h-1",
            "acme.a",
            Some(&session),
            "srv.t".into(),
            deadline,
        );
        let params = json!({ "request_id": "h-1", "title": "Do it" });

        let refused = confirm(&state, "acme.a", |_| false, &params)
            .await
            .unwrap_err();
        assert_eq!(
            refused.data.unwrap()["kind"],
            "unknown_call",
            "another worker instance"
        );
        let other = confirm(&state, "acme.b", |_| true, &params)
            .await
            .unwrap_err();
        assert_eq!(
            other.data.unwrap()["kind"],
            "unknown_call",
            "another plugin"
        );

        let other_call = PluginPrompts::open_call(
            &state,
            "h-2",
            "acme.b",
            Some(&session),
            "srv.u".into(),
            deadline,
        );
        let waiter = tokio::spawn({
            let state = state.clone();
            let params = params.clone();
            async move { confirm(&state, "acme.a", |_| true, &params).await }
        });
        let other_waiter = tokio::spawn({
            let state = state.clone();
            async move {
                let params = json!({ "request_id": "h-2", "title": "And this" });
                confirm(&state, "acme.b", |_| true, &params).await
            }
        });
        let (open, other_open) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let prompts = state.plugin_prompts.for_session(&session);
                if let [first, second] = prompts.as_slice() {
                    if status().await == Status::Waiting {
                        let (a, b) = if first.plugin_id == "acme.a" {
                            (first, second)
                        } else {
                            (second, first)
                        };
                        break (a.clone(), b.clone());
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both prompts open and the session waits");
        assert_eq!(open.title, "Do it");
        assert_eq!(open.tool, "srv.t");
        assert_eq!(
            state.access_requests.hold(&session, Status::Running),
            Status::Waiting,
            "a parallel tool call keeps the session waiting"
        );
        assert!(state
            .plugin_prompts
            .resolve(&session, open.id, true, Instant::now));
        let reply = waiter.await.unwrap().unwrap();
        assert_eq!(reply["outcome"], "accepted");
        assert_eq!(reply["prompt_id"], open.id.to_string());
        crate::server::mcp::requests::restore_running(&state, &session).await;
        assert_eq!(
            status().await,
            Status::Waiting,
            "another plugin's prompt is still open"
        );

        assert!(state
            .plugin_prompts
            .resolve(&session, other_open.id, false, Instant::now));
        let other_reply = other_waiter.await.unwrap().unwrap();
        assert_eq!(other_reply["outcome"], "denied");
        drop(other_call);
        tokio::time::timeout(Duration::from_secs(10), async {
            while status().await != Status::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("running again once the prompt ended");
        assert_eq!(
            state.access_requests.hold(&session, Status::Running),
            Status::Running,
            "and tool calls show it running"
        );

        let again = confirm(&state, "acme.a", |_| true, &params)
            .await
            .unwrap_err();
        assert_eq!(again.data.unwrap()["kind"], "already_asked");
        drop(call);
        assert!(state.plugin_prompts.lock().calls.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_prompt_opened_during_a_native_approval_keeps_the_session_waiting_after_it() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("asker", "/tmp/asker");
        inst.status = Status::Waiting;
        inst.runtime = crate::session::View::Structured;
        let session = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let approval = crate::acp::permissions::build_approval(
            crate::acp::state::ToolCall {
                prompt: None,
                id: "tool-1".into(),
                name: "shell".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                tool_name: None,
                tool_presentation: None,
                diffs: Vec::new(),
            },
            Vec::new(),
        );
        let nonce = approval.nonce.clone();
        state
            .acp_event_store
            .record(
                &session,
                1,
                &crate::acp::Event::ApprovalRequested { approval },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_supervisor.hydrate_seqs([(session.clone(), 1)]);
        let status = || async { state.instances.read().await[0].status };

        let call = PluginPrompts::open_call(
            &state,
            "h-1",
            "acme.a",
            Some(&session),
            "srv.t".into(),
            Instant::now() + Duration::from_secs(600),
        );
        let waiter = tokio::spawn({
            let state = state.clone();
            async move {
                let params = json!({ "request_id": "h-1", "title": "Do it" });
                confirm(&state, "acme.a", |_| true, &params).await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while state.access_requests.hold(&session, Status::Running) != Status::Waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the running status after the native approval stays waiting");
        assert_eq!(status().await, Status::Waiting);

        state
            .acp_event_store
            .record(
                &session,
                2,
                &crate::acp::Event::ApprovalResolved {
                    nonce,
                    decision: crate::acp::ApprovalDecision::Allow,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_supervisor.hydrate_seqs([(session.clone(), 2)]);
        let open = state.plugin_prompts.for_session(&session).remove(0);
        assert!(state
            .plugin_prompts
            .resolve(&session, open.id, true, Instant::now));
        assert_eq!(waiter.await.unwrap().unwrap()["outcome"], "accepted");
        drop(call);
        tokio::time::timeout(Duration::from_secs(10), async {
            while status().await != Status::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("running once the prompt ended too");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_terminal_session_is_refused_and_ending_the_call_cancels_the_prompt() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("asker", "/tmp/asker");
        inst.runtime = crate::session::View::Structured;
        let session = inst.id.clone();
        let terminal = crate::session::Instance::new("terminal", "/tmp/terminal");
        let terminal_id = terminal.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst, terminal]);
        let _terminal_call = PluginPrompts::open_call(
            &state,
            "h-2",
            "acme.a",
            Some(&terminal_id),
            "srv.t".into(),
            Instant::now() + Duration::from_secs(600),
        );
        let refused = confirm(
            &state,
            "acme.a",
            |_| true,
            &json!({ "request_id": "h-2", "title": "x" }),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.data.unwrap()["kind"], "not_structured");
        let positional = confirm(&state, "acme.a", |_| true, &json!(["h-2", "x"]))
            .await
            .unwrap_err();
        assert_eq!(
            positional.data.unwrap()["kind"],
            "invalid_params",
            "positional params cannot skip the session checks"
        );
        let call = PluginPrompts::open_call(
            &state,
            "h-1",
            "acme.a",
            Some(&session),
            "srv.t".into(),
            Instant::now() + Duration::from_secs(600),
        );
        let waiter = tokio::spawn({
            let state = state.clone();
            async move {
                confirm(
                    &state,
                    "acme.a",
                    |_| true,
                    &json!({ "request_id": "h-1", "title": "x" }),
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while !state.plugin_prompts.waits_on_call("h-1") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("prompt opens");
        drop(call);
        assert_eq!(waiter.await.unwrap().unwrap()["outcome"], "cancelled");
        assert!(state.plugin_prompts.for_session(&session).is_empty());
    }

    #[test]
    fn text_is_escaped_and_kept_to_its_shape() {
        for (input, line, text) in [
            ("a\nb\tc", "a b c", "a\nb\tc"),
            ("  x   y  ", "x y", "  x   y"),
            ("evil\u{202E}txt", "evil⟦U+202E⟧txt", "evil⟦U+202E⟧txt"),
            (
                "zero\u{200B}width",
                "zero⟦U+200B⟧width",
                "zero⟦U+200B⟧width",
            ),
            ("bell\u{7}", "bell⟦U+0007⟧", "bell⟦U+0007⟧"),
            ("a\r\nb\u{2028}c", "a b c", "a\nb\nc"),
            ("tag\u{E0041}", "tag⟦U+E0041⟧", "tag⟦U+E0041⟧"),
            ("ünïcode ✓", "ünïcode ✓", "ünïcode ✓"),
        ] {
            assert_eq!(clean_line(input), line, "{input:?}");
            assert_eq!(clean_text(input), text, "{input:?}");
        }
    }

    #[test]
    fn params_are_validated() {
        let ok = json!({
            "request_id": "h-1",
            "title": " Do\nit ",
            "details": [{ "label": "A", "value": "b" }],
            "verbatim": { "label": "Message", "text": "line 1\nline 2" },
            "sessions": [{ "label": "Target", "session_id": "live" }],
        });
        let (call, draft) = draft_of(&ok, |id| id == "live").unwrap();
        assert_eq!(call, "h-1");
        assert_eq!(draft.title, "Do it");
        assert_eq!(draft.wait, Duration::from_secs(DEFAULT_WAIT));
        let field = |params: Value| {
            draft_of(&params, |id| id == "live")
                .unwrap_err()
                .data
                .and_then(|d| d.get("field").cloned())
        };
        let with = |key: &str, value: Value| {
            let mut params = ok.clone();
            params[key] = value;
            params
        };
        for (params, expected) in [
            (with("title", json!(" \n ")), "title"),
            (with("title", json!("x".repeat(MAX_TITLE + 1))), "title"),
            (with("timeout_s", json!(10)), "timeout_s"),
            (with("timeout_s", json!(MAX_WAIT + 1)), "timeout_s"),
            (
                with("sessions", json!([{ "label": "T", "session_id": "gone" }])),
                "sessions.session_id",
            ),
            (
                with(
                    "details",
                    json!(vec![json!({"label": "a", "value": "b"}); MAX_DETAILS + 1]),
                ),
                "details",
            ),
            (
                with(
                    "verbatim",
                    json!({ "label": "M", "text": "x\n".repeat(MAX_VERBATIM_LINES + 1) }),
                ),
                "verbatim.text",
            ),
            (with("extra", json!(1)), "params"),
        ] {
            assert_eq!(field(params), Some(json!(expected)), "{expected}");
        }
    }
}
