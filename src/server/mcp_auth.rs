use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use reqwest::Url;
use subtle::ConstantTimeEq;

use super::mcp_probe::{Probe, Probes};
use crate::mcp_oauth::{self, Discovery, OAuthError, OAuthHttp, Pkce};
use crate::session::mcp::mcp_auth::{McpAuthKey, McpAuthKeyId};
use crate::session::mcp::mcp_auth_store::{
    ClientRegistration, McpAuthStore, StoredLogin, StoredLoginSummary, TokenSet,
};
use crate::session::mcp::mcp_model::McpProvenance;

const ATTEMPT_TTL_SECS: u64 = 10 * 60;
const MAX_PENDING_ATTEMPTS: usize = 16;
const MAX_ANSWER_FAILURES: u8 = 5;
const START_WINDOW_SECS: u64 = 60;
const MAX_STARTS_PER_WINDOW: usize = 5;
const REFRESH_SKEW_SECS: u64 = 60;
const CALLBACK_PATH: &str = "/api/mcp/auth/callback";
const PASTE_REDIRECT_URI: &str = "http://127.0.0.1:1/callback";
pub(crate) const NOTICE_SOURCE: &str = "aoe.mcp-auth";

pub enum RedirectMode {
    Daemon { base_url: String },
    Paste,
}

pub enum CallbackInput {
    Code {
        code: String,
        state: String,
        iss: Option<String>,
    },
    RedirectUrl(String),
}

struct Answer {
    code: Option<String>,
    state: String,
    iss: Option<String>,
}

impl std::fmt::Debug for CallbackInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallbackInput::Code { .. } => f.write_str("Code { <redacted> }"),
            CallbackInput::RedirectUrl(_) => f.write_str("RedirectUrl(<redacted>)"),
        }
    }
}

#[derive(Clone)]
pub struct LoginStarted {
    pub attempt_id: String,
    pub authorization_url: String,
}

impl std::fmt::Debug for LoginStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginStarted { <redacted> }")
    }
}

#[derive(Debug, Clone)]
pub struct ProxyTarget {
    /// A repository's own server has no tool switches, even under a configured name.
    pub project_local: bool,
    pub server: String,
    pub login_command: String,
    pub resource: String,
}

#[derive(Debug, Clone)]
pub struct Completed {
    pub id: McpAuthKeyId,
    pub key: McpAuthKey,
    pub verified: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error(transparent)]
    OAuth(#[from] OAuthError),
    #[error("no pending login with this id")]
    UnknownAttempt,
    #[error("the login took longer than 10 minutes; start it again")]
    Expired,
    #[error("the login answer belongs to another login attempt")]
    StateMismatch,
    #[error("invalid login answer: {0}")]
    InvalidCallback(&'static str),
    #[error("the authorization server refused the login")]
    Denied,
    #[error("the MCP server refused the new login")]
    VerificationRejected,
    #[error("not logged in to this MCP server")]
    NotLoggedIn,
    #[error("logged out locally, but the server did not revoke the token: {0}")]
    RevocationFailed(OAuthError),
    #[error("reading or writing the MCP login store: {0:#}")]
    Store(anyhow::Error),
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TokenError {
    #[error("not logged in to this MCP server")]
    NotLoggedIn,
    #[error("the MCP server login expired; run `aoe mcp login` again")]
    NeedsLogin,
    #[error("the MCP server rejected the token and the login has no refresh token")]
    Rejected,
    #[error("refreshing the MCP server token failed: {0}")]
    Transient(Arc<OAuthError>),
    #[error("reading or writing the MCP login store: {0:#}")]
    Store(Arc<anyhow::Error>),
    #[error("the MCP server token refresh was interrupted")]
    Interrupted,
}

pub trait LoginNotifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

impl LoginNotifier for crate::plugin::host::PluginHost {
    fn notify(&self, title: &str, body: &str) {
        self.notify_host(
            NOTICE_SOURCE,
            crate::plugin::ui_state::Tone::Warn,
            title.to_string(),
            Some(body.to_string()),
        );
    }
}

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

type Outcome = Shared<BoxFuture<'static, Result<String, TokenError>>>;

struct Flight {
    generation: u64,
    seen: Option<String>,
    forced: bool,
    outcome: Outcome,
}

struct FlightGuard {
    core: Arc<Core>,
    id: McpAuthKeyId,
    generation: u64,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let mut flights = self
            .core
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if flights
            .get(&self.id)
            .is_some_and(|flight| flight.generation == self.generation)
        {
            flights.remove(&self.id);
        }
    }
}

struct Attempt {
    id: String,
    state: String,
    key: McpAuthKey,
    discovery: Discovery,
    client: ClientRegistration,
    verifier: String,
    started_at: u64,
    failures: u8,
    epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptStatus {
    Pending,
    LoggedIn { verified: bool },
    Failed,
    Expired,
    Cancelled,
}

struct AttemptOutcome {
    status: AttemptStatus,
    at: u64,
    state: String,
}

pub struct LoginManager {
    core: Arc<Core>,
    clock: Clock,
    attempts: Mutex<VecDeque<Attempt>>,
    outcomes: Arc<Mutex<HashMap<String, AttemptOutcome>>>,
    starts: Mutex<VecDeque<u64>>,
    probes: Probes,
}

#[derive(Default)]
struct CleanupGate {
    lock: tokio::sync::RwLock<()>,
    waiting: AtomicUsize,
}

struct WaitingExchange<'a>(&'a AtomicUsize);

impl<'a> WaitingExchange<'a> {
    fn new(waiting: &'a AtomicUsize) -> Self {
        waiting.fetch_add(1, Ordering::Relaxed);
        Self(waiting)
    }
}

impl Drop for WaitingExchange<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Core {
    store: McpAuthStore,
    http: OAuthHttp,
    notifier: Option<Arc<dyn LoginNotifier>>,
    key_locks: Mutex<HashMap<McpAuthKeyId, Arc<tokio::sync::Mutex<()>>>>,
    cleanup_gates: Mutex<HashMap<McpAuthKeyId, Arc<CleanupGate>>>,
    flights: Mutex<HashMap<McpAuthKeyId, Flight>>,
    next_flight: AtomicU64,
    unsaved: Mutex<HashMap<McpAuthKeyId, StoredLogin>>,
    epochs: Mutex<HashMap<McpAuthKeyId, u64>>,
}

impl LoginManager {
    pub fn new(app_dir: &Path, notifier: Option<Arc<dyn LoginNotifier>>) -> anyhow::Result<Self> {
        let http = mcp_oauth::http_client()?;
        Ok(Self {
            probes: Probes::new(http.clone()),
            core: Arc::new(Core {
                store: McpAuthStore::open(app_dir)?,
                http,
                notifier,
                key_locks: Mutex::default(),
                cleanup_gates: Mutex::default(),
                flights: Mutex::default(),
                next_flight: AtomicU64::new(0),
                unsaved: Mutex::default(),
                epochs: Mutex::default(),
            }),
            clock: Arc::new(unix_now),
            attempts: Mutex::default(),
            outcomes: Arc::default(),
            starts: Mutex::default(),
        })
    }

    pub fn admit_start(&self) -> bool {
        let now = (self.clock)();
        let mut starts = self.starts.lock().unwrap_or_else(PoisonError::into_inner);
        starts.retain(|started| now.saturating_sub(*started) < START_WINDOW_SECS);
        if starts.len() >= MAX_STARTS_PER_WINDOW {
            return false;
        }
        starts.push_back(now);
        true
    }

    pub fn with_clock(self, clock: Clock) -> Self {
        Self { clock, ..self }
    }

    pub fn cached_login_support(&self, id: &McpAuthKeyId) -> Probe {
        self.probes.cached(id)
    }

    pub async fn login_support(
        &self,
        id: &McpAuthKeyId,
        configured_url: &str,
        refresh_unknown: bool,
        wait: std::time::Duration,
    ) -> Probe {
        self.probes
            .support(id, configured_url, (self.clock)(), refresh_unknown, wait)
            .await
    }

    pub async fn start(
        &self,
        key: McpAuthKey,
        configured_url: &str,
        redirect: RedirectMode,
    ) -> Result<LoginStarted, LoginError> {
        let redirect_uri = match redirect {
            RedirectMode::Daemon { base_url } => {
                format!("{}{CALLBACK_PATH}", base_url.trim_end_matches('/'))
            }
            RedirectMode::Paste => PASTE_REDIRECT_URI.to_string(),
        };
        let epoch = self.core.epoch(&key.id());
        let http = &self.core.http;
        let discovery = mcp_oauth::discover(http, configured_url).await?;
        if crate::session::mcp::mcp_auth::canonical_resource_url(&discovery.resource).ok()
            != Some(key.resource().to_string())
        {
            return Err(LoginError::OAuth(OAuthError::ResourceMismatch));
        }
        let client = mcp_oauth::register_client(http, &discovery, &redirect_uri).await?;
        let pkce = Pkce::generate();
        let state = super::token::generate_token();
        let authorization_url =
            mcp_oauth::authorization_url(&discovery, &client, &redirect_uri, &state, &pkce)?;
        let attempt_id = super::token::generate_token();
        let now = (self.clock)();
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        let mut dropped = Vec::new();
        attempts.retain(|attempt| {
            let stale = expired(attempt, now);
            if stale {
                dropped.push((attempt.id.clone(), attempt.state.clone()));
            }
            !stale
        });
        while attempts.len() >= MAX_PENDING_ATTEMPTS {
            if let Some(evicted) = attempts.pop_front() {
                dropped.push((evicted.id, evicted.state));
            }
        }
        for (id, state) in dropped {
            self.record(&id, &state, AttemptStatus::Expired);
        }
        attempts.push_back(Attempt {
            id: attempt_id.clone(),
            state,
            key,
            discovery,
            client,
            verifier: pkce.verifier,
            started_at: now,
            failures: 0,
            epoch,
        });
        Ok(LoginStarted {
            attempt_id,
            authorization_url: authorization_url.into(),
        })
    }

    pub async fn complete(
        &self,
        attempt_id: &str,
        callback: CallbackInput,
    ) -> Result<Completed, LoginError> {
        let (attempt, code) = self.take_attempt(
            |attempt| bool::from(attempt.id.as_bytes().ct_eq(attempt_id.as_bytes())),
            |attempt| match callback {
                CallbackInput::Code { code, state, iss } => Ok(Answer {
                    code: Some(code),
                    state,
                    iss,
                }),
                CallbackInput::RedirectUrl(raw) => {
                    parse_redirect(&raw, &attempt.client.redirect_uri)
                }
            },
        )?;
        self.exchange(attempt, code).await
    }

    pub async fn complete_by_state(
        &self,
        state: &str,
        code: Option<String>,
        iss: Option<String>,
    ) -> Result<Completed, LoginError> {
        let (attempt, code) = self.take_attempt(
            |attempt| {
                attempt.client.redirect_uri != PASTE_REDIRECT_URI
                    && bool::from(attempt.state.as_bytes().ct_eq(state.as_bytes()))
            },
            |_| {
                Ok(Answer {
                    code,
                    state: state.to_string(),
                    iss,
                })
            },
        )?;
        self.exchange(attempt, code).await
    }

    async fn exchange(&self, attempt: Attempt, code: String) -> Result<Completed, LoginError> {
        let core = self.core.clone();
        let outcomes = self.outcomes.clone();
        let clock = self.clock.clone();
        tokio::spawn(async move {
            let (attempt_id, state) = (attempt.id.clone(), attempt.state.clone());
            let completed = core.exchange_code(attempt, code).await;
            let status = match &completed {
                Ok(completed) => AttemptStatus::LoggedIn {
                    verified: completed.verified,
                },
                Err(_) => AttemptStatus::Failed,
            };
            record(&outcomes, clock(), &attempt_id, &state, status);
            completed
        })
        .await
        .map_err(|error| LoginError::Store(error.into()))?
    }

    pub async fn fresh_token(&self, id: &McpAuthKeyId) -> Result<String, TokenError> {
        if let Some(outcome) = self.running(id, None) {
            return outcome.await;
        }
        let login = self.core.load_blocking(id).await?;
        self.token_of(id, login).await
    }

    pub async fn proxy_target(
        &self,
        id: &McpAuthKeyId,
    ) -> Result<(ProxyTarget, Result<String, TokenError>), TokenError> {
        let lookup = id.clone();
        let login = self
            .core
            .get(&lookup)
            .await
            .map_err(|_| TokenError::Interrupted)?
            .map_err(|error| TokenError::Store(Arc::new(error)))?
            .ok_or(TokenError::NotLoggedIn)?;
        let target = ProxyTarget {
            project_local: login.key.provenance() == McpProvenance::ProjectLocal.label(),
            server: login.key.name().to_string(),
            login_command: login.key.login_command(),
            resource: login.resource.clone(),
        };
        let token = if login.needs_login {
            Err(TokenError::NeedsLogin)
        } else {
            self.token_of(id, login).await
        };
        Ok((target, token))
    }

    async fn token_of(&self, id: &McpAuthKeyId, login: StoredLogin) -> Result<String, TokenError> {
        if self.core.unsaved_login(id).is_none() {
            if let Some(token) = usable_token(&login, (self.clock)()) {
                return Ok(token);
            }
        }
        self.join(id, access_token(&login), false).0.await
    }

    pub async fn fresh_token_forced(
        &self,
        id: &McpAuthKeyId,
        rejected: &str,
    ) -> Result<String, TokenError> {
        loop {
            if let Some(outcome) = self.running(id, Some(rejected)) {
                return outcome.await;
            }
            let login = self.core.load_blocking(id).await?;
            let current = access_token(&login);
            if current.as_deref() != Some(rejected) {
                if let Some(token) = usable_token(&login, (self.clock)()) {
                    return Ok(token);
                }
                return self.join(id, current, false).0.await;
            }
            let (outcome, matches) = self.join(id, current, true);
            let result = outcome.await;
            if matches {
                return result;
            }
        }
    }

    pub async fn logout(&self, id: &McpAuthKeyId) -> Result<(), LoginError> {
        let core = self.core.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let lock = core.key_lock(&id);
            let _guard = lock.lock().await;
            core.bump_epoch(&id);
            let login = core.stored(&id).await?;
            let revoked = core.revoke(&login, &[]).await;
            if let Err(error) = core.remove(&id).await {
                let marked = StoredLogin {
                    needs_login: true,
                    ..login
                };
                if core.persist(marked.clone()).await.is_err() {
                    core.unsaved
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id.clone(), marked);
                }
                return Err(error);
            }
            revoked.map_err(LoginError::RevocationFailed)
        })
        .await
        .map_err(|error| LoginError::Store(error.into()))?
    }

    pub fn logins(&self) -> Result<Vec<StoredLoginSummary>, LoginError> {
        let mut summaries = self.core.store.list().map_err(LoginError::Store)?;
        for summary in &mut summaries {
            if let Some(login) = self.core.unsaved_login(&summary.id) {
                *summary = login.into_summary();
            }
        }
        Ok(summaries)
    }

    #[doc(hidden)]
    pub fn refresh_in_flight(&self, id: &McpAuthKeyId) -> bool {
        self.running(id, None).is_some()
    }

    #[doc(hidden)]
    pub fn exchange_waiting_on_cleanup(&self, id: &McpAuthKeyId) -> bool {
        self.core
            .cleanup_gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .is_some_and(|gate| gate.waiting.load(Ordering::Relaxed) > 0)
    }

    fn running(&self, id: &McpAuthKeyId, rejected: Option<&str>) -> Option<Outcome> {
        let flights = self
            .core
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let flight = flights.get(id)?;
        let joins = match rejected {
            None => true,
            Some(rejected) => flight.forced && flight.seen.as_deref() == Some(rejected),
        };
        joins.then(|| flight.outcome.clone())
    }

    fn join(&self, id: &McpAuthKeyId, seen: Option<String>, forced: bool) -> (Outcome, bool) {
        let mut flights = self
            .core
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = flights.get(id) {
            let matches = !forced || (flight.forced && flight.seen == seen);
            return (flight.outcome.clone(), matches);
        }
        let generation = self.core.next_flight.fetch_add(1, Ordering::Relaxed);
        let guard = FlightGuard {
            core: self.core.clone(),
            id: id.clone(),
            generation,
        };
        let (clock, task_seen) = (self.clock.clone(), seen.clone());
        let task = tokio::spawn(async move {
            let guard = guard;
            guard
                .core
                .refresh_locked(&guard.id, task_seen, forced, clock)
                .await
        });
        let outcome = async move {
            match task.await {
                Ok(result) => result,
                Err(error) => {
                    if error.is_panic() {
                        tracing::error!(target: "server.mcp_auth", "MCP token refresh task panicked");
                    }
                    Err(TokenError::Interrupted)
                }
            }
        }
        .boxed()
        .shared();
        flights.insert(
            id.clone(),
            Flight {
                generation,
                seen,
                forced,
                outcome: outcome.clone(),
            },
        );
        (outcome, true)
    }

    fn take_attempt(
        &self,
        find: impl Fn(&Attempt) -> bool,
        answer: impl FnOnce(&Attempt) -> Result<Answer, LoginError>,
    ) -> Result<(Attempt, String), LoginError> {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        let position = attempts
            .iter()
            .position(find)
            .ok_or(LoginError::UnknownAttempt)?;
        if expired(&attempts[position], (self.clock)()) {
            if let Some(stale) = attempts.remove(position) {
                self.record(&stale.id, &stale.state, AttemptStatus::Expired);
            }
            return Err(LoginError::Expired);
        }
        let attempt = &mut attempts[position];
        let checked = answer(attempt).and_then(|answer| {
            if !bool::from(attempt.state.as_bytes().ct_eq(answer.state.as_bytes())) {
                return Err(LoginError::StateMismatch);
            }
            if answer
                .iss
                .is_some_and(|iss| iss != attempt.discovery.auth_server.issuer)
            {
                return Err(LoginError::InvalidCallback(
                    "the answer names another authorization server",
                ));
            }
            answer.code.ok_or(LoginError::Denied)
        });
        let consumed = match &checked {
            Ok(_) | Err(LoginError::Denied) => true,
            Err(_) => {
                attempt.failures += 1;
                attempt.failures >= MAX_ANSWER_FAILURES
            }
        };
        let taken = if consumed {
            attempts.remove(position)
        } else {
            None
        };
        if let Some(taken) = &taken {
            let status = match &checked {
                Ok(_) => AttemptStatus::Pending,
                Err(_) => AttemptStatus::Failed,
            };
            self.record(&taken.id, &taken.state, status);
        }
        let code = checked?;
        Ok((taken.ok_or(LoginError::UnknownAttempt)?, code))
    }

    fn record(&self, attempt_id: &str, state: &str, status: AttemptStatus) {
        record(&self.outcomes, (self.clock)(), attempt_id, state, status);
    }

    pub fn cancel(&self, attempt_id: &str) -> Result<(), LoginError> {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        let position = attempts
            .iter()
            .position(|attempt| bool::from(attempt.id.as_bytes().ct_eq(attempt_id.as_bytes())))
            .ok_or(LoginError::UnknownAttempt)?;
        if let Some(cancelled) = attempts.remove(position) {
            self.record(&cancelled.id, &cancelled.state, AttemptStatus::Cancelled);
        }
        Ok(())
    }

    pub fn used_state(&self, state: &str) -> Option<AttemptStatus> {
        let now = (self.clock)();
        let outcomes = self.outcomes.lock().unwrap_or_else(PoisonError::into_inner);
        outcomes
            .values()
            .find(|outcome| {
                now.saturating_sub(outcome.at) <= ATTEMPT_TTL_SECS
                    && bool::from(outcome.state.as_bytes().ct_eq(state.as_bytes()))
            })
            .map(|outcome| outcome.status)
    }

    pub fn attempt_status(&self, attempt_id: &str) -> Option<AttemptStatus> {
        let now = (self.clock)();
        {
            let attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(attempt) = attempts
                .iter()
                .find(|attempt| bool::from(attempt.id.as_bytes().ct_eq(attempt_id.as_bytes())))
            {
                return Some(if expired(attempt, now) {
                    AttemptStatus::Expired
                } else {
                    AttemptStatus::Pending
                });
            }
        }
        let outcomes = self.outcomes.lock().unwrap_or_else(PoisonError::into_inner);
        outcomes
            .iter()
            .find(|(id, outcome)| {
                now.saturating_sub(outcome.at) <= ATTEMPT_TTL_SECS
                    && bool::from(id.as_bytes().ct_eq(attempt_id.as_bytes()))
            })
            .map(|(_, outcome)| outcome.status)
    }
}

impl Core {
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&McpAuthStore) -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let core = self.clone();
        tokio::task::spawn_blocking(move || work(&core.store)).await
    }

    fn epoch(&self, id: &McpAuthKeyId) -> u64 {
        self.epochs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    fn bump_epoch(&self, id: &McpAuthKeyId) {
        *self
            .epochs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.clone())
            .or_default() += 1;
    }

    fn unsaved_login(&self, id: &McpAuthKeyId) -> Option<StoredLogin> {
        self.unsaved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn forget_unsaved(&self, id: &McpAuthKeyId) -> Option<StoredLogin> {
        self.unsaved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
    }

    async fn get(
        self: &Arc<Self>,
        id: &McpAuthKeyId,
    ) -> Result<anyhow::Result<Option<StoredLogin>>, tokio::task::JoinError> {
        if let Some(login) = self.unsaved_login(id) {
            return Ok(Ok(Some(login)));
        }
        let lookup = id.clone();
        self.blocking(move |store| store.get(&lookup)).await
    }

    async fn stored(self: &Arc<Self>, id: &McpAuthKeyId) -> Result<StoredLogin, LoginError> {
        self.get(id)
            .await
            .map_err(anyhow::Error::from)
            .and_then(|login| login)
            .map_err(LoginError::Store)?
            .ok_or(LoginError::NotLoggedIn)
    }

    async fn remove(self: &Arc<Self>, id: &McpAuthKeyId) -> Result<(), LoginError> {
        let removed = id.clone();
        self.blocking(move |store| store.remove(&removed))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|removed| removed)
            .map(|_| {
                self.forget_unsaved(id);
            })
            .map_err(LoginError::Store)
    }

    async fn load_blocking(self: &Arc<Self>, id: &McpAuthKeyId) -> Result<StoredLogin, TokenError> {
        let login = self
            .get(id)
            .await
            .map_err(|_| TokenError::Interrupted)?
            .map_err(|error| TokenError::Store(Arc::new(error)))?
            .ok_or(TokenError::NotLoggedIn)?;
        if login.needs_login {
            return Err(TokenError::NeedsLogin);
        }
        Ok(login)
    }

    async fn persist(self: &Arc<Self>, login: StoredLogin) -> Result<(), TokenError> {
        let id = login.key.id();
        self.blocking(move |store| store.put(login))
            .await
            .map_err(|_| TokenError::Interrupted)?
            .map_err(|error| TokenError::Store(Arc::new(error)))?;
        self.forget_unsaved(&id);
        Ok(())
    }

    async fn refresh_locked(
        self: &Arc<Self>,
        id: &McpAuthKeyId,
        seen: Option<String>,
        forced: bool,
        clock: Clock,
    ) -> Result<String, TokenError> {
        let lock = self.key_lock(id);
        let _guard = lock.lock().await;
        let now = clock();
        let login = self.load_blocking(id).await?;
        if self.unsaved_login(id).is_some() {
            if let Err(error) = self.persist(login.clone()).await {
                tracing::warn!(target: "server.mcp_auth", %error, "retrying to store a refreshed MCP token failed");
            }
        }
        if let Some(token) = usable_token(&login, now) {
            if !forced || Some(&token) != seen.as_ref() {
                return Ok(token);
            }
        }
        let Some(refresh_token) = login
            .token
            .as_ref()
            .and_then(|token| token.refresh_token.clone())
        else {
            if usable_token(&login, now).is_some() {
                return Err(TokenError::Rejected);
            }
            self.mark_needs_login(login).await?;
            return Err(TokenError::NeedsLogin);
        };
        match mcp_oauth::refresh(
            &self.http,
            &login.auth_server,
            &login.client,
            &login.resource,
            &refresh_token,
        )
        .await
        {
            Ok(token) => {
                let access_token = token.access_token.clone();
                let refreshed = StoredLogin {
                    token: Some(token),
                    ..login
                };
                if let Err(error) = self.persist(refreshed.clone()).await {
                    tracing::warn!(target: "server.mcp_auth", %error, "storing a refreshed MCP token failed; keeping it in memory");
                    self.unsaved
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id.clone(), refreshed);
                }
                Ok(access_token)
            }
            Err(error) if error.needs_login() => {
                self.mark_needs_login(login).await?;
                Err(TokenError::NeedsLogin)
            }
            Err(error) => Err(TokenError::Transient(Arc::new(error))),
        }
    }

    async fn mark_needs_login(self: &Arc<Self>, login: StoredLogin) -> Result<(), TokenError> {
        let name = login.key.name().to_string();
        let command = login.key.login_command();
        self.persist(StoredLogin {
            needs_login: true,
            ..login
        })
        .await?;
        if let Some(notifier) = &self.notifier {
            notifier.notify(
                "MCP server login expired",
                &format!(
                    "The MCP server \"{name}\" needs a new login. Run `{command}`; structured sessions that started without it then restart once idle."
                ),
            );
        }
        Ok(())
    }

    async fn exchange_code(
        self: &Arc<Self>,
        attempt: Attempt,
        code: String,
    ) -> Result<Completed, LoginError> {
        let id = attempt.key.id();
        let gate = self.cleanup_gate(&id);
        let waiting = WaitingExchange::new(&gate.waiting);
        let _exchanging = gate.lock.read().await;
        drop(waiting);
        let token = mcp_oauth::exchange_code(
            &self.http,
            &attempt.discovery,
            &attempt.client,
            &attempt.client.redirect_uri,
            &code,
            &attempt.verifier,
        )
        .await?;
        let key = attempt.key.clone();
        let issued = token.clone();
        let login = StoredLogin {
            key: attempt.key,
            resource: attempt.discovery.resource,
            client: attempt.client,
            auth_server: attempt.discovery.auth_server,
            scopes: attempt.discovery.scopes,
            token: Some(token),
            needs_login: false,
        };
        let verified =
            match mcp_oauth::verify_access(&self.http, &login.resource, &issued.access_token).await
            {
                Ok(false) => {
                    self.revoke_detached(login, Vec::new());
                    return Err(LoginError::VerificationRejected);
                }
                reached => reached.unwrap_or(false),
            };
        let unstored = login.clone();
        let replaced = {
            let lock = self.key_lock(&id);
            let _guard = lock.lock().await;
            if self.epoch(&id) != attempt.epoch {
                self.revoke_detached(login, Vec::new());
                return Err(LoginError::UnknownAttempt);
            }
            let lookup = id.clone();
            let stored = self
                .blocking(move |store| {
                    let replaced = store.get(&lookup)?;
                    anyhow::Ok((replaced, store.put(login)))
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|stored| stored);
            let (replaced, written) = match stored {
                Ok(read) => read,
                Err(error) => {
                    tracing::warn!(target: "server.mcp_auth", %error, "not revoking the tokens of an unstored MCP login: the stored login could not be read");
                    return Err(LoginError::Store(error));
                }
            };
            if let Err(error) = written {
                self.revoke_unstored_detached(unstored);
                return Err(LoginError::Store(error));
            }
            self.forget_unsaved(&id).or(replaced)
        };
        if let Some(replaced) = replaced {
            let keep = [Some(issued.access_token), issued.refresh_token]
                .into_iter()
                .flatten()
                .collect();
            self.revoke_detached(replaced, keep);
        }
        Ok(Completed { id, key, verified })
    }

    fn revoke_unstored_detached(self: &Arc<Self>, unstored: StoredLogin) {
        let core = self.clone();
        tokio::spawn(async move {
            let id = unstored.key.id();
            let gate = core.cleanup_gate(&id);
            let _cleaning = gate.lock.write().await;
            let lock = core.key_lock(&id);
            let _guard = lock.lock().await;
            let lookup = id.clone();
            let held = match core
                .blocking(move |store| store.get(&lookup))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|read| read)
            {
                Ok(stored) => stored,
                Err(error) => {
                    tracing::warn!(target: "server.mcp_auth", %error, "not revoking the tokens of an unstored MCP login: the stored login could not be read");
                    return;
                }
            };
            let keep: Vec<String> = [held, core.unsaved_login(&id)]
                .iter()
                .flatten()
                .flat_map(secrets)
                .collect();
            if let Err(error) = core.revoke(&unstored, &keep).await {
                tracing::warn!(target: "server.mcp_auth", %error, "revoking replaced MCP tokens failed");
            }
        });
    }

    fn revoke_detached(self: &Arc<Self>, login: StoredLogin, keep: Vec<String>) {
        let core = self.clone();
        tokio::spawn(async move {
            if let Err(error) = core.revoke(&login, &keep).await {
                tracing::warn!(target: "server.mcp_auth", %error, "revoking replaced MCP tokens failed");
            }
        });
    }

    async fn revoke(&self, login: &StoredLogin, keep: &[String]) -> Result<(), OAuthError> {
        let Some(token) = &login.token else {
            return Ok(());
        };
        let tokens = token
            .refresh_token
            .iter()
            .map(|refresh| (refresh, "refresh_token"))
            .chain([(&token.access_token, "access_token")])
            .filter(|(secret, _)| !keep.contains(secret));
        let mut failure = None;
        for (secret, hint) in tokens {
            match mcp_oauth::revoke(
                &self.http,
                &login.auth_server,
                &login.client,
                &login.resource,
                secret,
                hint,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn cleanup_gate(&self, id: &McpAuthKeyId) -> Arc<CleanupGate> {
        self.cleanup_gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.clone())
            .or_default()
            .clone()
    }

    fn key_lock(&self, id: &McpAuthKeyId) -> Arc<tokio::sync::Mutex<()>> {
        self.key_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.clone())
            .or_default()
            .clone()
    }
}

fn access_token(login: &StoredLogin) -> Option<String> {
    login.token.as_ref().map(|token| token.access_token.clone())
}

fn secrets(login: &StoredLogin) -> Vec<String> {
    login.token.iter().fold(Vec::new(), |mut secrets, token| {
        secrets.push(token.access_token.clone());
        secrets.extend(token.refresh_token.clone());
        secrets
    })
}

fn usable_token(login: &StoredLogin, now: u64) -> Option<String> {
    let token = login.token.as_ref()?;
    token_is_fresh(token, now).then(|| token.access_token.clone())
}

fn token_is_fresh(token: &TokenSet, now: u64) -> bool {
    let skew = if token.refresh_token.is_some() {
        match (token.issued_at, token.expires_at) {
            (Some(issued), Some(expires)) => {
                REFRESH_SKEW_SECS.min(expires.saturating_sub(issued) / 10)
            }
            _ => REFRESH_SKEW_SECS,
        }
    } else {
        0
    };
    token
        .expires_at
        .is_none_or(|expires_at| now.saturating_add(skew) < expires_at)
}

fn expired(attempt: &Attempt, now: u64) -> bool {
    now.saturating_sub(attempt.started_at) > ATTEMPT_TTL_SECS
}

fn record(
    outcomes: &Mutex<HashMap<String, AttemptOutcome>>,
    now: u64,
    attempt_id: &str,
    state: &str,
    status: AttemptStatus,
) {
    let mut outcomes = outcomes.lock().unwrap_or_else(PoisonError::into_inner);
    outcomes.retain(|_, outcome| now.saturating_sub(outcome.at) <= ATTEMPT_TTL_SECS);
    outcomes.insert(
        attempt_id.to_string(),
        AttemptOutcome {
            status,
            at: now,
            state: state.to_string(),
        },
    );
}

fn parse_redirect(raw: &str, registered: &str) -> Result<Answer, LoginError> {
    let url = Url::parse(raw.trim()).map_err(|_| LoginError::InvalidCallback("not a URL"))?;
    let registered =
        Url::parse(registered).map_err(|_| LoginError::InvalidCallback("not a URL"))?;
    let same_target = url.scheme() == registered.scheme()
        && url.host() == registered.host()
        && url.port_or_known_default() == registered.port_or_known_default()
        && url.path() == registered.path();
    if !same_target {
        return Err(LoginError::InvalidCallback(
            "the URL is not the login's redirect address",
        ));
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let state = param("state").ok_or(LoginError::InvalidCallback("the URL has no state"))?;
    let code = match (param("code"), param("error")) {
        (_, Some(_)) => None,
        (Some(code), None) => Some(code),
        (None, None) => return Err(LoginError::InvalidCallback("the URL has no code")),
    };
    Ok(Answer {
        code,
        state,
        iss: param("iss"),
    })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(issued_at: Option<u64>, expires_at: Option<u64>, refresh: bool) -> TokenSet {
        TokenSet {
            access_token: "access".into(),
            expires_at,
            issued_at,
            refresh_token: refresh.then(|| "refresh".into()),
        }
    }

    #[test]
    fn a_short_lived_token_is_not_refreshed_the_moment_it_is_issued() {
        let short = token(Some(1000), Some(1030), true);
        assert!(token_is_fresh(&short, 1000));
        assert!(token_is_fresh(&short, 1026));
        assert!(!token_is_fresh(&short, 1027));

        let hour = token(Some(1000), Some(4600), true);
        assert!(token_is_fresh(&hour, 4539));
        assert!(!token_is_fresh(&hour, 4540));

        let legacy = token(None, Some(1030), true);
        assert!(!token_is_fresh(&legacy, 1000));

        let unrefreshable = token(Some(1000), Some(1030), false);
        assert!(token_is_fresh(&unrefreshable, 1029));
        assert!(!token_is_fresh(&unrefreshable, 1030));
    }
}
