//! Live progress of in-flight `POST /api/sessions` creates, keyed by the
//! request's `idempotency_key` and polled by the web wizard.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::session::config::repo_config::HookProgress;

const MAX_OUTPUT_LINES: usize = 200;
const MAX_LINE_CHARS: usize = 400;
/// How long a failed create's response is replayed to a retry with its key. The
/// web client keeps retrying an unresolved create for as long (`pendingCreates.ts`).
const FAILURE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Live failures remembered at once. A live one is never evicted, since a client may still
/// retry its key; at the cap, new keyed creates are refused until entries expire.
const MAX_FAILURES: usize = 4096;
const MAX_FAILURE_MESSAGE_CHARS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateStage {
    Preparing,
    PullingImage,
    StartingContainer,
    RunningHooks,
    Starting,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateProgressSnapshot {
    pub stage: CreateStage,
    /// The `on_create` command currently running.
    pub hook: Option<String>,
    /// Most recent hook output lines, oldest first.
    pub output: Vec<String>,
    /// Set once the Session's row exists, so a Client can open it while the create runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateProgressVisibility {
    WebReadable,
    UnixOwnerOnly,
}

pub struct CreateProgress {
    state: Mutex<State>,
    visibility: CreateProgressVisibility,
    /// Wakes long-polls when the Session is named or the create ends.
    changed: tokio::sync::Notify,
}

struct State {
    stage: CreateStage,
    hook: Option<String>,
    output: VecDeque<String>,
    session_id: Option<String>,
}

/// Unregistered, for a create without an idempotency key: nothing polls it,
/// but its failure still reports the stage.
impl Default for CreateProgress {
    fn default() -> Self {
        Self::new(CreateProgressVisibility::UnixOwnerOnly)
    }
}

impl CreateProgress {
    fn new(visibility: CreateProgressVisibility) -> Self {
        Self {
            state: Mutex::new(State {
                stage: CreateStage::Preparing,
                hook: None,
                output: VecDeque::new(),
                session_id: None,
            }),
            visibility,
            changed: tokio::sync::Notify::new(),
        }
    }

    pub fn set_stage(&self, stage: CreateStage) {
        self.state.lock().expect("create progress poisoned").stage = stage;
    }

    pub fn set_session_id(&self, id: &str) {
        self.state
            .lock()
            .expect("create progress poisoned")
            .session_id = Some(id.to_owned());
        self.changed.notify_waiters();
    }

    pub fn record(&self, progress: HookProgress) {
        let mut state = self.state.lock().expect("create progress poisoned");
        match progress {
            HookProgress::Started(cmd) => {
                state.stage = CreateStage::RunningHooks;
                state.hook = Some(cmd);
            }
            HookProgress::Output(line) => {
                if state.output.len() == MAX_OUTPUT_LINES {
                    state.output.pop_front();
                }
                state
                    .output
                    .push_back(line.chars().take(MAX_LINE_CHARS).collect());
            }
        }
    }

    /// The stage alone, which a failure may report whoever made the request.
    pub fn stage(&self) -> CreateStage {
        self.state.lock().expect("create progress poisoned").stage
    }

    pub(crate) fn snapshot(&self) -> CreateProgressSnapshot {
        let state = self.state.lock().expect("create progress poisoned");
        CreateProgressSnapshot {
            stage: state.stage,
            hook: state.hook.clone(),
            output: state.output.iter().cloned().collect(),
            session_id: state.session_id.clone(),
        }
    }
}

/// A failed create's response. A retry whose first response was lost gets it
/// back, with the original `stage` and `reference`, instead of running the
/// create, and its hooks, again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFailure {
    pub status: axum::http::StatusCode,
    pub code: &'static str,
    pub message: String,
    pub stage: CreateStage,
    /// The `X-Request-Id` of the attempt that failed, as logged with it.
    pub reference: String,
}

impl CreateFailure {
    /// The one place a failure message is capped.
    pub fn new(
        status: axum::http::StatusCode,
        code: &'static str,
        message: &str,
        stage: CreateStage,
        reference: &str,
    ) -> Self {
        Self {
            status,
            code,
            message: message.chars().take(MAX_FAILURE_MESSAGE_CHARS).collect(),
            stage,
            reference: reference.to_owned(),
        }
    }
}

impl axum::response::IntoResponse for CreateFailure {
    fn into_response(self) -> axum::response::Response {
        (
            self.status,
            axum::Json(serde_json::json!({
                "error": self.code,
                "message": self.message,
                "stage": self.stage,
                "reference": self.reference,
            })),
        )
            .into_response()
    }
}

pub struct CreateProgressRegistry {
    /// Random per daemon run: a retry naming another run's id is refused when its key
    /// is unknown here, since that run's in-memory replay record is gone.
    boot_id: String,
    live: Arc<Mutex<HashMap<String, Arc<CreateProgress>>>>,
    failures: Mutex<HashMap<String, (Instant, CreateFailure)>>,
}

/// Removes its key from the registry when the create finishes.
pub struct CreateProgressRegistration {
    map: Arc<Mutex<HashMap<String, Arc<CreateProgress>>>>,
    key: String,
    pub progress: Arc<CreateProgress>,
}

impl Drop for CreateProgressRegistration {
    fn drop(&mut self) {
        let mut map = self.map.lock().expect("create progress registry poisoned");
        // A retry sharing the key may have replaced this entry; leave its entry alone.
        if map
            .get(&self.key)
            .is_some_and(|p| Arc::ptr_eq(p, &self.progress))
        {
            map.remove(&self.key);
        }
        drop(map);
        self.progress.changed.notify_waiters();
    }
}

impl Default for CreateProgressRegistry {
    fn default() -> Self {
        Self {
            boot_id: uuid::Uuid::new_v4().to_string(),
            live: Default::default(),
            failures: Default::default(),
        }
    }
}

impl CreateProgressRegistry {
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    pub fn register(
        &self,
        key: &str,
        visibility: CreateProgressVisibility,
    ) -> CreateProgressRegistration {
        let progress = Arc::new(CreateProgress::new(visibility));
        self.live
            .lock()
            .expect("create progress registry poisoned")
            .insert(key.to_string(), Arc::clone(&progress));
        CreateProgressRegistration {
            map: Arc::clone(&self.live),
            key: key.to_string(),
            progress,
        }
    }

    pub fn snapshot(
        &self,
        key: &str,
        local: Option<&super::principal::Principal>,
    ) -> Option<CreateProgressSnapshot> {
        self.visible(key, local).map(|p| p.snapshot())
    }

    /// Like `snapshot`, but first waits up to `timeout` for the create to name its Session or end.
    pub async fn snapshot_once_named(
        &self,
        key: &str,
        local: Option<&super::principal::Principal>,
        timeout: Duration,
    ) -> Option<CreateProgressSnapshot> {
        let progress = self.visible(key, local)?;
        let named_or_ended = async {
            loop {
                let changed = progress.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let named = progress
                    .state
                    .lock()
                    .expect("create progress poisoned")
                    .session_id
                    .is_some();
                if named || !self.is_live(key, &progress) {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(timeout, named_or_ended).await;
        Some(progress.snapshot())
    }

    fn visible(
        &self,
        key: &str,
        local: Option<&super::principal::Principal>,
    ) -> Option<Arc<CreateProgress>> {
        self.live
            .lock()
            .expect("create progress registry poisoned")
            .get(key)
            .filter(|p| {
                p.visibility == CreateProgressVisibility::WebReadable
                    || super::principal::authorize(
                        local,
                        super::principal::Capability::CreationProgress,
                    )
            })
            .cloned()
    }

    /// Whether a create holds `key`, whoever may read its progress.
    pub fn is_registered(&self, key: &str) -> bool {
        self.live
            .lock()
            .expect("create progress registry poisoned")
            .contains_key(key)
    }

    fn is_live(&self, key: &str, progress: &Arc<CreateProgress>) -> bool {
        self.live
            .lock()
            .expect("create progress registry poisoned")
            .get(key)
            .is_some_and(|p| Arc::ptr_eq(p, progress))
    }

    /// Record before the create releases its idempotency lock, so a waiting retry sees it.
    /// The cap is soft: creates admitted by `has_failure_capacity` still record.
    pub fn record_failure(&self, key: &str, failure: CreateFailure) {
        let mut failures = self.failures.lock().expect("create failures poisoned");
        if failures.len() >= MAX_FAILURES {
            failures.retain(|_, (at, _)| at.elapsed() < FAILURE_TTL);
        }
        failures.insert(key.to_string(), (Instant::now(), failure));
    }

    /// Whether a new keyed create may run: false while the cap is full of live failures.
    pub fn has_failure_capacity(&self) -> bool {
        let mut failures = self.failures.lock().expect("create failures poisoned");
        if failures.len() >= MAX_FAILURES {
            failures.retain(|_, (at, _)| at.elapsed() < FAILURE_TTL);
        }
        failures.len() < MAX_FAILURES
    }

    pub fn recent_failure(&self, key: &str) -> Option<CreateFailure> {
        self.failures
            .lock()
            .expect("create failures poisoned")
            .get(key)
            .filter(|(at, _)| at.elapsed() < FAILURE_TTL)
            .map(|(_, failure)| failure.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_failure_map_keeps_every_live_failure_and_refuses_new_creates() {
        let registry = CreateProgressRegistry::default();
        let failure = |n: usize| CreateFailure {
            status: axum::http::StatusCode::BAD_REQUEST,
            code: "create_failed",
            message: format!("failure {n}"),
            stage: CreateStage::Preparing,
            reference: format!("ref-{n}"),
        };
        for n in 0..MAX_FAILURES {
            assert!(registry.has_failure_capacity());
            registry.record_failure(&format!("k{n}"), failure(n));
        }
        assert!(!registry.has_failure_capacity());
        // A create admitted before the cap filled still records, and nothing live is lost.
        registry.record_failure("late", failure(MAX_FAILURES));
        assert_eq!(registry.recent_failure("k0"), Some(failure(0)));
        assert_eq!(registry.recent_failure("late"), Some(failure(MAX_FAILURES)));

        let long = CreateFailure::new(
            axum::http::StatusCode::BAD_REQUEST,
            "create_failed",
            &"x".repeat(5000),
            CreateStage::Preparing,
            "ref",
        );
        assert_eq!(long.message.len(), MAX_FAILURE_MESSAGE_CHARS);
    }

    #[test]
    fn progress_tracks_hooks_caps_output_and_unregisters_on_drop() {
        let registry = CreateProgressRegistry::default();
        let reg = registry.register("k", CreateProgressVisibility::WebReadable);
        assert_eq!(
            registry.snapshot("k", None).unwrap().stage,
            CreateStage::Preparing
        );

        reg.progress
            .record(HookProgress::Started("npm install".into()));
        for i in 0..MAX_OUTPUT_LINES + 5 {
            reg.progress
                .record(HookProgress::Output(format!("line {i}")));
        }
        reg.progress
            .record(HookProgress::Output("x".repeat(MAX_LINE_CHARS * 2)));

        let snap = registry.snapshot("k", None).unwrap();
        assert_eq!(snap.stage, CreateStage::RunningHooks);
        assert_eq!(snap.hook.as_deref(), Some("npm install"));
        assert_eq!(snap.output.len(), MAX_OUTPUT_LINES);
        assert_eq!(snap.output[0], "line 6");
        assert_eq!(snap.output.last().unwrap().len(), MAX_LINE_CHARS);

        drop(reg);
        assert!(registry.snapshot("k", None).is_none());
    }

    #[tokio::test]
    async fn a_long_poll_answers_as_soon_as_the_session_is_named_or_the_create_ends() {
        let registry = CreateProgressRegistry::default();
        let wait = Duration::from_secs(60);
        assert!(registry
            .snapshot_once_named("k", None, wait)
            .await
            .is_none());

        let reg = registry.register("k", CreateProgressVisibility::WebReadable);
        let named = registry.snapshot_once_named("k", None, wait);
        tokio::pin!(named);
        assert!(futures_util::poll!(&mut named).is_pending());
        reg.progress.set_session_id("s1");
        let snap = named.await.unwrap();
        assert_eq!(snap.session_id.as_deref(), Some("s1"));
        assert_eq!(snap.stage, CreateStage::Preparing);

        let reg = registry.register("k2", CreateProgressVisibility::WebReadable);
        let ended = registry.snapshot_once_named("k2", None, wait);
        tokio::pin!(ended);
        assert!(futures_util::poll!(&mut ended).is_pending());
        drop(reg);
        assert_eq!(ended.await.unwrap().session_id, None);
    }
}
