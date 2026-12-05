//! Shared session-domain service handle.
//!
//! Holds the narrow set of daemon state the session create/turn paths need
//! (live instances, ACP supervisor, storage file-watch, per-instance locks,
//! telemetry counter), so those paths can be driven by callers that do not
//! hold the HTTP `AppState`: today the HTTP handlers, next the plugin host
//! RPCs (#2897). `AppState` constructs one and keeps cloned handles to the
//! same underlying state, so both views stay consistent; neither owns the
//! other, which avoids an `AppState`/`PluginHost` reference cycle.

use crate::daemon::NativePreparationExt;
use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::daemon::{CreationPhase, CreationProgress};
use crate::server::session_spawn::{spawn_structured_session, SpawnOutcome, StructuredSessionSpec};
use crate::session::{Instance, PluginCreateIdempotency, SessionStore};

pub(crate) struct RecoverySnapshot {
    row: Instance,
    pub recovery: Option<crate::session::SessionRecovery>,
    pub context_resume_available: bool,
}

impl RecoverySnapshot {
    pub(crate) fn matches(&self, row: &Instance) -> bool {
        self.row.source_profile == row.source_profile
            && self.row.view == row.view
            && self.row.created_at == row.created_at
            && self.row.lifecycle_generation == row.lifecycle_generation
            && self.row.conversation_state().matches_checkpoint(row)
            && self.row.acp_establishment == row.acp_establishment
            && self.row.command == row.command
            && self.row.extra_args == row.extra_args
            && self.row.resume_probe_failed_sid == row.resume_probe_failed_sid
            && self.row.omp_capture_generation == row.omp_capture_generation
            && self.row.capture_started_at == row.capture_started_at
    }
}

/// A create currently being built for a `(plugin_id, idempotency_key)` scope.
/// Present only between the idempotency claim and the end of the build, so a
/// concurrent retry of the same key waits for the winner instead of
/// provisioning a second worktree.
struct CreateInFlight {
    payload_hash: String,
    notify: Arc<tokio::sync::Notify>,
}

/// What `try_claim_in_flight` decided for a plugin create request.
enum ClaimOutcome {
    /// This caller owns the build; it must drop the returned guard on every
    /// exit path so waiters wake up.
    Claimed,
    /// An identical request is mid-build.
    Wait,
    /// The same key is mid-build with a different payload.
    Conflict,
}

/// A shared prompt submission guard: released once every holder is done,
/// so an owned task can keep admission order after its caller is dropped.
pub(crate) type SubmissionHold = Arc<tokio::sync::OwnedMutexGuard<()>>;

/// Marker error for a plugin create that reused an idempotency key with a
/// different request payload. Callers downcast it the same way the HTTP
/// handler downcasts `SessionBuildPanicked` / `HooksNeedTrust`.
#[derive(Debug)]
pub(crate) struct IdempotencyConflict {
    pub key: String,
}

impl std::fmt::Display for IdempotencyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "idempotency key {:?} was already used with a different request payload",
            self.key
        )
    }
}

impl std::error::Error for IdempotencyConflict {}

#[derive(Debug, thiserror::Error)]
#[error("the prior creation is not finalized; its outcome is unknown")]
pub(crate) struct CreationUnfinalized;

/// Read-only resolution of a plugin create-idempotency key, so a caller can
/// decide whether to charge admission before building the session (#2897).
pub(crate) enum CreateIdempotencyProbe {
    /// A prior create with this plugin/key/payload already exists; replay it.
    Replay(Box<Instance>),
    /// No prior create matches; this is a genuinely new create.
    New,
}

/// Result of matching a plugin create request against the persisted sessions.
enum IdempotentMatch {
    /// Same plugin, key, and payload: return this existing session.
    Same(Box<Instance>),
    Pending,
    /// Same plugin and key, different payload: refuse.
    Conflict,
    /// No session carries this plugin/key pair.
    None,
}

/// Runs when a mutation did not reach disk: restores the instance, or records a retry.
type Undo = Box<dyn FnOnce(&mut crate::session::Instance) + Send>;

/// The `Instance` fields `mutate_instance_persisted` copies from memory to
/// disk. Deliberately explicit: the disk write no longer re-runs the caller's
/// closure, so a field that is not listed here is simply not persisted.
struct MirroredFields {
    /// The mutation cleared `pending_initial_turn`, so the disk row must drop it in the same write.
    pending_turn_cleared: bool,
    /// `(lifecycle_generation, text, error, error_code)` of a failed pending turn; applied
    /// only to a disk row of the same launch and turn.
    pending_turn_failure: Option<(u64, String, String, Option<String>)>,
    queued_prompts: Vec<crate::daemon::QueuedPromptEntry>,
    queued_prompt_next_seq: u64,
    idle_dormant_since: Option<crate::time::Timestamp>,
    /// Mirrored as `disk || memory`: the flag only ever turns on.
    default_instructions_sent: bool,
    /// Mirrored as `disk = max(disk, memory)`, not copied, because the field is
    /// documented monotone non-decreasing and disk can legitimately lead memory
    /// when a peer process touched the row.
    ///
    /// Note what that means for the callers that do not advance it themselves
    /// (edit / remove / clear / the dormancy clear): the max is NOT a no-op for
    /// them. It runs against the disk row, so whenever memory leads disk those
    /// mutations flush memory's value too. That is intended. Since #3465 and
    /// #3481 removed the passive stamps, a leading memory value can only have
    /// come from a real user gesture that has not reached disk yet, so
    /// persisting it opportunistically is correct rather than fabricated.
    ///
    /// It is also safe in the direction #3465 cares about: a max advances
    /// recency but never clears `archived_at` / `snoozed_until` /
    /// `idle_dormant_since`, so no queue mutation can lift a sink. Writing this
    /// as `touch_last_accessed()` would.
    last_accessed_at: Option<crate::time::Timestamp>,
}

/// The plugin, session and surface a queued prompt came from.
#[derive(Debug, Clone, Default)]
pub(crate) struct QueueSender {
    pub plugin: Option<String>,
    pub session: Option<String>,
    pub origin: crate::daemon::PromptOrigin,
}

/// Append `text` to the instance's queue, or update the row already holding `prompt_id`.
fn enqueue_row(
    inst: &mut crate::session::Instance,
    prompt_id: String,
    text: String,
    attachments: Vec<crate::daemon::PromptAttachmentRef>,
    origin_device: Option<String>,
    sender: QueueSender,
) -> crate::daemon::QueuedPromptEntry {
    let QueueSender {
        plugin: origin_plugin,
        session: origin_session,
        origin,
    } = sender;
    inst.last_accessed_at = inst
        .last_accessed_at
        .max(Some(crate::time::Timestamp::now()));
    if let Some(existing) = inst.queued_prompts.iter_mut().find(|q| q.id == prompt_id) {
        // A repost of unchanged content (a client restoring its cache) keeps the
        // sender; other content is the poster's.
        if existing.text != text || existing.attachments != attachments {
            existing.origin_plugin = origin_plugin.clone();
            existing.origin_session = origin_session.clone();
            existing.origin = origin;
        }
        existing.text = text.clone();
        existing.attachments = attachments.clone();
        tracing::info!(
            target: "acp.queue",
            session = %inst.id,
            prompt_id = %existing.id,
            seq = existing.seq,
            origin_plugin = ?existing.origin_plugin,
            origin_session = ?existing.origin_session,
            origin = ?existing.origin,
            repost = true,
            "prompt enqueued"
        );
        return existing.clone();
    }
    let seq = inst.queued_prompt_next_seq;
    inst.queued_prompt_next_seq = seq.saturating_add(1);
    let entry = crate::daemon::QueuedPromptEntry {
        id: prompt_id.clone(),
        seq,
        text: text.clone(),
        attachments: attachments.clone(),
        // The server's clock, drawn in the same critical section that
        // assigns `seq`, so row order and stamp order agree and the
        // resume admission can order rows against the park (#4092).
        created_at: crate::time::Timestamp::now().to_rfc3339(),
        origin_device: origin_device.clone(),
        origin_plugin: origin_plugin.clone(),
        origin_session: origin_session.clone(),
        origin,
    };
    tracing::info!(
        target: "acp.queue",
        session = %inst.id,
        prompt_id = %entry.id,
        seq,
        origin_plugin = ?entry.origin_plugin,
        origin_session = ?entry.origin_session,
        origin = ?entry.origin,
        repost = false,
        "prompt enqueued"
    );
    inst.queued_prompts.push(entry.clone());
    entry
}

/// The blocking writer owns completion and ordering even if its caller is cancelled.
struct PersistedMutation {
    epoch: Arc<std::sync::atomic::AtomicU64>,
    _ordered: tokio::sync::OwnedMutexGuard<()>,
    _reload: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl Drop for PersistedMutation {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A queue mutation could not be written to disk and was undone.
#[derive(Debug)]
pub(crate) struct QueuePersistFailed;

pub(crate) struct IdleDormancy {
    pub stamp: crate::time::Timestamp,
    context: crate::acp::state::NativeEventContext,
    storage: crate::session::Storage,
    _transaction: PersistedMutation,
}

#[derive(Debug, thiserror::Error)]
#[error("idle dormancy observation changed")]
struct IdleDormancyDeclined;

/// Cap on queue depth per session. The queue lives on the `Instance` and every mutation
/// rewrites the whole profile session file, so depth costs disk I/O on each enqueue rather
/// than just memory.
pub(crate) const MAX_QUEUED_PROMPTS_PER_SESSION: usize = 100;

/// How many delivered prompt ids a session remembers, see
/// [`SessionService::was_prompt_delivered`].
const MAX_DELIVERED_PROMPT_IDS: usize = MAX_QUEUED_PROMPTS_PER_SESSION;

/// Cap on a single queued prompt's text. Unlike `/acp/prompt`, which streams straight to the
/// agent, this text is persisted and rewritten on every subsequent queue mutation, so
/// 256 KiB bounds that rewrite.
pub(crate) const MAX_QUEUED_TEXT_BYTES: usize = 256 * 1024;

/// Whether a session's queue can take a prompt, see [`SessionService::check_queue_room`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueRoom {
    Available,
    TextTooLarge,
    Full,
}

/// Result of `SessionService::edit_queued_prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditQueuedOutcome {
    Updated,
    /// No row with that `prompt_id` in the session's queue.
    NotFound,
    /// The edit would leave a row with neither text nor attachments, which the
    /// drain cannot deliver. Refused at the door: the drain now retires such a
    /// row rather than wedging on it, but silently discarding what the user
    /// typed is a worse outcome than a 400.
    WouldEmpty,
}

/// Pick the leading drain batch from a session's queue and its combined text,
/// matching the client's `useAcpSession` split exactly: a clear-command row at
/// the head fires as its own turn; otherwise the leading run of non-clear rows
/// combines with blank-line separators (empty-text rows skipped). An agent with
/// no clear aliases combines the whole queue. Pure, so the boundary logic is
/// unit-tested without a live worker.
fn queue_drain_batch<'a>(
    queue: &'a [crate::daemon::QueuedPromptEntry],
    profile: &crate::acp::agent_profiles::AgentProfile,
) -> (&'a [crate::daemon::QueuedPromptEntry], String) {
    if queue.is_empty() {
        return (&[], String::new());
    }
    let batch_end = if profile.is_solo_command(&queue[0].text) {
        1
    } else {
        queue
            .iter()
            .position(|e| profile.is_solo_command(&e.text))
            .unwrap_or(queue.len())
    };
    // One turn has one origin, so a message never merges into another sender's.
    let batch_end = queue[..batch_end]
        .iter()
        .position(|e| {
            (e.origin, &e.origin_plugin, &e.origin_session)
                != (
                    queue[0].origin,
                    &queue[0].origin_plugin,
                    &queue[0].origin_session,
                )
        })
        .unwrap_or(batch_end);
    let sub = &queue[..batch_end];
    let combined = sub
        .iter()
        .map(|e| e.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (sub, combined)
}

pub(crate) struct NativeControlObservation {
    pub projection: crate::acp::state::NativeAvailabilityProjection,
    pub establishment_revision: Option<crate::acp::establishment::EstablishmentRevision>,
    wait: Option<crate::acp::state::NativeObservationWait>,
    identity: Option<(String, crate::time::Timestamp, u64)>,
    current: Option<crate::acp::state::CurrentNativeAvailability>,
    historical: Option<(u64, crate::acp::state::NativeEventSubject)>,
    control_seq: u64,
}

impl NativeControlObservation {
    pub(crate) fn is_contended(&self) -> bool {
        self.wait.is_some()
    }
}

pub struct SessionService {
    pub(crate) work: Arc<super::runtime::RuntimeWork>,
    native_state: std::sync::OnceLock<std::sync::Weak<super::AppState>>,
    creations_by_profile: std::sync::Mutex<HashMap<String, usize>>,
    active_creations: std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<CreationEntry>>>>,
    /// Live in-memory session list, shared with `AppState.instances`.
    pub instances: Arc<RwLock<Vec<Instance>>>,
    /// Per-instance mutation locks, shared with `AppState.instance_locks`.
    pub instance_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Storage change-notification service, shared with `AppState.file_watch`.
    pub file_watch: Arc<crate::file_watch::FileWatchService>,
    /// Opt-in telemetry create counter, shared with
    /// `AppState.telemetry_session_creates`.
    pub telemetry_session_creates: Arc<std::sync::atomic::AtomicU32>,
    /// Shared with `AppState.mutation_epoch`; invalidates snapshots at memory
    /// mutation and mirrored persistence completion.
    pub mutation_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Owns the per-session ACP agent subprocesses, shared with
    /// `AppState.acp_supervisor`.
    pub acp_supervisor:
        Arc<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
    /// Durable ACP event store, shared with `AppState.acp_event_store`. Used
    /// by the pending-turn drain to reload attachment blobs for a rate-limit
    /// resume continuation (#3028).
    pub acp_event_store: Arc<crate::acp::event_store::EventStore>,
    /// Live control-state projection, shared with `AppState.acp_control_cache`.
    /// The queue drain reads turn liveness from it so it agrees with prompt
    /// dispatch; see [`SessionService::fold_control_state`].
    pub acp_control_cache: Arc<crate::acp::control_cache::ControlStateCache>,
    /// Sessions held until the sandbox login they need exists.
    pub(crate) sandbox_login: Arc<crate::server::sandbox_login::SandboxLoginService>,
    /// In-flight plugin creates keyed by `(plugin_id, idempotency_key)`.
    /// Sync mutex: critical sections are tiny and never span an `await`.
    create_in_flight: std::sync::Mutex<HashMap<(String, String), CreateInFlight>>,
    /// Session ids with a pending-initial-turn drain in flight, so the create
    /// fast path and the reconciler tick cannot queue duplicate drains.
    /// Sync mutex: critical sections are tiny and never span an `await`.
    pending_drains: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Sessions whose consumed `default_instructions_sent` is not on disk yet.
    unpersisted_instruction_claims: std::sync::Mutex<std::collections::HashSet<String>>,
    /// `(session id, PendingInitialTurn::key)` of consumed initial turns whose clear never
    /// reached disk; a reload that restores the row must not type them again.
    unpersisted_clears: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// Per-session persist locks for `mutate_instance_persisted`, held across
    /// snapshot AND disk write so the two cannot be reordered. Distinct from
    /// the other two: the drains hold `prompt_locks` across `send_turn` and
    /// then call this path, so reusing either would self-deadlock.
    persist_locks: RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Mirrored mutations share this gate; disk sampling and native snapshot/adoption own it exclusively.
    reload_gate: Arc<RwLock<()>>,
    /// Per-session prompt-submission locks. See
    /// [`SessionService::prompt_submission`].
    prompt_locks: RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Recently delivered queue-row ids per session, newest last, so a re-POST
    /// of a delivered id is answered rather than queued again. In memory only.
    delivered_prompt_ids: std::sync::Mutex<HashMap<String, std::collections::VecDeque<String>>>,
    /// Test-only tap on [`SessionService::prompt_submission`], fired before it
    /// reaches `prompt_locks`. See [`SessionService::watch_submission_claims`].
    #[cfg(test)]
    submission_claims: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Holds a continuation install between its store read and its write, so a
    /// test can admit a prompt in that window.
    #[cfg(test)]
    install_barrier: std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<()>)>>,
    >,
    /// Single-use gate for loss between final admission/publication and native delivery.
    #[cfg(test)]
    native_prompt_send_gate: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    creation_commit_barrier: std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<()>)>>,
    >,
}

/// Who is asking the session service to act. Constructed only by the
/// transport layer (HTTP handler, plugin RPC connection context, MCP
/// transport, or the drain reconstructing a queued sender or the creator),
/// never decoded from a request payload,
/// so a caller cannot forge an identity (#2897).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionCaller {
    /// A human-facing surface (HTTP dashboard, TUI).
    User,
    /// A plugin worker, identified by its connection's plugin id.
    Plugin { plugin_id: String },
    /// A plugin delivering through `sessions.message.send`: any session, but the turn is
    /// marked as plugin-originated instead of passing for the user's.
    PluginMessage { plugin_id: String },
    /// Another session sending over MCP: any session, with the sender recorded on the turn.
    Session { session_id: String },
}

impl SessionCaller {
    fn message_origin(&self) -> Option<&str> {
        match self {
            Self::PluginMessage { plugin_id } => Some(plugin_id),
            Self::User | Self::Plugin { .. } | Self::Session { .. } => None,
        }
    }

    pub(crate) fn origin_session(&self) -> Option<&str> {
        match self {
            Self::Session { session_id } => Some(session_id),
            Self::User | Self::Plugin { .. } | Self::PluginMessage { .. } => None,
        }
    }
}

/// Why a caller may not open a turn on a session. Settled before any live
/// state is read, so an unauthorized caller learns nothing about what the
/// session is currently doing (#3685).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnAdmissionError {
    /// No session with this id.
    SessionNotFound,
    /// A plugin caller targeted a session it did not create.
    NotOwner,
}

impl From<TurnAdmissionError> for SendTurnError {
    fn from(e: TurnAdmissionError) -> Self {
        match e {
            TurnAdmissionError::SessionNotFound => Self::SessionNotFound,
            TurnAdmissionError::NotOwner => Self::NotOwner,
        }
    }
}

/// Typed outcome of [`SessionService::send_turn`], split by whether the
/// failure happened before or after the prompt was published into the event
/// stream, so callers can map each stage faithfully (the HTTP handler keeps
/// its exact pre-extraction status codes, and only fires the post-publish
/// smart-rename hook when a publish actually happened).
#[cfg_attr(test, derive(Debug))]
pub(crate) enum SendTurnError {
    /// Pre-publish: the session vanished (or was triaged) before the resume
    /// snapshot. Nothing was published; the honest answer is "not found",
    /// not a retryable worker_not_ready. See #1748.
    SessionNotFound,
    /// Pre-publish: a plugin caller targeted a session it did not create
    /// (user-created, another plugin's, or a legacy row). Nothing was
    /// published; no side effects ran.
    NotOwner,
    /// Pre-publish: the session's persisted explicit mode could not be
    /// re-asserted before a plugin-delivered turn. The prompt is withheld
    /// rather than run under an unconfirmed approval posture.
    ModeApplication(crate::acp::supervisor::SupervisorError),
    /// Pre-publish: reserving the resume slot failed (includes
    /// `SupervisorError::CapacityFull`). Nothing was published.
    ResumeFailed(crate::acp::supervisor::SupervisorError),
    /// Pre-publish: the worker did not become ready within
    /// `WORKER_READY_TIMEOUT` (slow sandbox / spawn). The worker is still
    /// coming; retryable, and nothing was published, so the transcript is
    /// not left with a prompt no agent ever received. See #1748 and #3172.
    WorkerNotReady,
    ControlStateUnavailable,
    /// Pre-publish: current qualified loss/refusal preserves the pending intent.
    Unavailable(crate::acp::state::AcpConnectionUnavailability),
    /// Pre-publish: the ready worker runs a different agent from the one the turn was classified
    /// for (a resume picked another agent). Nothing was published; retryable.
    AgentChanged,
    /// Pre-publish: `no_revive` was set and delivering this turn would have
    /// required resuming a worker that is not currently running.
    RevivalRefused,
    /// Post-publish: the forward found the resumed worker gone.
    WorkerLostAfterPublish,
    /// Post-publish: qualified channel loss refused the forward without replay.
    UnavailableAfterPublish(crate::acp::state::AcpConnectionUnavailability),
    /// Pre-publish: resuming the worker needs the sandbox login first.
    LoginRequired(crate::session::SandboxLoginRequired),
    /// Pre-publish: the sandbox login admission ran a `host_hooks.before_start` hook and it
    /// failed; the message is the hook's own error. The caller keeps the turn.
    HookFailed(String),
    /// Post-publish: the forward to the agent failed.
    Send(crate::acp::supervisor::SupervisorError),
}

impl SendTurnError {
    /// Whether the prompt reached the transcript before this error.
    pub(crate) fn published(&self) -> bool {
        matches!(
            self,
            Self::WorkerLostAfterPublish | Self::UnavailableAfterPublish(_) | Self::Send(_)
        )
    }
}

/// Outcome of [`SessionService::touch_and_wake_on_prompt`].
pub(crate) enum PromptTouch {
    /// Touched (and woken, if snoozed/idle-dormant); carries
    /// whether this specifically was the idle-dormant wake, the flag
    /// `prompt_dispatch_under_submission` and `send_turn` need.
    Touched {
        idle_dormant: bool,
        resume_reservation: Option<crate::acp::supervisor::ResumeReservation>,
    },
    /// `no_revive` was set and the session needed snoozed/idle-dormant
    /// revival to accept this prompt; refused before any mutation.
    RevivalRefused,
    /// The session is archived or trashed; refused before any mutation.
    Blocked(crate::session::StartBlocked),
    /// Known native/control unavailability is not permission to wake or queue.
    Unavailable(crate::acp::state::AcpConnectionUnavailability),
    Establishment(crate::acp::establishment::EstablishmentRefusal),
    /// The caller refuses ignored rows and this one is ignored; refused before
    /// any mutation. Checked under the per-session lock, so an ignore that
    /// committed after the caller's own read still wins.
    Ignored,
    WorkerNotReady,
    ControlStateUnavailable,
    AdmissionRefused(axum::response::Response),
}

/// Everything [`SessionService::send_turn`] needs beyond the caller and
/// session id, bundled so the function stays under clippy's argument-count
/// lint.
pub(crate) struct SendTurnRequest<'a> {
    pub resume_authority: crate::process::worker_registry::ResumeAuthority,
    pub resume_reservation: Option<crate::acp::supervisor::ResumeReservation>,
    pub text: &'a str,
    pub attachments: &'a [crate::acp::event_store::AttachmentBlob],
    /// Forces the resume trigger even when the worker looks alive, mirroring
    /// the handler's idle-dormant wake (#1689).
    pub woke_idle_dormant: bool,
    /// Transcript row id first, then the ids of queued rows folded into the same turn.
    pub prompt_ids: Vec<String>,
    /// True when the daemon queued this turn itself (a rate-limit resume
    /// continuation) rather than the user typing it just now, so the
    /// transcript model can skip rendering a duplicate row for it.
    pub synthesized: bool,
    /// Where the turn entered AoE, recorded on its `UserPromptSent`.
    pub origin: crate::daemon::PromptOrigin,
    /// Refuse rather than resume a worker that is not currently running
    /// (#4081 review: the `WorkerDown`-only check in `acp_prompt` misses a
    /// rate-limit-exhausted park, where dispatch is `Sent` but no worker is
    /// alive). Enforced here, at the same `is_running` check that decides
    /// whether to resume, rather than by a separate liveness probe that
    /// would race it.
    pub no_revive: bool,
    /// Sender recorded on the turn, for a stored queue row's session. Overrides the
    /// caller's own, which keeps deciding admission and launch origin.
    pub origin_session: Option<String>,
}

impl std::fmt::Display for SendTurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound => write!(f, "session not found"),
            Self::NotOwner => write!(f, "session was not created by the calling plugin"),
            Self::ModeApplication(e) => write!(f, "mode application failed: {e}"),
            Self::ResumeFailed(e) => write!(f, "worker resume failed: {e}"),
            Self::WorkerNotReady | Self::WorkerLostAfterPublish => write!(f, "worker not ready"),
            Self::ControlStateUnavailable => write!(f, "session control state could not be read"),
            Self::Unavailable(unavailable) | Self::UnavailableAfterPublish(unavailable) => write!(
                f,
                "native input unavailable ({:?}, {:?}, {:?})",
                unavailable.source, unavailable.cause, unavailable.phase
            ),
            Self::AgentChanged => write!(f, "the ready worker runs another agent"),
            Self::RevivalRefused => write!(f, "no_revive: reviving a stopped worker is required"),
            Self::LoginRequired(blocked) => write!(f, "{blocked}"),
            Self::HookFailed(message) => write!(f, "{message}"),
            Self::Send(e) => write!(f, "prompt forward failed: {e}"),
        }
    }
}

/// The ACP collaborators `SessionService` shares with `AppState`. Grouped so
/// the constructor keeps one parameter for "the ACP side" rather than one per
/// handle.
pub struct AcpDeps {
    pub supervisor: Arc<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
    pub event_store: Arc<crate::acp::event_store::EventStore>,
    pub control_cache: Arc<crate::acp::control_cache::ControlStateCache>,
}

impl SessionService {
    pub fn new(
        instances: Arc<RwLock<Vec<Instance>>>,
        instance_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
        file_watch: Arc<crate::file_watch::FileWatchService>,
        telemetry_session_creates: Arc<std::sync::atomic::AtomicU32>,
        mutation_epoch: Arc<std::sync::atomic::AtomicU64>,
        acp: AcpDeps,
    ) -> Self {
        Self {
            work: Arc::new(super::runtime::RuntimeWork::default()),
            native_state: std::sync::OnceLock::new(),
            creations_by_profile: std::sync::Mutex::new(HashMap::new()),
            active_creations: std::sync::Mutex::new(HashMap::new()),
            instances,
            instance_locks,
            file_watch,
            telemetry_session_creates,
            mutation_epoch,
            acp_supervisor: acp.supervisor,
            acp_event_store: acp.event_store,
            acp_control_cache: acp.control_cache,
            sandbox_login: Arc::default(),
            create_in_flight: std::sync::Mutex::new(HashMap::new()),
            pending_drains: std::sync::Mutex::new(std::collections::HashSet::new()),
            unpersisted_instruction_claims: std::sync::Mutex::new(std::collections::HashSet::new()),
            unpersisted_clears: std::sync::Mutex::new(std::collections::HashSet::new()),
            persist_locks: RwLock::new(HashMap::new()),
            reload_gate: Arc::new(RwLock::new(())),
            prompt_locks: RwLock::new(HashMap::new()),
            delivered_prompt_ids: std::sync::Mutex::new(HashMap::new()),
            #[cfg(test)]
            submission_claims: std::sync::OnceLock::new(),
            #[cfg(test)]
            install_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            creation_commit_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            native_prompt_send_gate: std::sync::Mutex::new(None),
        }
    }

    pub(super) fn bind_native_state(&self, state: &Arc<super::AppState>) {
        assert!(
            self.native_state.set(Arc::downgrade(state)).is_ok(),
            "native session context is bound once"
        );
    }

    pub(super) fn native_state(&self) -> anyhow::Result<Arc<super::AppState>> {
        self.native_state
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| crate::session::NativeStoreUnavailable.into())
    }

    /// The caller holds the profile namespace read lock.
    pub(super) fn claim_creation_profile(self: &Arc<Self>, profile: &str) -> CreationProfileGuard {
        *self
            .creations_by_profile
            .lock()
            .expect("creation profiles mutex poisoned")
            .entry(profile.to_owned())
            .or_default() += 1;
        CreationProfileGuard {
            service: Arc::clone(self),
            profile: profile.to_owned(),
        }
    }

    /// Whether a creation is currently registered under this id. The registry
    /// is published before the row is written, so a caller can name a session
    /// that does not exist in storage yet.
    pub(crate) fn has_active_creation(&self, id: &str) -> bool {
        self.active_creations
            .lock()
            .expect("creation registry poisoned")
            .contains_key(id)
    }

    pub(super) fn has_profile_creation(&self, profile: &str) -> bool {
        self.creations_by_profile
            .lock()
            .expect("creation profiles mutex poisoned")
            .contains_key(profile)
    }

    /// Register a creation before it touches shared resources. The returned
    /// guard owns its published progress and removes both on drop.
    pub(super) fn register_creation(
        self: &Arc<Self>,
        id: &str,
        title: &str,
        profile: &str,
        request_key: Option<&str>,
    ) -> anyhow::Result<CreationGuard> {
        let entry = Arc::new(std::sync::Mutex::new(CreationEntry {
            lifecycle: CreationLifecycle::Running,
            progress: CreationProgress {
                session_id: id.to_owned(),
                title: title.to_owned(),
                profile: profile.to_owned(),
                phase: CreationPhase::Reserving,
                request_key: request_key.map(str::to_owned),
                command: None,
                output: Vec::new(),
                cancelled: false,
            },
            published_at: std::time::Instant::now(),
            cancel: tokio_util::sync::CancellationToken::new(),
        }));
        {
            let mut active = self
                .active_creations
                .lock()
                .expect("creation registry poisoned");
            let std::collections::hash_map::Entry::Vacant(slot) = active.entry(id.to_owned())
            else {
                anyhow::bail!("creation already registered");
            };
            slot.insert(Arc::clone(&entry));
        }
        self.publish_creation_progress();
        Ok(CreationGuard {
            service: Arc::clone(self),
            entry,
            id: id.to_owned(),
        })
    }

    /// Refuse a cancellation the creation can no longer honor. Accepted
    /// requests mark the in-flight phase and stop an image pull; the rollback
    /// still owns cleanup.
    pub(crate) fn cancel_creation(&self, id: &str) -> bool {
        let entry = {
            let active = self
                .active_creations
                .lock()
                .expect("creation registry poisoned");
            active.get(id).map(Arc::clone)
        };
        let Some(entry) = entry else {
            return false;
        };
        {
            let mut entry = entry.lock().expect("creation entry poisoned");
            match entry.lifecycle {
                CreationLifecycle::Committed => return false,
                CreationLifecycle::Running | CreationLifecycle::Cancelled => {
                    entry.lifecycle = CreationLifecycle::Cancelled;
                    entry.progress.cancelled = true;
                    entry.cancel.cancel();
                }
            }
        }
        self.publish_creation_progress();
        true
    }

    fn creation_progress(&self) -> Vec<CreationProgress> {
        let entries: Vec<Arc<std::sync::Mutex<CreationEntry>>> = {
            let active = self
                .active_creations
                .lock()
                .expect("creation registry poisoned");
            active.values().map(Arc::clone).collect()
        };
        let mut progress: Vec<CreationProgress> = entries
            .into_iter()
            .map(|entry| {
                entry
                    .lock()
                    .expect("creation entry poisoned")
                    .progress
                    .clone()
            })
            .collect();
        progress.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        progress
    }

    /// Advisory display state, so an unbound or shutting-down runtime is not
    /// an error: the work itself continues and publishes its canonical result.
    fn publish_creation_progress(&self) {
        let Ok(state) = self.native_state() else {
            return;
        };
        state
            .runtime
            .publish_creation_progress(self.creation_progress());
    }

    /// Create a structured session through the shared spawn pipeline,
    /// optionally as a plugin with a create-idempotency key (#2897).
    ///
    /// For a user caller (`plugin_id: None`) this is exactly the pre-service
    /// create path. For a plugin caller it additionally:
    /// - stamps `created_by_plugin` and the idempotency record on the
    ///   instance before it is persisted, atomically with the row itself;
    /// - refuses untrusted repo hooks regardless of plugin install grants;
    /// - deduplicates on `(plugin_id, idempotency_key)`: a retry with the
    ///   same payload returns the existing session (`created: false` in the
    ///   returned pair), a retry with a different payload fails with
    ///   [`IdempotencyConflict`], and a concurrent identical retry waits for
    ///   the in-flight build instead of provisioning a second worktree.
    ///
    /// Idempotency retention equals the session record's lifetime: archived,
    /// snoozed, and trashed sessions still deduplicate; a hard-deleted
    /// session releases its key, and a later retry creates a fresh session.
    ///
    /// Returns the spawn outcome plus `created`: `false` when an existing
    /// session was returned by idempotency instead of a new one.
    pub(crate) async fn create_structured_session(
        self: &Arc<Self>,
        mut spec: StructuredSessionSpec,
        plugin_id: Option<&str>,
        idempotency_key: Option<&str>,
        initial_turn: Option<(&str, crate::daemon::PromptOrigin)>,
    ) -> anyhow::Result<(SpawnOutcome, bool)> {
        // Persisted with the instance in the same Storage::update, so the
        // create and its first turn are accepted atomically; the drain paths
        // deliver it once the worker is live.
        spec.pending_initial_turn = initial_turn.map(|(text, origin)| (text.to_string(), origin));
        let Some(plugin_id) = plugin_id else {
            let outcome = spawn_structured_session(self, spec).await?;
            return Ok((outcome, true));
        };

        spec.created_by_plugin = Some(plugin_id.to_string());
        // Fail-closed: install-time plugin consent is not repository trust, nor a choice to
        // skip setup.
        spec.trust_hooks = None;
        spec.trust_review = None;
        spec.skip_on_create = false;

        let Some(key) = idempotency_key else {
            let outcome = spawn_structured_session(self, spec).await?;
            return Ok((outcome, true));
        };

        let payload_hash = spec_payload_hash(&spec);
        spec.plugin_create_idempotency = Some(PluginCreateIdempotency {
            key: key.to_string(),
            payload_hash: payload_hash.clone(),
        });
        let scope = (plugin_id.to_string(), key.to_string());

        loop {
            match self
                .probe_plugin_create_idempotency(&spec, plugin_id, key)
                .await?
            {
                CreateIdempotencyProbe::Replay(instance) => {
                    return Ok((
                        SpawnOutcome {
                            instance: *instance,
                            warnings: Vec::new(),
                        },
                        false,
                    ));
                }
                CreateIdempotencyProbe::New => {}
            }
            let claim = {
                let instances = self.instances.read().await;
                if !matches!(
                    find_idempotent_match(&instances, plugin_id, key, &payload_hash),
                    IdempotentMatch::None
                ) {
                    continue;
                }
                self.try_claim_in_flight(&scope, &payload_hash)
            };
            match claim {
                ClaimOutcome::Claimed => break,
                ClaimOutcome::Wait => continue,
                ClaimOutcome::Conflict => {
                    return Err(IdempotencyConflict {
                        key: key.to_owned(),
                    }
                    .into())
                }
            }
        }

        let _guard = InFlightGuard {
            service: Arc::clone(self),
            scope,
        };
        let outcome = spawn_structured_session(self, spec).await?;
        Ok((outcome, true))
    }

    /// Wait for a live creator; replay only a durably finalized creation.
    pub(crate) async fn probe_plugin_create_idempotency(
        &self,
        spec: &StructuredSessionSpec,
        plugin_id: &str,
        key: &str,
    ) -> anyhow::Result<CreateIdempotencyProbe> {
        let payload_hash = spec_payload_hash(spec);
        let scope = (plugin_id.to_owned(), key.to_owned());
        loop {
            let notify = {
                let instances = self.instances.read().await;
                let pending = match find_idempotent_match(&instances, plugin_id, key, &payload_hash)
                {
                    IdempotentMatch::Same(instance) => {
                        return Ok(CreateIdempotencyProbe::Replay(instance))
                    }
                    IdempotentMatch::Conflict => {
                        return Err(IdempotencyConflict {
                            key: key.to_owned(),
                        }
                        .into())
                    }
                    IdempotentMatch::Pending => true,
                    IdempotentMatch::None => false,
                };
                let in_flight = self
                    .create_in_flight
                    .lock()
                    .expect("create_in_flight mutex poisoned");
                match in_flight.get(&scope) {
                    Some(entry) if entry.payload_hash != payload_hash => {
                        return Err(IdempotencyConflict {
                            key: key.to_owned(),
                        }
                        .into());
                    }
                    Some(entry) => entry.notify.clone(),
                    None if pending => return Err(CreationUnfinalized.into()),
                    None => return Ok(CreateIdempotencyProbe::New),
                }
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self
                .create_in_flight
                .lock()
                .expect("create_in_flight mutex poisoned")
                .get(&scope)
                .is_some_and(|entry| Arc::ptr_eq(&entry.notify, &notify))
            {
                continue;
            }
            notified.await;
        }
    }

    /// Claim the in-flight slot for a `(plugin_id, key)` scope, or report an
    /// identical build to wait on / a payload conflict to refuse.
    fn try_claim_in_flight(&self, scope: &(String, String), payload_hash: &str) -> ClaimOutcome {
        let mut in_flight = self
            .create_in_flight
            .lock()
            .expect("create_in_flight mutex poisoned");
        match in_flight.get(scope) {
            Some(entry) if entry.payload_hash == payload_hash => ClaimOutcome::Wait,
            Some(_) => ClaimOutcome::Conflict,
            None => {
                in_flight.insert(
                    scope.clone(),
                    CreateInFlight {
                        payload_hash: payload_hash.to_string(),
                        notify: Arc::new(tokio::sync::Notify::new()),
                    },
                );
                ClaimOutcome::Claimed
            }
        }
    }

    /// Record that a prompt is arriving. An archived or trashed session is
    /// refused, never woken. `no_revive` refuses atomically, under the same
    /// per-session lock, rather than waking a snoozed/idle-dormant session
    /// (#4081 review: a client-side liveness check before this call would
    /// race a concurrent archive, snooze, or wake).
    pub(crate) async fn touch_and_wake_on_prompt(&self, id: &str, no_revive: bool) -> PromptTouch {
        self.touch_and_wake_on_prompt_with(id, no_revive, false, true)
            .await
    }

    /// Like [`Self::touch_and_wake_on_prompt`], but refuses an ignored row under
    /// the instance lock. MCP sends use this so a concurrent ignore is never
    /// cleared by the send.
    pub(crate) async fn touch_and_wake_on_prompt_refusing_ignored(
        &self,
        id: &str,
        no_revive: bool,
    ) -> PromptTouch {
        self.touch_and_wake_on_prompt_with(id, no_revive, true, false)
            .await
    }

    pub(crate) async fn touch_and_wake_on_prompt_with(
        &self,
        id: &str,
        no_revive: bool,
        refuse_if_ignored: bool,
        allow_explicit_stop: bool,
    ) -> PromptTouch {
        let Ok(state) = self.native_state() else {
            return PromptTouch::WorkerNotReady;
        };
        let work = state.runtime.work.clone();
        let service = state.session_service.clone();
        let id = id.to_owned();
        work.run(
            "server.prompt_touch",
            Box::pin(async move {
                service
                    .touch_and_wake_on_prompt_inner(
                        &id,
                        no_revive,
                        refuse_if_ignored,
                        allow_explicit_stop,
                    )
                    .await
            }),
        )
        .await
        .unwrap_or(PromptTouch::WorkerNotReady)
    }

    /// Reuse the common qualified projection before any prompt-side mutation.
    pub(crate) async fn prompt_native_unavailability(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::acp::state::AcpConnectionUnavailability>> {
        Ok(match self.acp_control_cache.native_metadata(id) {
            Some((historical, control_seq)) => {
                self.native_control_projection(id, historical, control_seq)
                    .await
                    .unavailable
            }
            None => self.fold_control_state(id).await?.connection_unavailable,
        })
    }

    async fn touch_and_wake_on_prompt_inner(
        &self,
        id: &str,
        no_revive: bool,
        refuse_if_ignored: bool,
        allow_explicit_stop: bool,
    ) -> PromptTouch {
        let Ok(state) = self.native_state() else {
            return PromptTouch::WorkerNotReady;
        };
        let mut current_native = self.acp_supervisor.current_native_availability(id).await;
        let worker_running =
            self.acp_supervisor.worker_state(id).await == crate::daemon::AcpWorkerState::Running;
        let namespace = state.profile_namespace.clone().read_owned().await;
        let guard = self.instance_lock(id).await.lock_owned().await;
        let (worker_id, profile, title, generation, provider, view, was_idle_dormant) = {
            let instances = self.instances.read().await;
            let Some(row) = instances.iter().find(|row| row.id == id) else {
                return PromptTouch::WorkerNotReady;
            };
            (
                row.id.clone(),
                row.source_profile.clone(),
                row.title.clone(),
                row.lifecycle_generation,
                row.agent_provider.clone(),
                row.view,
                row.is_idle_dormant(),
            )
        };
        // Refusal order comes from the canonical row, even when no resume is needed.
        let (
            native,
            worker_id,
            title,
            generation,
            provider,
            view,
            namespace,
            guard,
            resume_reservation,
            initial_prompt,
        ) = {
            let probe_state = state.clone();
            let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let _identity = crate::session::acquire_session_identity_lock()?;
                let _title = crate::session::acquire_session_title_lock(&worker_id)?;
                let native =
                    super::session_store::NativeSessionStore::open(probe_state, &profile, None)?;
                use crate::session::SessionStore;
                let _lifecycle = native
                    .storage()
                    .acquire_instance_lifecycle_lock(&worker_id)?;
                let row = native
                    .load()?
                    .into_iter()
                    .find(|row| row.id == worker_id)
                    .ok_or(crate::session::SessionGone)?;
                if refuse_if_ignored && row.is_ignored() {
                    return Ok(Err(PromptTouch::Ignored));
                }
                if let Some(outcome) = prompt_touch_rejection(
                    &row,
                    generation,
                    &title,
                    provider.as_deref(),
                    view,
                    no_revive,
                ) {
                    return Ok(Err(outcome));
                }
                if no_revive && !worker_running {
                    return Ok(Err(PromptTouch::RevivalRefused));
                }
                Ok(Ok((native, row, namespace, guard)))
            })
            .await;
            let (native, expected, namespace, guard) = match prepared {
                Ok(Ok(Ok(prepared))) => prepared,
                Ok(Ok(Err(outcome))) => return outcome,
                Ok(Err(error)) => {
                    tracing::warn!(target: "server.session_service", session = %id, %error,
                    "canonical prompt wake probe failed");
                    return PromptTouch::WorkerNotReady;
                }
                Err(error) => {
                    tracing::warn!(target: "server.session_service", session = %id, %error,
                    "canonical prompt wake probe worker failed");
                    return PromptTouch::WorkerNotReady;
                }
            };
            let needs_resume = expected.is_structured()
                && (expected.status == crate::session::Status::Stopped
                    || expected.is_idle_dormant());
            match self.prompt_native_unavailability(id).await {
                Ok(Some(unavailable)) => return PromptTouch::Unavailable(unavailable),
                Ok(None) => {}
                Err(_) => return PromptTouch::ControlStateUnavailable,
            }
            let initial_prompt = if let Err(refusal) = expected.require_resolved_acp_selection() {
                if needs_resume {
                    return PromptTouch::Establishment(refusal);
                }
                match current_native
                    .as_mut()
                    .map(|current| current.initial_prompt_attempt(&expected, native.storage()))
                {
                    Some(Ok(Some(attempt))) => Some(attempt),
                    Some(Err(refusal)) => return PromptTouch::Establishment(refusal),
                    _ => return PromptTouch::Establishment(refusal),
                }
            } else {
                None
            };
            // No lifecycle/title flock crosses late-construction retirement.
            let (expected, reservation) = if needs_resume {
                match crate::server::api::sessions::resume_structured_stop_with_restart(
                    &state,
                    expected,
                    None,
                    None,
                    None,
                    allow_explicit_stop,
                )
                .await
                {
                    Ok(prepared) => prepared,
                    Err(response) => return PromptTouch::AdmissionRefused(response),
                }
            } else {
                (expected, None)
            };
            if needs_resume && reservation.is_none() && !allow_explicit_stop {
                return PromptTouch::Touched {
                    idle_dormant: false,
                    resume_reservation: None,
                };
            }
            if reservation.is_some() {
                current_native = None;
            }
            (
                native,
                expected.id,
                expected.title,
                expected.lifecycle_generation,
                expected.agent_provider,
                expected.view,
                namespace,
                guard,
                reservation,
                initial_prompt,
            )
        };
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<PromptTouch> {
            // Runtime-owned wake retains exclusion if its HTTP/plugin caller disappears.
            let _exclusion = (namespace, guard);
            let _identity = crate::session::acquire_session_identity_lock()?;
            let _title = crate::session::acquire_session_title_lock(&worker_id)?;
            use crate::session::SessionStore;
            let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&worker_id)?;
            let store: &dyn crate::session::SessionStore = &native;
            let mut refused = None;
            let committed = store.update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == worker_id)
                    .ok_or(crate::session::SessionGone)?;
                if refuse_if_ignored && row.is_ignored() {
                    refused = Some(PromptTouch::Ignored);
                    anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                }
                if let Some(outcome) = prompt_touch_rejection(
                    row, generation, &title, provider.as_deref(), view, no_revive,
                ) {
                    refused = Some(outcome);
                    anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                }
                if let Some(original) = initial_prompt.as_ref() {
                    let admitted = current_native.as_mut()
                        .ok_or(crate::acp::establishment::EstablishmentRefusal::Superseded)?
                        .initial_prompt_attempt(row, native.storage())?;
                    if !admitted.as_ref().is_some_and(|admitted| {
                        crate::acp::establishment::EstablishmentAttempt::eq(admitted, original)
                    }) {
                        refused = Some(PromptTouch::Establishment(
                            crate::acp::establishment::EstablishmentRefusal::Superseded,
                        ));
                        anyhow::bail!(crate::acp::establishment::EstablishmentRefusal::Superseded);
                    }
                } else if resume_reservation.is_none() {
                    if let Err(refusal) = row.require_resolved_acp_selection() {
                        refused = Some(PromptTouch::Establishment(refusal));
                        return Err(refusal.into());
                    }
                } else {
                    let original = resume_reservation.as_ref()
                        .and_then(|reservation| reservation.establishment.as_ref())
                        .ok_or(crate::acp::establishment::EstablishmentRefusal::Unresolved)?;
                    anyhow::ensure!(
                        matches!(&row.acp_establishment,
                            Some(crate::acp::establishment::AcpEstablishment::Pending { attempt })
                                if attempt.same_source(original)),
                        crate::acp::establishment::EstablishmentRefusal::Superseded
                    );
                }
                let unavailable = if let Some(current) = current_native.as_mut() {
                    let selected = current.scope.choice.as_ref().is_some_and(|choice| choice.matches(row));
                    if current.scope.context != crate::acp::state::NativeEventContext::capture(row, native.storage())?
                        || !current.refresh(&worker_id, selected).unwrap_or(false)
                    {
                        refused = Some(PromptTouch::WorkerNotReady);
                        anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                    }
                    current.unavailable
                } else {
                    crate::process::worker_registry::control_admission(&worker_id)
                        .err().map(|refusal| refusal.observation())
                };
                if let Some(unavailable) = unavailable {
                    refused = Some(PromptTouch::Unavailable(unavailable));
                    anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                }
                let idle_dormant = was_idle_dormant || row.is_idle_dormant();
                let wake = row.is_snoozed() || idle_dormant;
                apply_prompt_persist_to_disk(row, wake);
                Ok(idle_dormant)
            });
            match committed {
                Ok(idle_dormant) => {
                    if idle_dormant {
                        tracing::info!(target: "acp.supervisor", session = %worker_id,
                            "waking idle-dormant structured view session on prompt; spawning a fresh worker");
                    }
                    Ok(PromptTouch::Touched { idle_dormant, resume_reservation })
                }
                Err(error) => match refused {
                    Some(outcome) => Ok(outcome),
                    None => Err(error),
                },
            }
        }).await;
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                tracing::warn!(target: "server.session_service", session = %id, %error,
                    "canonical prompt touch and wake failed");
                PromptTouch::WorkerNotReady
            }
            Err(error) => {
                tracing::warn!(target: "server.session_service", session = %id, %error,
                    "canonical prompt touch worker failed");
                PromptTouch::WorkerNotReady
            }
        }
    }

    /// Whether the canonical row is ignored. A delivery that must not clear Ignore reads the
    /// store rather than the watcher's snapshot, which lags a write from the CLI or another
    /// request.
    pub(crate) async fn is_ignored_on_disk(&self, id: &str) -> anyhow::Result<bool> {
        let state = self.native_state()?;
        let profile = self
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.source_profile.clone())
            .ok_or(crate::session::SessionGone)?;
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            use crate::session::SessionStore;
            let native = super::session_store::NativeSessionStore::open(state, &profile, None)?;
            Ok(native
                .load()?
                .iter()
                .any(|row| row.id == id && row.is_ignored()))
        })
        .await?
    }

    /// Input reached an open pane, which is user input like `send`: an ignored row does not
    /// stay hidden under the operator's own keystrokes. Only the marker and recency change,
    /// and only while the canonical row is still ignored and startable, so the write happens
    /// once rather than per keystroke.
    pub(crate) async fn touch_after_direct_input(
        &self,
        id: String,
        expected: crate::daemon::NativePreparationIdentity,
    ) -> anyhow::Result<()> {
        let state = self.native_state()?;
        let _namespace = state.profile_namespace.read().await;
        let state = state.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use crate::session::SessionStore;
            let native =
                super::session_store::NativeSessionStore::open(state, &expected.profile, None)?;
            if !expected.matches_source(native.storage()) {
                return Ok(());
            }
            let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
            let store: &dyn SessionStore = &native;
            if !store
                .load()?
                .iter()
                .any(|row| row.id == id && expected.matches(row) && row.is_ignored())
            {
                return Ok(());
            }
            store.update(|rows, _| {
                if let Some(row) = rows
                    .iter_mut()
                    .find(|row| row.id == id && expected.matches(row) && row.is_ignored())
                {
                    row.touch_after_input();
                }
                Ok(())
            })
        })
        .await?
    }

    /// Deliver a turn to a structured session: resume a dead/dormant worker
    /// if needed, publish the prompt into the event stream, then forward it
    /// to the agent. Extracted from the `acp_prompt` HTTP handler so a
    /// non-HTTP caller (the plugin host, #2897) delivers turns through the
    /// same path; wake, attachment validation and queueing stay with the caller
    /// (`api::acp::prompt::submit_prompt` for the user path).
    ///
    /// Returns the seq of the turn's `UserPromptSent` event, or `None` when that
    /// event was not persisted: the turn is still forwarded, but nothing in the
    /// event log marks where it began.
    pub(crate) async fn send_turn(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
    ) -> Result<Option<u64>, SendTurnError> {
        self.send_classified_turn(caller, id, turn, None).await
    }

    /// [`Self::send_turn`] admitting its resume against `observed_stop` (`Some`: the stop
    /// intent the caller decided on), so a newer stop is refused instead of cleared.
    /// `submission` is the caller's submission guard, held through the default
    /// instructions claim even if the caller is dropped.
    pub(crate) async fn send_turn_observing(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
        observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
        submission: Option<SubmissionHold>,
    ) -> Result<Option<u64>, SendTurnError> {
        self.send_turn_inner(caller, id, turn, None, observed_stop, submission)
            .await
    }

    /// [`Self::send_turn`], publishing with `classified_as` when the caller already cut the
    /// turn for an agent, else with [`Self::agent_profile`] once the worker is ready.
    async fn send_classified_turn(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
        classified_as: Option<crate::acp::supervisor::Classified>,
    ) -> Result<Option<u64>, SendTurnError> {
        self.send_turn_inner(caller, id, turn, classified_as, None, None)
            .await
    }

    async fn send_turn_inner(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
        classified_as: Option<crate::acp::supervisor::Classified>,
        observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
        submission: Option<SubmissionHold>,
    ) -> Result<Option<u64>, SendTurnError> {
        let SendTurnRequest {
            resume_authority,
            resume_reservation,
            text,
            attachments,
            woke_idle_dormant,
            prompt_ids,
            synthesized,
            origin,
            no_revive,
            origin_session,
        } = turn;
        use crate::server::acp_reconciler::ResumeTrigger;
        // Ownership gate, before ANY side effect (no wake, resume, publish, or forward for
        // a denied caller).
        let (acp_mode_id, yolo_mode, initial_candidate) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|i| i.id == id) else {
                return Err(SendTurnError::SessionNotFound);
            };
            if let SessionCaller::Plugin { plugin_id } = caller {
                if inst.created_by_plugin.as_deref() != Some(plugin_id.as_str()) {
                    return Err(SendTurnError::NotOwner);
                }
            }
            if inst.terminal_handoff.is_some() || !inst.launch_is_finalized() {
                return Err(SendTurnError::WorkerNotReady);
            }
            let mut initial_candidate = false;
            if let Err(refusal) = inst.require_resolved_acp_selection() {
                let original = resume_reservation
                    .as_ref()
                    .and_then(|reservation| reservation.establishment.as_ref());
                initial_candidate = resume_reservation.is_none()
                    && matches!(
                        &inst.acp_establishment,
                        Some(crate::acp::establishment::AcpEstablishment::Pending { attempt })
                            if matches!(attempt.origin,
                                crate::acp::establishment::EstablishmentOrigin::Creation {
                                    stage: crate::acp::establishment::CreationStage::Admitted
                                })
                    );
                if !initial_candidate
                    && !original.is_some_and(|original| {
                        matches!(&inst.acp_establishment,
                        Some(crate::acp::establishment::AcpEstablishment::Pending { attempt })
                            if attempt.same_source(original))
                    })
                {
                    return Err(SendTurnError::ResumeFailed(refusal.into()));
                }
            }
            (inst.acp_mode_id.clone(), inst.yolo_mode, initial_candidate)
        };
        let initial = if initial_candidate {
            self.acp_supervisor
                .prepare_initial_prompt(id, text, attachments)
                .await
                .map_err(SendTurnError::ResumeFailed)?
        } else {
            None
        };
        if let Some(unavailable) = self
            .prompt_native_unavailability(id)
            .await
            .map_err(|_| SendTurnError::ControlStateUnavailable)?
        {
            return Err(SendTurnError::Unavailable(unavailable));
        }
        if resume_authority == crate::process::worker_registry::ResumeAuthority::Automatic
            && crate::process::worker_registry::stop_requested(id)
        {
            return Err(SendTurnError::RevivalRefused);
        }
        // Resume a worker that is not currently live.
        let needs_resume = resume_reservation.is_some()
            || woke_idle_dormant
            || !self.acp_supervisor.is_running(id).await;
        if no_revive && needs_resume {
            return Err(SendTurnError::RevivalRefused);
        }
        let mut stop_refusal = None;
        if needs_resume {
            let origin = match caller {
                SessionCaller::User | SessionCaller::Session { .. } => {
                    crate::server::sandbox_login::LaunchOrigin::Interactive
                }
                SessionCaller::Plugin { .. } | SessionCaller::PluginMessage { .. } => {
                    crate::server::sandbox_login::LaunchOrigin::Unattended
                }
            };
            // Refused here, before the detached resume, so the caller can keep the turn.
            // A join error falls through to the same gate in the container ensure.
            let row = self
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == id && i.is_sandboxed())
                .cloned();
            if let Some(mut row) = row {
                // Resolves a `before_start` hook the cheap decision cannot see: once per
                // session, whichever copy of the row asks, so the resume reuses the result.
                // A daemon without a native state, or a store that cannot open, falls
                // through to the same gate in the container ensure.
                let native_state = self.native_state().ok();
                let checked = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    let Some(state) = native_state else {
                        return Ok(());
                    };
                    let profile = row.source_profile.clone();
                    let native = crate::server::session_store::NativeSessionStore::open(
                        state, &profile, None,
                    )?;
                    row.ensure_sandbox_launchable(&native)
                })
                .await;
                let gate = match checked {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => match e.downcast::<crate::session::SandboxLoginRequired>() {
                        Ok(blocked) => Err(blocked),
                        Err(e) => match e.downcast::<crate::session::BeforeStartHookError>() {
                            // The hook's own failure, not a login refusal: the caller keeps
                            // the turn and its pending turn.
                            Ok(hook) => return Err(SendTurnError::HookFailed(hook.to_string())),
                            // A runtime that cannot log in is refused by the launch itself,
                            // and a store that cannot open by the container ensure.
                            Err(_) => Ok(()),
                        },
                    },
                    // A join error falls through to the same gate in the container ensure.
                    Err(_) => Ok(()),
                };
                if let Err(blocked) = gate {
                    // The held session resumes after the login under automatic authority,
                    // which a stop token fences: admit the explicit revival now. The
                    // reservation is dropped at once; a stop landing later still wins.
                    if resume_authority
                        == crate::process::worker_registry::ResumeAuthority::Explicit
                    {
                        let outcome = match resume_reservation {
                            Some(reservation) => Some(reservation),
                            None => self
                                .acp_supervisor
                                .begin_resume_observing(
                                    id,
                                    crate::acp::supervisor::ResumeKind::Attach,
                                    resume_authority,
                                    observed_stop,
                                )
                                .await
                                .map_err(SendTurnError::ResumeFailed)?,
                        };
                        if let Some(mut reservation) = outcome {
                            self.acp_supervisor
                                .consume_resume_stop(&mut reservation)
                                .await
                                .map_err(SendTurnError::ResumeFailed)?;
                        }
                    }
                    tracing::info!(target: "acp.supervisor", session = %id, "turn held for the sandbox login");
                    // The held session is not respawned, so no startup error would explain the
                    // queue: publish one, once per hold.
                    if self.sandbox_login.hold(id, origin, &blocked) {
                        self.acp_supervisor.publish_login_required(id, &blocked);
                    }
                    return Err(SendTurnError::LoginRequired(blocked));
                }
            }
            let stop_refused = if observed_stop.is_some() || resume_reservation.is_some() {
                let (reply, result) = tokio::sync::oneshot::channel();
                stop_refusal = Some(result);
                Some(reply)
            } else {
                None
            };
            match crate::server::acp_reconciler::trigger_resume_observing(
                self,
                id,
                resume_authority,
                origin,
                resume_reservation,
                observed_stop,
                stop_refused,
            )
            .await
            {
                Ok(ResumeTrigger::NotFound) => return Err(SendTurnError::SessionNotFound),
                Ok(_) => {}
                Err(crate::acp::supervisor::SupervisorError::Acp(
                    crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailable),
                )) => return Err(SendTurnError::Unavailable(unavailable)),
                Err(e) => return Err(SendTurnError::ResumeFailed(e)),
            }
        }
        // Gate the publish below on the worker actually being there.
        let deadline = tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT;
        if initial.is_none() {
            if let Err(e) = self.acp_supervisor.wait_until_ready(id).await {
                if let Some(result) = stop_refusal {
                    if let Ok(Ok(error)) = tokio::time::timeout_at(deadline, result).await {
                        return Err(SendTurnError::ResumeFailed(error));
                    }
                }
                if let Some(unavailable) = self
                    .prompt_native_unavailability(id)
                    .await
                    .map_err(|_| SendTurnError::ControlStateUnavailable)?
                {
                    return Err(SendTurnError::Unavailable(unavailable));
                }
                return match e {
                    crate::acp::supervisor::SupervisorError::UnknownSession(_) => {
                        Err(SendTurnError::WorkerNotReady)
                    }
                    crate::acp::supervisor::SupervisorError::Acp(
                        crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailable),
                    ) => Err(SendTurnError::Unavailable(unavailable)),
                    other => Err(SendTurnError::ResumeFailed(other)),
                };
            }
        }
        // A plugin-delivered turn must run under the session's persisted explicit mode.
        if initial.is_none()
            && matches!(
                caller,
                SessionCaller::Plugin { .. } | SessionCaller::PluginMessage { .. }
            )
        {
            if let Some(mode_id) = &acp_mode_id {
                if let Err(e) = self.acp_supervisor.set_mode(id, mode_id, None).await {
                    return Err(match e {
                        crate::acp::supervisor::SupervisorError::Acp(
                            crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailable),
                        ) => SendTurnError::Unavailable(unavailable),
                        other => SendTurnError::ModeApplication(other),
                    });
                }
            }
        }
        if resume_authority == crate::process::worker_registry::ResumeAuthority::Automatic
            && crate::process::worker_registry::stop_requested(id)
        {
            return Err(SendTurnError::RevivalRefused);
        }
        if let Some(unavailable) = self
            .prompt_native_unavailability(id)
            .await
            .map_err(|_| SendTurnError::ControlStateUnavailable)?
        {
            return Err(SendTurnError::Unavailable(unavailable));
        }
        if let Some(unavailable) = self
            .prompt_native_unavailability(id)
            .await
            .map_err(|_| SendTurnError::ControlStateUnavailable)?
        {
            return Err(SendTurnError::Unavailable(unavailable));
        }
        let mut receiver = None;
        let profile = match classified_as {
            // A turn cut for one agent must not reach a worker a resume started as another.
            Some(cut) => {
                let (client, receiving, epoch) = self
                    .acp_supervisor
                    .classified_receiver(id)
                    .await
                    .ok_or(SendTurnError::WorkerNotReady)?;
                if receiving != cut.agent {
                    tracing::info!(
                        target: "acp.queue",
                        session = %id,
                        cut_for = %cut.agent,
                        receiving = ?receiving,
                        "the ready worker runs another agent; withholding the turn"
                    );
                    return Err(SendTurnError::AgentChanged);
                }
                receiver = Some((client, receiving, epoch));
                Some(cut.profile)
            }
            None => self
                .agent_profile(id, Some(text))
                .await
                .map(|classified| classified.profile),
        };
        // Persist the admitted turn before forwarding it to the agent.
        let published = self
            .acp_supervisor
            .publish_user_prompt_with_attachments(
                id,
                crate::acp::supervisor::UserPrompt {
                    text: text.to_string(),
                    attachments,
                    prompt_ids,
                    synthesized,
                    origin,
                    origin_plugin: caller.message_origin().map(str::to_string),
                    origin_session: origin_session
                        .or_else(|| caller.origin_session().map(str::to_string)),
                    classified_as: profile,
                },
            )
            .await;
        if let Some(initial) = initial {
            let seq = published.seq.ok_or(SendTurnError::WorkerLostAfterPublish)?;
            initial
                .commit(seq)
                .map_err(|error| SendTurnError::Send(error.into()))?;
            return Ok(Some(seq));
        }
        let journaled = published.seq.is_some();
        // Spawned before any await, so a dropped request cannot skip the claim.
        let claim = tokio::spawn({
            let service = Arc::clone(self);
            let (id, text) = (id.to_string(), text.to_string());
            let epoch = receiver.as_ref().map(|(_, _, epoch)| *epoch);
            let forward = matches!(
                published.disposition,
                crate::acp::supervisor::PromptDisposition::Forward
            );
            let submission = submission.clone();
            async move {
                let _submission = submission;
                #[cfg(test)]
                {
                    let gate = service
                        .native_prompt_send_gate
                        .lock()
                        .expect("prompt send gate poisoned")
                        .take();
                    if let Some((arrived, released)) = gate {
                        let _ = arrived.send(());
                        let _ = released.await;
                    }
                }
                let receiver_ready = match epoch {
                    Some(epoch) => {
                        service
                            .acp_supervisor
                            .classified_receiver_is_ready(&id, epoch)
                            .await
                    }
                    None => true,
                };
                // A journaled prompt claims even when its receiver rotated; an
                // unjournaled one claims only once the worker accepts it.
                if !journaled {
                    return (receiver_ready, text);
                }
                let eligible = receiver_ready
                    && forward
                    && takes_default_instructions(&text, synthesized, origin);
                let forwarded = service
                    .with_default_instructions(&id, &text, eligible)
                    .await;
                (receiver_ready, forwarded)
            }
        });
        // Only a panic in the claim task fails the join; deliver nothing.
        let (receiver_ready, forwarded) = claim.await.unwrap_or_else(|_| (false, text.to_string()));
        let forwarded = forwarded.as_str();
        let outcome = if !receiver_ready {
            Err(crate::acp::supervisor::SupervisorError::spawn_cancelled(id))
        } else {
            match published.disposition {
                crate::acp::supervisor::PromptDisposition::Forward => match &receiver {
                    Some((client, _, _)) => client
                        .send_prompt_as(forwarded, text, attachments)
                        .await
                        .map_err(Into::into),
                    None => {
                        self.acp_supervisor
                            .send_prompt(id, forwarded, text, attachments)
                            .await
                    }
                },
                crate::acp::supervisor::PromptDisposition::ResetContext => match &receiver {
                    Some((client, agent, _)) => {
                        self.acp_supervisor
                            .reset_client_context(
                                client,
                                id,
                                agent,
                                text,
                                (acp_mode_id.as_deref(), yolo_mode),
                                tokio::time::Instant::now(),
                            )
                            .await
                    }
                    None => {
                        self.acp_supervisor
                            .reset_session_context(id, text, acp_mode_id.as_deref(), yolo_mode)
                            .await
                    }
                },
            }
        };
        if !journaled && outcome.is_ok() {
            self.consume_default_instructions_after_acceptance(id, submission)
                .await;
        }
        if receiver.is_some() && outcome.is_err() {
            if let Some(seq) = published.last_seq {
                self.acp_supervisor
                    .publish_stopped_if_seq(id, "delivery_failed", seq);
            }
        }
        match outcome {
            Ok(()) => Ok(published.seq),
            Err(crate::acp::supervisor::SupervisorError::Acp(
                crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailable),
            )) => Err(SendTurnError::UnavailableAfterPublish(unavailable)),
            // Intentional override of the canonical UnknownSession 404.
            Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) if needs_resume => {
                Err(SendTurnError::WorkerLostAfterPublish)
            }
            Err(e) => Err(SendTurnError::Send(e)),
        }
    }

    /// `text` with the configured default instructions prepended when it is the
    /// session's first prompt and `eligible`; `text` unchanged otherwise.
    ///
    /// The first prompt of any kind consumes `default_instructions_sent`, set or
    /// not, so a later setting or retention pruning never reaches a running
    /// session, and only the claim's winner prepends. A
    /// failed claim write keeps the flag consumed in memory rather than undoing
    /// it and retries the write on later prompts until it lands. A daemon restart
    /// after a failed write and before a retry lands loses the claim, so the
    /// next prompt can take the instructions once. Migration v072 sets the flag on
    /// sessions that predate it.
    pub(crate) async fn with_default_instructions(
        self: &Arc<Self>,
        id: &str,
        text: &str,
        eligible: bool,
    ) -> String {
        if self.persist_unpersisted_claim(id).await {
            return text.to_string();
        }
        let (profile, project_path) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|i| i.id == id) else {
                return text.to_string();
            };
            if inst.default_instructions_sent {
                return text.to_string();
            }
            (
                inst.source_profile.clone(),
                std::path::PathBuf::from(&inst.project_path),
            )
        };
        // The failure hook records the pending claim inside the write's
        // transaction, so a caller dropped mid-write cannot skip it.
        let (service, pending) = (Arc::clone(self), id.to_string());
        let record_pending: Undo = Box::new(move |_| {
            service
                .unpersisted_instruction_claims
                .lock()
                .expect("unpersisted_instruction_claims mutex poisoned")
                .insert(pending);
        });
        let claim = self
            .mutate_instance_persisted_with(id, false, |inst| {
                (
                    !std::mem::replace(&mut inst.default_instructions_sent, true),
                    Some(record_pending),
                )
            })
            .await;
        if !(eligible && matches!(claim, Some((true, true)))) {
            return text.to_string();
        }
        let loaded = tokio::task::spawn_blocking(move || {
            crate::session::resolve_config_with_repo_or_warn(&profile, &project_path)
                .session
                .default_instructions
        })
        .await;
        match loaded {
            Ok(instructions) => prepend_instructions(instructions.as_deref(), text),
            Err(e) => {
                tracing::warn!(target: "server.session_service", session = %id, error = %e, "default instructions skipped: config load failed");
                text.to_string()
            }
        }
    }

    /// Consumes `default_instructions_sent` for an unjournaled prompt the worker
    /// accepted; owned, so a dropped request cannot skip it. A request dropped
    /// during the send itself can leave the flag for one later prompt.
    pub(crate) async fn consume_default_instructions_after_acceptance(
        self: &Arc<Self>,
        id: &str,
        submission: Option<SubmissionHold>,
    ) {
        let (service, id) = (Arc::clone(self), id.to_string());
        let consumed = tokio::spawn(async move {
            let _submission = submission;
            service.with_default_instructions(&id, "", false).await
        });
        let _ = consumed.await;
    }

    /// Whether `id` has a claim write pending; if so, re-sets the consumed flag
    /// (a reload may have restored the old one) and retries the write.
    async fn persist_unpersisted_claim(self: &Arc<Self>, id: &str) -> bool {
        let pending = self
            .unpersisted_instruction_claims
            .lock()
            .expect("unpersisted_instruction_claims mutex poisoned")
            .contains(id);
        if pending
            && matches!(
                self.mutate_instance_persisted_with(id, false, |inst| {
                    inst.default_instructions_sent = true;
                    ((), None)
                })
                .await,
                Some(((), true))
            )
        {
            self.unpersisted_instruction_claims
                .lock()
                .expect("unpersisted_instruction_claims mutex poisoned")
                .remove(id);
        }
        pending
    }

    fn claim_pending_drain(self: &Arc<Self>, id: &str) -> Option<PendingDrainGuard> {
        let mut drains = self
            .pending_drains
            .lock()
            .expect("pending_drains mutex poisoned");
        drains.insert(id.to_string()).then(|| PendingDrainGuard {
            service: Arc::clone(self),
            id: id.to_string(),
        })
    }

    /// Type a terminal session's `pending_initial_turn` once its agent is
    /// running and ready, then clear it.
    ///
    /// Only the `pending_drains` claim is held while waiting, so lifecycle and
    /// send operations on the session are not blocked. The submission and
    /// instance guards cover re-validation, typing and clearing, which makes
    /// the create-path and reconciler drains mutually exclusive. A failure
    /// types nothing and marks the in-memory turn `error`, persisted when the
    /// disk write succeeds; if it does not, only memory is errored and a
    /// daemon restart retries the turn from disk. An errored turn is never
    /// retried; the user's next terminal send discards it.
    pub(crate) async fn drain_terminal_initial_turn(self: &Arc<Self>, id: &str) {
        self.drain_terminal_initial_turn_within(id, TERMINAL_INITIAL_TURN_READY_BUDGET)
            .await;
    }

    async fn drain_terminal_initial_turn_within(
        self: &Arc<Self>,
        id: &str,
        ready_budget: std::time::Duration,
    ) {
        while self
            .drain_terminal_initial_turn_once(id, ready_budget)
            .await
        {}
    }

    /// One drain attempt; `true` when the launch was replaced during a failed
    /// wait and the new launch's turn needs its own attempt, now the claim is
    /// free. A launch replaced during a successful wait returns `false`: the
    /// reconciler's next pass picks up the new launch.
    async fn drain_terminal_initial_turn_once(
        self: &Arc<Self>,
        id: &str,
        ready_budget: std::time::Duration,
    ) -> bool {
        let Some(_claim) = self.claim_pending_drain(id) else {
            return false;
        };
        let Some((instance, text)) = self.undelivered_terminal_turn(id).await else {
            return false;
        };
        let probe = instance.clone();
        let ready =
            tokio::task::spawn_blocking(move || wait_for_terminal_agent(&probe, ready_budget))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
        if let Err(error) = ready {
            return match self.undelivered_terminal_turn(id).await {
                Some((current, current_text))
                    if same_terminal_turn(&current, &current_text, &instance, &text) =>
                {
                    self.report_undelivered_turn(&instance, &text, &error).await;
                    false
                }
                Some(_) => true,
                None => false,
            };
        }

        // Namespace first, as a manual send takes it: a rename that finished
        // during the wait is seen by the refresh below, and none starts until
        // delivery and bookkeeping are done.
        let _namespace = match self.native_state() {
            Ok(state) => Some(state.profile_namespace.clone().read_owned().await),
            Err(_) => None,
        };
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return false;
        };
        let lock = self.instance_lock(id).await;
        let _guard = lock.lock().await;
        // The wait released every guard; type only into the same turn of the
        // same launch.
        let Some((current, current_text)) = self.undelivered_terminal_turn(id).await else {
            return false;
        };
        if current.lifecycle_reservation.is_some()
            || !same_terminal_turn(&current, &current_text, &instance, &text)
        {
            return false;
        }
        let typed = text.clone();
        let mut target = current.clone();
        let probed = (current.lifecycle_generation, current.title.clone());
        let native_state = self.native_state().ok();
        let delivered = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            // The cached row can predate an archive, trash or relaunch another
            // process wrote to disk. The lifecycle locks and a reload decide
            // ownership, and stay held until the text is typed.
            let mut _held = None;
            if let Some(state) = native_state {
                let native = crate::server::session_store::NativeSessionStore::open(
                    state,
                    &target.source_profile,
                    None,
                )?;
                match target.acquire_auxiliary_locks_in(&native) {
                    Ok(locks) => _held = Some(locks),
                    Err(error) => {
                        tracing::debug!(
                            target: "acp.supervisor",
                            session = %target.id,
                            "terminal initial turn held back: {error:#}"
                        );
                        return Ok(false);
                    }
                }
                if (target.lifecycle_generation, &target.title) != (probed.0, &probed.1)
                    || target.is_snoozed()
                    || !target
                        .pending_initial_turn
                        .as_ref()
                        .is_some_and(|turn| turn.error.is_none() && turn.text == typed)
                {
                    return Ok(false);
                }
            }
            let (name, physical) =
                crate::server::api::sessions::ready_agent_target_for_automatic_input(&target)?
                    .ok_or_else(|| anyhow::anyhow!("the agent is no longer running"))?;
            let pane = physical.identity.pane_id.clone();
            let tmux = crate::tmux::Session::from_observation(&name, physical);
            if !pane_accepts_automatic_input(&target, &tmux, &pane)? {
                return Ok(false);
            }
            tmux.send_keys_to_pane(&pane, &typed, target.send_keys_enter_delay())?;
            Ok(true)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        match delivered {
            Ok(true) => self.clear_pending_initial_turn(id).await,
            Ok(false) => {}
            Err(error) => self.report_undelivered_turn(&current, &text, &error).await,
        }
        false
    }

    /// The row and text of a terminal session's pending turn that has not
    /// failed, once its launch is finalized.
    async fn undelivered_terminal_turn(&self, id: &str) -> Option<(Instance, String)> {
        let instances = self.instances.read().await;
        instances
            .iter()
            .find(|i| {
                i.id == id
                    && !i.is_structured()
                    && i.launch_is_finalized()
                    // Not launched yet (`aoe add` without `--launch`): the turn waits for the agent.
                    && i.status != crate::session::Status::Stopped
                    && i.terminal_handoff.is_none()
                    && !i.is_archived()
                    && !i.is_snoozed()
                    && !i.is_trashed()
            })
            .and_then(|i| {
                let turn = i.pending_initial_turn.as_ref()?;
                (turn.is_creation_prompt() && self.turn_is_deliverable(id, turn))
                    .then(|| (i.clone(), turn.text.clone()))
            })
    }

    /// A pending turn that failed, or whose delivery was consumed but could not be
    /// cleared on disk, must not be delivered again by either view's drain.
    pub(crate) fn turn_is_deliverable(
        &self,
        id: &str,
        turn: &crate::session::PendingInitialTurn,
    ) -> bool {
        turn.error.is_none()
            && !self
                .unpersisted_clears
                .lock()
                .expect("unpersisted_clears mutex poisoned")
                .contains(&(id.to_string(), turn.key()))
    }

    async fn report_undelivered_turn(
        self: &Arc<Self>,
        waited: &Instance,
        text: &str,
        error: &anyhow::Error,
    ) {
        tracing::warn!(
            target: "tmux.command",
            session = %waited.id,
            error = %error,
            "initial prompt not delivered"
        );
        let code = error
            .downcast_ref::<TerminalPromptBlocker>()
            .map(|blocker| blocker.code());
        if code == Some("agent_folder_not_trusted") && waited.suggestion.is_some() {
            crate::telemetry::feature_use::record(
                crate::telemetry::feature_use::FeatureUse::SuggestFailTrust,
            );
        }
        self.fail_pending_initial_turn(waited, text, error.to_string(), code)
            .await;
    }

    /// Mark the turn undelivered, in memory and on disk, only while the row is
    /// still the launch and turn that was waited on.
    async fn fail_pending_initial_turn(
        self: &Arc<Self>,
        waited: &Instance,
        text: &str,
        reason: String,
        code: Option<&'static str>,
    ) {
        let (waited, text) = (waited.clone(), text.to_string());
        let outcome = self
            .mutate_instance_persisted_with(&waited.id.clone(), false, move |inst| {
                let same = inst.lifecycle_generation == waited.lifecycle_generation
                    && inst.title == waited.title
                    && inst.tool == waited.tool;
                if let Some(turn) = inst
                    .pending_initial_turn
                    .as_mut()
                    .filter(|turn| same && turn.text == text)
                {
                    turn.error = Some(reason);
                    turn.error_code = code.map(str::to_string);
                }
                ((), None)
            })
            .await;
        if matches!(outcome, Some(((), false))) {
            tracing::warn!(
                target: "tmux.command",
                "failed to persist initial prompt error; a daemon restart retries the prompt"
            );
        }
    }

    /// Deliver a session's persisted `pending_initial_turn`, then clear it.
    ///
    /// Single drain owner: callers (the create fast path and the reconciler
    /// tick) race through the `pending_drains` claim, and the delivery runs
    /// under the session's [`Self::prompt_submission_for_session`] guard, so
    /// the turn cannot be published twice concurrently and a direct prompt
    /// cannot decide its own disposition mid-delivery. A delivery failure
    /// leaves the field set; the reconciler tick retries once the worker is
    /// live. Clearing writes memory first,
    /// then disk: a crash (or failed persist) between the forward and the
    /// disk clear re-delivers after restart, which is the documented
    /// at-least-once contract.
    pub(crate) async fn drain_pending_initial_turn(self: &Arc<Self>, id: &str) {
        let Some(submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        let _ = self
            .drain_pending_initial_turn_with_submission(id, &submission, None)
            .await;
    }

    pub(crate) async fn drain_pending_initial_turn_with_submission(
        self: &Arc<Self>,
        id: &str,
        _submission: &tokio::sync::OwnedMutexGuard<()>,
        quota: Option<&crate::server::acp_reconciler::QuotaDelivery>,
    ) -> bool {
        if !self.quota_delivery_allowed(id, quota, false).await {
            return false;
        }
        let Some(_claim) = self.claim_pending_drain(id) else {
            return false;
        };
        let Some((text, attachment_refs, synthesized, origin, profile, caller)) = ({
            let instances = self.instances.read().await;
            instances
                .iter()
                .find(|i| i.id == id && i.launch_is_finalized() && i.terminal_handoff.is_none())
                .and_then(|i| {
                    i.pending_initial_turn
                        .clone()
                        .filter(|turn| self.turn_is_deliverable(id, turn))
                        .map(|turn| {
                            // Reconstruct the creator principal so plugin-created
                            // pending turns keep plugin attribution and the plugin
                            // mode-assertion path; user-created ones stay User.
                            let caller = match &i.created_by_plugin {
                                Some(plugin_id) => SessionCaller::Plugin {
                                    plugin_id: plugin_id.clone(),
                                },
                                None => SessionCaller::User,
                            };
                            (
                                turn.text,
                                turn.attachments,
                                turn.synthesized,
                                turn.origin,
                                i.source_profile.clone(),
                                caller,
                            )
                        })
                })
        }) else {
            return true;
        };
        // Reload the attachment blobs so a rate-limit resume continuation replays the
        // interrupted prompt's images/files, not just its text.
        let attachments = if attachment_refs.is_empty() {
            Vec::new()
        } else {
            let store = Arc::clone(&self.acp_event_store);
            let id_load = id.to_string();
            let loaded = tokio::task::spawn_blocking(move || {
                attachment_refs
                    .into_iter()
                    .map(|r| {
                        store
                            .load_attachment(&id_load, &r.id)
                            .map(
                                |(mime_type, data)| crate::acp::event_store::AttachmentBlob {
                                    id: r.id,
                                    kind: r.kind,
                                    mime_type,
                                    name: r.name,
                                    data,
                                },
                            )
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .await;
            let Ok(Some(attachments)) = loaded else {
                tracing::warn!(target: "acp.supervisor", session = %id,
                    "pending turn attachments are unavailable; preserving the complete turn");
                return false;
            };
            attachments
        };
        if let Err(e) = self
            .send_turn(
                &caller,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text: &text,
                    attachments: &attachments,
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized,
                    origin,
                    origin_session: None,
                    no_revive: false,
                },
            )
            .await
        {
            tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                "pending initial turn delivery failed; the reconciler will retry: {e}"
            );
            return false;
        }
        {
            let mut instances = self.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.pending_initial_turn = None;
                self.invalidate_disk_snapshots();
            }
        }
        match crate::session::Storage::new(&profile, self.file_watch.clone()) {
            Ok(storage) => {
                let id_persist = id.to_string();
                let persisted = tokio::task::spawn_blocking(move || {
                    storage.update(|instances, _groups| {
                        if let Some(inst) = instances.iter_mut().find(|i| i.id == id_persist) {
                            inst.pending_initial_turn = None;
                        }
                        Ok(())
                    })
                })
                .await;
                if !matches!(persisted, Ok(Ok(()))) {
                    tracing::warn!(
                        target: "acp.supervisor",
                        session = %id,
                        "failed to persist pending initial turn clear; a daemon restart re-delivers it"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "acp.supervisor",
                    session = %id,
                    "failed to open storage to clear pending initial turn: {e}"
                );
            }
        }
        true
    }

    /// Queue `text` (with its `attachments` refs) as the session's next turn,
    /// reusing the pending-initial-turn drain so the turn is delivered once the
    /// (resumed) worker is live. No-op when a turn is already queued (never
    /// clobber a create/plugin turn) or the session is gone. Persists so a
    /// daemon restart mid-resume still re-delivers. Used to continue a
    /// rate-limit-interrupted turn on resume (#3028).
    pub(crate) async fn set_pending_initial_turn(
        self: &Arc<Self>,
        id: &str,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin: crate::daemon::PromptOrigin,
    ) {
        let turn = crate::session::PendingInitialTurn {
            text,
            attachments,
            synthesized: true,
            error: None,
            error_code: None,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin,
        };
        let profile = {
            let mut instances = self.instances.write().await;
            match instances.iter_mut().find(|i| i.id == id) {
                Some(inst) if inst.pending_initial_turn.is_none() => {
                    inst.pending_initial_turn = Some(turn.clone());
                    self.invalidate_disk_snapshots();
                    inst.source_profile.clone()
                }
                _ => return,
            }
        };
        match crate::session::Storage::new(&profile, self.file_watch.clone()) {
            Ok(storage) => {
                let id_persist = id.to_string();
                let persisted = tokio::task::spawn_blocking(move || {
                    storage.update(|instances, _groups| {
                        if let Some(inst) = instances.iter_mut().find(|i| i.id == id_persist) {
                            inst.pending_initial_turn = Some(turn);
                        }
                        Ok(())
                    })
                })
                .await;
                if !matches!(persisted, Ok(Ok(()))) {
                    tracing::warn!(
                        target: "acp.supervisor",
                        session = %id,
                        "failed to persist resume continuation turn; it still drains this daemon life"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "acp.supervisor",
                    session = %id,
                    "failed to open storage for resume continuation turn: {e}"
                );
            }
        }
    }

    /// Drop any queued pending initial turn (text + attachment refs) for a
    /// session, in memory and on disk. A newer user prompt supersedes a queued
    /// rate-limit resume continuation, so the stale continuation must not
    /// replay after the newer message (#3028). No-op when nothing is queued.
    pub(crate) async fn clear_pending_initial_turn(self: &Arc<Self>, id: &str) {
        let Some(turn_key) = self
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.pending_initial_turn.as_ref().map(|turn| turn.key()))
        else {
            return;
        };
        for attempt in 0..CLEAR_PERSIST_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let outcome = self
                .mutate_instance_persisted_with(id, true, |inst| {
                    inst.pending_initial_turn = None;
                    ((), None)
                })
                .await;
            if !matches!(outcome, Some(((), false))) {
                return;
            }
        }
        tracing::warn!(
            target: "acp.supervisor",
            session = %id,
            "failed to persist pending-turn clear; the turn stays suppressed until a daemon restart"
        );
        self.unpersisted_clears
            .lock()
            .expect("unpersisted_clears mutex poisoned")
            .insert((id.to_string(), turn_key));
    }

    /// Invalidate earlier disk snapshots under instances.write() or reload_gate.
    fn invalidate_disk_snapshots(&self) {
        self.mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Hold through epoch sampling and disk load, or through reload application.
    pub(crate) async fn disk_reload_guard(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.reload_gate).write_owned().await
    }

    /// Exclude disk sampling and reload application through a mirrored mutation.
    pub(super) async fn disk_mutation_guard(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        Arc::clone(&self.reload_gate).read_owned().await
    }

    /// Apply `mutate` to a session's in-memory `Instance`, then mirror the
    /// resulting state to disk. Returns what `mutate` produced, or `None` if
    /// the session is gone.
    ///
    /// `mutate` runs exactly once, against the in-memory instance, which is the
    /// authoritative copy: every queue mutation takes `instances.write()`, so
    /// that list is always correctly ordered. The disk write then *copies* the
    /// post-mutation fields rather than re-running the closure.
    ///
    /// Re-running it was wrong under concurrency. The instances lock is
    /// released before the disk write, so two concurrent enqueues could reach
    /// `storage.update` in either order and each re-derive `seq` from whatever
    /// the on-disk copy happened to hold, persisting an order the in-memory
    /// list never had (or losing a row entirely). Copying instead means the
    /// last writer persists the complete, correct state.
    ///
    /// Only the fields listed in `MirroredFields` survive to disk, which covers
    /// every caller today (the five queue mutations plus the dormancy clear).
    /// A new caller that mutates something else must extend that struct, so the
    /// set is explicit rather than implied by whatever the closure touched.
    ///
    /// Snapshot and disk write happen under one per-session persist lock.
    /// `Storage::update` serializes the writes themselves but not their order,
    /// so without this two concurrent mutations could snapshot as `[a]` then
    /// `[a, b]` and land in the opposite order, leaving `b` off disk and losing
    /// it on the next daemon restart. Copying a whole snapshot makes ordering
    /// load-bearing in a way that re-running the closure did not, so the lock
    /// comes with it.
    async fn mutate_instance_persisted<T, F>(self: &Arc<Self>, id: &str, mutate: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::session::Instance) -> T,
    {
        self.mutate_instance_persisted_with(id, false, |inst| (mutate(inst), None))
            .await
            .map(|(result, _persisted)| result)
    }

    /// [`Self::mutate_instance_persisted`] for a mutation that can be undone. Also reports
    /// whether the write reached disk. When it did not, the `Undo` the closure returned
    /// runs before the persist lock is released, so memory matches the durable state (or the
    /// hook records why it does not).
    /// `clear_pending_turn_on_disk` drops `pending_initial_turn` from the disk row in the
    /// same write, regardless of what memory held.
    async fn mutate_instance_persisted_with<T, F>(
        self: &Arc<Self>,
        id: &str,
        clear_pending_turn_on_disk: bool,
        mutate: F,
    ) -> Option<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::session::Instance) -> (T, Option<Undo>),
    {
        let persist_lock = self.persist_lock(id).await;
        let ordered = persist_lock.lock_owned().await;
        let reload = Arc::clone(&self.reload_gate).read_owned().await;
        let (profile, result, undo, mirrored, transaction) = {
            let mut instances = self.instances.write().await;
            let inst = instances.iter_mut().find(|i| i.id == id)?;
            let transaction = PersistedMutation {
                epoch: Arc::clone(&self.mutation_epoch),
                _ordered: ordered,
                _reload: reload,
            };
            let (r, undo) = mutate(inst);
            self.invalidate_disk_snapshots();
            (
                inst.source_profile.clone(),
                r,
                undo,
                MirroredFields {
                    pending_turn_cleared: clear_pending_turn_on_disk,
                    pending_turn_failure: inst.pending_initial_turn.as_ref().and_then(|turn| {
                        let error = turn.error.clone()?;
                        Some((
                            inst.lifecycle_generation,
                            turn.text.clone(),
                            error,
                            turn.error_code.clone(),
                        ))
                    }),
                    queued_prompts: inst.queued_prompts.clone(),
                    queued_prompt_next_seq: inst.queued_prompt_next_seq,
                    idle_dormant_since: inst.idle_dormant_since,
                    default_instructions_sent: inst.default_instructions_sent,
                    last_accessed_at: inst.last_accessed_at,
                },
                transaction,
            )
        };
        // Write and undo run in one blocking task that owns the persist lock, so a caller
        // dropped mid-write still gets its undo before the lock is released.
        let service = Arc::clone(self);
        let id_persist = id.to_string();
        let persisted = tokio::task::spawn_blocking(move || {
            let _transaction = transaction;
            let written = match crate::session::Storage::new(&profile, service.file_watch.clone()) {
                Ok(storage) => storage
                    .update(|instances, _groups| {
                        if let Some(inst) = instances.iter_mut().find(|i| i.id == id_persist) {
                            if mirrored.pending_turn_cleared {
                                inst.pending_initial_turn = None;
                            }
                            if let Some((generation, text, error, code)) = mirrored.pending_turn_failure
                            {
                                if inst.lifecycle_generation == generation {
                                    if let Some(turn) = inst
                                        .pending_initial_turn
                                        .as_mut()
                                        .filter(|turn| turn.text == text)
                                    {
                                        turn.error = Some(error);
                                        turn.error_code = code;
                                    }
                                }
                            }
                            inst.queued_prompts = mirrored.queued_prompts;
                            inst.queued_prompt_next_seq = mirrored.queued_prompt_next_seq;
                            inst.idle_dormant_since = mirrored.idle_dormant_since;
                            inst.default_instructions_sent |= mirrored.default_instructions_sent;
                            // Monotone max, never `touch_last_accessed()`.
                            inst.last_accessed_at =
                                inst.last_accessed_at.max(mirrored.last_accessed_at);
                        }
                        Ok(())
                    })
                    .is_ok(),
                Err(e) => {
                    tracing::warn!(target: "acp.queue", session = %id_persist, "failed to open storage for queue mutation: {e}");
                    false
                }
            };
            if !written {
                tracing::warn!(target: "acp.queue", session = %id_persist, "queue mutation was not persisted; a later reload may discard it");
                if let Some(undo) = undo {
                    if let Some(inst) = service
                        .instances
                        .blocking_write()
                        .iter_mut()
                        .find(|i| i.id == id_persist)
                    {
                        undo(inst);
                    }
                    service.invalidate_disk_snapshots();
                }
            }
            written
        })
        .await
        .unwrap_or(false);
        Some((result, persisted))
    }

    pub(crate) async fn mark_idle_dormant(
        self: &Arc<Self>,
        id: &str,
        scope: crate::acp::state::NativeObservationScope,
    ) -> anyhow::Result<Option<IdleDormancy>> {
        let ordered = self.persist_lock(id).await.lock_owned().await;
        let reload = Arc::clone(&self.reload_gate).read_owned().await;
        let profile = {
            let rows = self.instances.read().await;
            let Some(row) = rows.iter().find(|row| row.id == id) else {
                return Ok(None);
            };
            if !super::acp_reconciler::is_resumable(row) || !row.queued_prompts.is_empty() {
                return Ok(None);
            }
            row.source_profile.clone()
        };
        let state = self.native_state()?;
        let service = self.clone();
        let id = id.to_owned();
        let stamp = crate::time::Timestamp::now();
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let Some(_native) = scope.fence.try_lock_observation_matching(|_| true)? else {
                return Ok(None);
            };
            let storage = crate::session::Storage::open_reference(&profile)?;
            {
                let registry = crate::process::worker_registry::try_registry_lock(&id)?
                    .ok_or(crate::process::worker_registry::RegistryBusy)?;
                if registry.stop()?.is_some() {
                    return Ok(None);
                }
            }
            let _publication = state.publication.blocking_write();
            let mut memory = service.instances.blocking_write();
            let Some(row) = memory.iter_mut().find(|row| row.id == id) else {
                return Ok(None);
            };
            if crate::acp::state::NativeEventContext::capture(row, &storage)? != scope.context
                || !super::acp_reconciler::is_resumable(row)
                || !row.queued_prompts.is_empty()
            {
                return Ok(None);
            }
            let saved = storage.update_complete(|rows, _| {
                let persisted = rows
                    .iter_mut()
                    .find(|row| row.id == id)
                    .ok_or(IdleDormancyDeclined)?;
                anyhow::ensure!(
                    crate::acp::state::NativeEventContext::capture(persisted, &storage)?
                        == scope.context
                        && super::acp_reconciler::is_resumable(persisted)
                        && persisted.queued_prompts.is_empty(),
                    IdleDormancyDeclined
                );
                persisted.idle_dormant_since = Some(stamp);
                Ok(())
            });
            if let Err(error) = saved {
                if error.is::<IdleDormancyDeclined>() {
                    return Ok(None);
                }
                // A failed post-write check may still have installed this stamp.
                if let Err(rollback_error) = storage.update_complete(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == id)
                        .ok_or(IdleDormancyDeclined)?;
                    anyhow::ensure!(
                        crate::acp::state::NativeEventContext::capture(row, &storage)?
                            == scope.context
                            && row.idle_dormant_since == Some(stamp),
                        IdleDormancyDeclined
                    );
                    row.idle_dormant_since = None;
                    Ok(())
                }) {
                    if !rollback_error.is::<IdleDormancyDeclined>() {
                        tracing::warn!(target: "acp.supervisor", session = %id, %rollback_error,
                            "failed idle mark rollback remains unconfirmed");
                    }
                }
                return Err(error);
            }
            row.idle_dormant_since = Some(stamp);
            service.invalidate_disk_snapshots();
            state.runtime.request_publish();
            Ok(Some(IdleDormancy {
                stamp,
                context: scope.context,
                storage,
                _transaction: PersistedMutation {
                    epoch: service.mutation_epoch.clone(),
                    _ordered: ordered,
                    _reload: reload,
                },
            }))
        })
        .await?
    }

    pub(crate) async fn rollback_idle_dormancy(
        self: &Arc<Self>,
        id: &str,
        receipt: IdleDormancy,
    ) -> anyhow::Result<bool> {
        let service = self.clone();
        let state = self.native_state()?;
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let _publication = state.publication.blocking_write();
            let mut memory = service.instances.blocking_write();
            let Some(row) = memory.iter_mut().find(|row| row.id == id) else {
                return Ok(false);
            };
            if crate::acp::state::NativeEventContext::capture(row, &receipt.storage)?
                != receipt.context
                || row.idle_dormant_since != Some(receipt.stamp)
            {
                return Ok(false);
            }
            let saved = receipt.storage.update_complete(|rows, _| {
                let persisted = rows
                    .iter_mut()
                    .find(|row| row.id == id)
                    .ok_or(IdleDormancyDeclined)?;
                anyhow::ensure!(
                    crate::acp::state::NativeEventContext::capture(persisted, &receipt.storage)?
                        == receipt.context
                        && persisted.idle_dormant_since == Some(receipt.stamp),
                    IdleDormancyDeclined
                );
                persisted.idle_dormant_since = None;
                Ok(())
            });
            if let Err(error) = saved {
                return if error.is::<IdleDormancyDeclined>() {
                    Ok(false)
                } else {
                    Err(error)
                };
            }
            row.idle_dormant_since = None;
            service.invalidate_disk_snapshots();
            state.runtime.request_publish();
            Ok(true)
        })
        .await?
    }

    /// Whether the session's queue can take `text` as prompt `prompt_id`. Every path that
    /// appends to the queue asks first, so no path grows it past the bounds: the text cap
    /// (persisted text is rewritten on every queue mutation) and the depth cap (every
    /// mutation rewrites the whole session file). Re-enqueuing an existing id replaces its
    /// row, so it never counts against a full queue. Race-free only under the session's
    /// prompt-submission guard, which every caller holds across this check and the enqueue.
    pub(crate) async fn check_queue_room(
        &self,
        id: &str,
        prompt_id: &str,
        text: &str,
    ) -> QueueRoom {
        if text.len() > MAX_QUEUED_TEXT_BYTES {
            return QueueRoom::TextTooLarge;
        }
        let queue = self.queued_prompts_snapshot(id).await;
        if queue.len() >= MAX_QUEUED_PROMPTS_PER_SESSION && !queue.iter().any(|q| q.id == prompt_id)
        {
            return QueueRoom::Full;
        }
        QueueRoom::Available
    }

    /// Append a prompt to the session's server-owned queue and return the
    /// stored entry (with its assigned `seq`). Idempotent on `prompt_id`:
    /// re-enqueuing an existing id updates its text/attachments in place instead
    /// of adding a duplicate, so an optimistic client retry cannot double-queue.
    ///
    /// Queueing is a user gesture, so it advances `last_accessed_at`. Both
    /// enqueue routes land here (`POST /queue` from the web composer, and
    /// `/acp/prompt`'s Tier 3 `Queued` disposition, which the TUI takes because
    /// it always posts the prompt endpoint), so the two clients stay symmetric
    /// without either endpoint plumbing recency itself. It is only a recency
    /// advance, never a wake: the respawn kick a real wake needs lives on the
    /// prompt endpoint, and a client queues behind a live turn, so there is no
    /// sunk row to lift here.
    ///
    /// Until #3465 this was invisible. `apply_status_intent` restamped the
    /// field on every worker-event transition, so a queued turn's Running/Idle
    /// edges kept recency fresh by accident; dropping that stamp is what made
    /// the missing gesture-side write observable in the TUI activity column.
    ///
    /// Deliberately does NOT take [`Self::prompt_submission`]: `acp_prompt`
    /// calls this through `buffer_and_enqueue` while already holding it, and
    /// the guard is not reentrant. The `queue_enqueue` handler claims it
    /// instead, so the row rewrite this does for an existing id still cannot
    /// land inside a drain's snapshot-to-send window.
    pub(crate) async fn enqueue_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin_device: Option<String>,
        sender: QueueSender,
    ) -> Option<crate::daemon::QueuedPromptEntry> {
        self.mutate_instance_persisted(id, move |inst| {
            enqueue_row(inst, prompt_id, text, attachments, origin_device, sender)
        })
        .await
    }

    /// [`Self::enqueue_prompt`] for a fresh prompt that supersedes a queued rate-limit
    /// continuation (#3028). The row and the continuation's removal land in one durable
    /// write, so a restart cannot recover both. When the write fails the queue and the
    /// continuation are restored and the error is reported, so an accepted prompt is never
    /// left only in memory. `Ok(None)` means the session is gone.
    pub(crate) async fn enqueue_prompt_superseding_continuation(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin_device: Option<String>,
        sender: QueueSender,
    ) -> Result<Option<crate::daemon::QueuedPromptEntry>, QueuePersistFailed> {
        let outcome = self
            .mutate_instance_persisted_with(id, true, move |inst| {
                let continuation = inst.pending_initial_turn.take();
                let previous_row = inst
                    .queued_prompts
                    .iter()
                    .find(|q| q.id == prompt_id)
                    .cloned();
                let previous_seq = inst.queued_prompt_next_seq;
                let entry = enqueue_row(inst, prompt_id, text, attachments, origin_device, sender);
                let row_id = entry.id.clone();
                let undo: Undo = Box::new(move |inst| {
                    match previous_row {
                        Some(row) => {
                            if let Some(slot) =
                                inst.queued_prompts.iter_mut().find(|q| q.id == row_id)
                            {
                                *slot = row;
                            }
                        }
                        None => {
                            inst.queued_prompts.retain(|q| q.id != row_id);
                            inst.queued_prompt_next_seq = previous_seq;
                        }
                    }
                    if inst.pending_initial_turn.is_none() {
                        inst.pending_initial_turn = continuation;
                    }
                });
                (entry, Some(undo))
            })
            .await;
        match outcome {
            None => Ok(None),
            Some((entry, true)) => Ok(Some(entry)),
            Some((_, false)) => Err(QueuePersistFailed),
        }
    }

    /// Replace a queued prompt's text in place.
    ///
    /// The row keeps its `origin` (provenance) but loses `origin_plugin` and
    /// `origin_session`: once a human rewrites the text, the sender no longer
    /// authored the message, so it delivers as a plain user turn.
    ///
    /// Enforces the same non-empty invariant `queue_enqueue` does, because the
    /// drain relies on it: a row whose text is blank and which carries no
    /// attachments makes `drain_queued_prompts_once` return without retiring
    /// the batch, so it retries on every reconciler tick, nothing behind it
    /// ever drains, and the idle reaper (which skips a session with a queue)
    /// keeps its worker alive forever.
    ///
    /// Takes [`Self::prompt_submission`] for the same reason
    /// `remove_queued_prompt` does: the drain snapshots its batch and only
    /// then sends, so an unserialized edit landing inside that window is
    /// written to a row the drain has already copied. It delivers the old
    /// text and retires the row, and the edit is lost with nothing to retry.
    pub(crate) async fn edit_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        text: String,
    ) -> EditQueuedOutcome {
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return EditQueuedOutcome::NotFound;
        };
        self.mutate_instance_persisted(id, move |inst| {
            match inst.queued_prompts.iter_mut().find(|q| q.id == prompt_id) {
                Some(q) if text.trim().is_empty() && q.attachments.is_empty() => {
                    EditQueuedOutcome::WouldEmpty
                }
                Some(q) => {
                    q.text = text.clone();
                    q.origin_plugin = None;
                    q.origin_session = None;
                    tracing::debug!(
                        target: "acp.queue",
                        session = %inst.id,
                        prompt_id = %q.id,
                        text_len = q.text.len(),
                        "queued prompt edited"
                    );
                    EditQueuedOutcome::Updated
                }
                None => EditQueuedOutcome::NotFound,
            }
        })
        .await
        .unwrap_or(EditQueuedOutcome::NotFound)
    }

    /// Remove a queued prompt by id. Returns `true` if a row was removed. Also
    /// drops any attachment bytes buffered for that prompt so they don't leak.
    ///
    /// Takes the [`Self::prompt_submission`] guard the drain holds across its
    /// whole snapshot -> send -> retire, so a removal cannot land in the middle
    /// of a delivery. Without it the web's "Send now" (which removes the row, then
    /// POSTs the same text itself) could tap inside the drain window: the drain
    /// already holds its own copy of the batch, so both would deliver and the
    /// agent would see the prompt twice. Serialized, the removal either beats
    /// the drain's snapshot (the drain never sees the row) or follows its
    /// retire (the removal reports `false`, and the caller sends nothing).
    pub(crate) async fn remove_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
    ) -> bool {
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return false;
        };
        let removed = self
            .take_queued_prompt(id, prompt_id.clone())
            .await
            .is_some();
        tracing::debug!(
            target: "acp.queue",
            session = %id,
            prompt_id = %prompt_id,
            removed,
            "queued prompt removed"
        );
        removed
    }

    /// Remove a queued prompt and its buffered attachments, returning the row. The caller
    /// holds the session's submission guard.
    pub(crate) async fn take_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
    ) -> Option<crate::daemon::QueuedPromptEntry> {
        let prompt_id_cleanup = prompt_id.clone();
        let taken = self
            .mutate_instance_persisted(id, move |inst| {
                let at = inst.queued_prompts.iter().position(|q| q.id == prompt_id)?;
                Some(inst.queued_prompts.remove(at))
            })
            .await
            .flatten();
        if taken.is_some() {
            self.acp_event_store
                .delete_pending_attachments_for_ref(id, &prompt_id_cleanup);
        }
        taken
    }

    /// Drop every queued prompt for a session, plus every attachment blob
    /// buffered for those prompts.
    ///
    /// Serialized against delivery like the other queue mutations: clearing
    /// inside the drain's snapshot-to-send window empties the durable rows
    /// while the batch the drain already copied still goes to the agent, so
    /// the user watches the queue empty and then sees it sent anyway.
    pub(crate) async fn clear_queued_prompts(self: &Arc<Self>, id: &str) {
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        let cleared_ids = self
            .mutate_instance_persisted(id, move |inst| {
                let ids: Vec<String> = inst.queued_prompts.iter().map(|q| q.id.clone()).collect();
                inst.queued_prompts.clear();
                ids
            })
            .await
            .unwrap_or_default();
        tracing::debug!(
            target: "acp.queue",
            session = %id,
            rows = cleared_ids.len(),
            "queued prompts cleared"
        );
        for prompt_id in cleared_ids {
            self.acp_event_store
                .delete_pending_attachments_for_ref(id, &prompt_id);
        }
    }

    /// Snapshot the session's queue, ordered by `seq`.
    pub(crate) async fn queued_prompts_snapshot(
        &self,
        id: &str,
    ) -> Vec<crate::daemon::QueuedPromptEntry> {
        let instances = self.instances.read().await;
        instances
            .iter()
            .find(|i| i.id == id)
            .map(|i| {
                let mut q = i.queued_prompts.clone();
                q.sort_by_key(|e| e.seq);
                q
            })
            .unwrap_or_default()
    }

    /// The daemon's live control state for a session, folded once at the
    /// publish choke point and hydrated from the event log on a cache miss.
    ///
    /// This is the daemon's only non-lagging answer to "is a turn in flight":
    /// `ChannelSink::publish_persisted` folds each event in as it records it,
    /// whereas `Instance.status` is a mirror the broadcast listener applies
    /// afterwards, one serial task behind every session's event stream.
    ///
    /// The fold is cached because rebuilding it per call measured 68ms at 20k
    /// events and 342ms at 100k, holding the event store's connection mutex
    /// for the whole scan, which stalls event recording daemon-wide.
    pub(crate) async fn fold_control_history(
        &self,
        id: &str,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        let (agent, model) = {
            let instances = self.instances.read().await;
            instances
                .iter()
                .find(|i| i.id == id)
                .map(|i| {
                    (
                        AgentName(i.agent_name.clone().unwrap_or_else(|| i.tool.clone())),
                        i.agent_model.clone(),
                    )
                })
                .unwrap_or_else(|| (AgentName(String::new()), None))
        };
        let store = Arc::clone(&self.acp_event_store);
        let cache = Arc::clone(&self.acp_control_cache);
        let sid = id.to_string();
        // Hydration holds the cache lock across SQLite; keep both off-runtime.
        let reduced = tokio::task::spawn_blocking(move || {
            cache.get_or_hydrate(&sid, || {
                let mut reduced = AcpState::new(AcpSessionId(sid.clone()), agent, model);
                let mut last_seq = 0;
                let page = store.replay_page(&sid, 0, None)?;
                for stored in page.events {
                    reduced.apply_scoped_event(stored.seq, &stored.event, &stored.metadata)?;
                    last_seq = stored.seq;
                }
                if let Some(fact) = page.autonomous {
                    fact.restore_state(&mut reduced);
                }
                last_seq = last_seq.max(page.highest_seq);
                Ok((reduced, last_seq))
            })
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        reduced.inspect_err(|error| {
            tracing::error!(target: "acp.control_state", session = id, %error, "cannot read session control state");
        })
    }

    pub(crate) async fn fold_control_state(
        &self,
        id: &str,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        let reduced = self.fold_control_history(id).await?;
        self.project_control_state(id, reduced).await
    }

    async fn project_control_state(
        &self,
        id: &str,
        mut reduced: crate::acp::state::AcpState,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        let projection = self
            .native_control_projection(id, reduced.native_availability, reduced.native_control_seq)
            .await;
        reduced.apply_native_availability(projection);
        let frontier = reduced.last_seq;
        self.acp_control_cache
            .original_decisions(id, frontier)
            .await?
            .apply(&mut reduced);
        Ok(reduced)
    }

    /// Sample outside publication/instance exclusion: Native observation may wait on its fence.
    pub(crate) async fn recovery_snapshots(
        &self,
        mutations: bool,
    ) -> anyhow::Result<HashMap<String, RecoverySnapshot>> {
        let rows = self.instances.read().await.clone();
        let mut snapshots = HashMap::with_capacity(rows.len());
        for row in rows {
            let folded = if row.is_structured() {
                Some(self.fold_control_history(&row.id).await?)
            } else {
                None
            };
            let native = if let Some(folded) = folded.as_ref() {
                self.native_control_projection(
                    &row.id,
                    folded.native_availability,
                    folded.native_control_seq,
                )
                .await
            } else {
                Default::default()
            };
            let context_resume_available = native.ready
                && row.acp_load_session_capable == Some(true)
                && row.require_resolved_acp_selection().is_ok()
                && row.selected_acp_target().is_ok();
            let recovery = self
                .recovery_projection(&row, folded, native, mutations)
                .await?;
            snapshots.insert(
                row.id.clone(),
                RecoverySnapshot {
                    row,
                    recovery,
                    context_resume_available,
                },
            );
        }
        Ok(snapshots)
    }

    pub(crate) async fn recovery_projection(
        &self,
        row: &Instance,
        folded: Option<crate::acp::state::AcpState>,
        native: crate::acp::state::NativeAvailabilityProjection,
        mutations: bool,
    ) -> anyhow::Result<Option<crate::session::SessionRecovery>> {
        let row = row.clone();
        tokio::task::spawn_blocking(move || {
            match crate::session::Storage::open_reference(&row.source_profile).and_then(|storage| {
                crate::session::projection::current_recovery(
                    &row,
                    &storage,
                    folded.as_ref(),
                    native,
                    mutations,
                )
            }) {
                Ok(recovery) => Ok(recovery),
                Err(_) => Ok(crate::session::project_recovery(
                    &row,
                    crate::session::projection::RecoveryObservation {
                        managed_resume_cause: None,
                        operation_failed: folded
                            .as_ref()
                            .is_some_and(|state| state.operation_diagnostic.is_some()),
                        diagnostic: folded.as_ref().and_then(|state| {
                            state
                                .operation_diagnostic
                                .as_deref()
                                .or(state.startup_diagnostic.as_deref())
                        }),
                        evidence: folded.as_ref().and_then(|state| state.operation_error),
                        runtime: crate::session::RuntimeEvidence::Unknown,
                        work_in_progress: folded.as_ref().is_none_or(|state| state.turn_active),
                        output_uncertain: folded
                            .as_ref()
                            .is_some_and(|state| state.operation_output_uncertain),
                        owned_input: false,
                        owned_runtime: false,
                        same_qualified: false,
                        replacement_qualified: false,
                        channel_unavailable: false,
                    },
                    String::new(),
                    false,
                )),
            }
        })
        .await?
    }

    pub(crate) async fn native_control_projection(
        &self,
        id: &str,
        historical: Option<(u64, crate::acp::state::NativeEventSubject)>,
        control_seq: u64,
    ) -> crate::acp::state::NativeAvailabilityProjection {
        let observation = self
            .native_control_observation(id, historical, control_seq)
            .await;
        self.settle_native_control_observation(id, observation)
            .await
            .0
    }

    pub(crate) async fn native_control_observation(
        &self,
        id: &str,
        historical: Option<(u64, crate::acp::state::NativeEventSubject)>,
        control_seq: u64,
    ) -> NativeControlObservation {
        let identity = self
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id && row.is_structured())
            .map(|row| {
                (
                    row.source_profile.clone(),
                    row.created_at,
                    row.lifecycle_generation,
                )
            });
        let current = self.acp_supervisor.current_native_availability(id).await;
        let prompt_wake_eligible = current.is_none()
            && self
                .known_prompt_wake_eligibility(id, identity.as_ref())
                .await;
        let cache = Arc::clone(&self.acp_control_cache);
        let sid = id.to_owned();
        let captured_identity = identity.clone();
        let captured_current = current.clone();
        let result = tokio::task::spawn_blocking(move || {
            cache.native_projection(
                &sid,
                historical,
                control_seq,
                captured_identity,
                captured_current,
            )
        })
        .await;
        let (projection, establishment_revision, wait) = match result {
            Ok(Ok((projection, expected))) => {
                let eligible = projection.prompt_wake_eligible || prompt_wake_eligible;
                (
                    projection.with_prompt_wake_eligibility(eligible),
                    expected,
                    None,
                )
            }
            Ok(Err(wait)) => (Default::default(), None, Some(wait)),
            Err(_) => (Default::default(), None, None),
        };
        NativeControlObservation {
            projection,
            establishment_revision,
            wait,
            identity,
            current,
            historical,
            control_seq,
        }
    }

    pub(crate) async fn settle_native_control_observation(
        &self,
        id: &str,
        mut observation: NativeControlObservation,
    ) -> (
        crate::acp::state::NativeAvailabilityProjection,
        Option<crate::acp::establishment::EstablishmentRevision>,
    ) {
        let mut context = observation.wait.as_ref().map(|wait| wait.context);
        while let Some(wait) = observation.wait.take() {
            if !wait.settle().await {
                return Default::default();
            }
            let next = self
                .native_control_observation(id, observation.historical, observation.control_seq)
                .await;
            let same_actor = match (&observation.current, &next.current) {
                (Some(original), Some(current)) => original.same_actor(current),
                (None, None) => true,
                _ => false,
            };
            let next_context = next
                .wait
                .as_ref()
                .map(|wait| wait.context)
                .or_else(|| next.projection.context());
            if observation.identity != next.identity || !same_actor || context != next_context {
                return Default::default();
            }
            observation.projection = next.projection;
            observation.establishment_revision = next.establishment_revision;
            observation.wait = next.wait;
            context = next_context;
        }
        (observation.projection, observation.establishment_revision)
    }

    /// Existing WorkerDown/startup prompt-intent admission, not native health.
    /// The qualified projection separately rejects unreadable/refused owners.
    async fn known_prompt_wake_eligibility(
        &self,
        id: &str,
        identity: Option<&(String, crate::time::Timestamp, u64)>,
    ) -> bool {
        let Some((profile, created_at, generation)) = identity else {
            return false;
        };
        let known = self.instances.read().await.iter().any(|row| {
            row.id == id
                && row.is_structured()
                && row.archived_at.is_none()
                && row.trashed_at.is_none()
                && row.source_profile == *profile
                && row.created_at == *created_at
                && row.lifecycle_generation == *generation
        });
        known
            && matches!(
                self.acp_supervisor.worker_state(id).await,
                crate::daemon::AcpWorkerState::Absent | crate::daemon::AcpWorkerState::Resuming
            )
    }

    /// The sidebar status projected at `seq`, for a frame published while the
    /// control cache was cold or behind, so no status rode with it.
    ///
    /// A frame at the fold's last seq answers from the fold. A frame ahead of it
    /// folds only the events through its seq. A cold session hydrates through
    /// [`Self::fold_control_state`] first. A frame behind the fold is projected
    /// at its own seq from the log to preserve transitions such as running to idle.
    pub(crate) async fn sidebar_status_at(
        &self,
        id: &str,
        seq: u64,
    ) -> Option<crate::session::Status> {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        let fold = self.fold_control_history(id).await.ok()?;
        if fold.last_seq == seq {
            tracing::debug!(
                target: "acp.sidebar_projection",
                session = %id,
                since = seq,
                seq,
                folded = 0,
                "projected sidebar status from the cached fold"
            );
            return Some(
                self.project_control_state(id, fold)
                    .await
                    .ok()?
                    .sidebar_status(),
            );
        }
        let store = Arc::clone(&self.acp_event_store);
        let sid = id.to_string();
        let since = fold.last_seq;
        let behind = fold.last_seq > seq;
        let state = tokio::task::spawn_blocking(move || {
            let (mut state, rows) = if behind {
                let rows = store.replay_through(&sid, 0, seq)?;
                if rows.is_empty() {
                    return anyhow::Ok(None);
                }
                (
                    AcpState::new(AcpSessionId(sid.clone()), AgentName(String::new()), None),
                    rows,
                )
            } else {
                (fold, store.replay_through(&sid, since, seq)?)
            };
            let folded = rows.len();
            for stored in rows {
                state.apply_scoped_event(stored.seq, &stored.event, &stored.metadata)?;
            }
            tracing::debug!(
                target: "acp.sidebar_projection",
                session = %sid,
                since = if behind { 0 } else { since },
                seq,
                folded,
                "projected sidebar status through the requested sequence"
            );
            Ok(Some(state))
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()?;
        Some(
            self.project_control_state(id, state)
                .await
                .ok()?
                .sidebar_status(),
        )
    }

    /// Drain the leading batch of a session's server-owned queue into the live
    /// worker once the current turn has ended. Mirrors
    /// `drain_pending_initial_turn`'s single-owner `pending_drains` claim +
    /// [`Self::prompt_submission_for_session`] delivery, so a batch is never
    /// sent twice concurrently and the idle check below cannot be invalidated
    /// by a direct prompt deciding its own disposition before this one reaches
    /// the agent.
    ///
    /// Only drains an idle turn, and asks the live control fold rather than
    /// `Instance.status`: dispatch parks a prompt on that fold, so gating the
    /// delivery on the lagging status mirror lets the drain hand a queued
    /// prompt to the turn it was parked behind.
    ///
    /// The reconciler tick gates on `is_running`, which is also true for a
    /// resume that has reserved its slot but has no worker yet, so `send_turn`
    /// here can park on `WORKER_READY_TIMEOUT`. That is why delivery must not
    /// hold `instance_lock`: the resume being waited for takes it inside
    /// `build_spawn_request`, and holding it stalled the drain for the whole
    /// timeout and left the queue for a later retry (#3621).
    ///
    /// The `/clear`-boundary split matches the client
    /// (`useAcpSession`): a clear-command row fires as its own turn; a leading
    /// run of non-clear rows combines into one with blank-line separators.
    /// A batch's buffered attachment bytes are reloaded and forwarded with it.
    pub(crate) async fn drain_queued_prompts_once(self: &Arc<Self>, id: &str) {
        let Some(submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        let _ = self
            .drain_queued_prompts_with_submission(id, &submission, None)
            .await;
    }

    pub(crate) async fn drain_queued_prompts_with_submission(
        self: &Arc<Self>,
        id: &str,
        _submission: &tokio::sync::OwnedMutexGuard<()>,
        quota: Option<&crate::server::acp_reconciler::QuotaDelivery>,
    ) -> bool {
        if !self.quota_delivery_allowed(id, quota, true).await {
            return false;
        }
        {
            let mut drains = self
                .pending_drains
                .lock()
                .expect("pending_drains mutex poisoned");
            if !drains.insert(id.to_string()) {
                return false;
            }
        }
        let _claim = PendingDrainGuard {
            service: Arc::clone(self),
            id: id.to_string(),
        };

        let (caller, queue) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|i| i.id == id) else {
                return false;
            };
            if inst.terminal_handoff.is_some()
                || !inst.is_structured()
                || inst.is_archived()
                || inst.is_snoozed()
                || inst.is_trashed()
                || !(matches!(
                    inst.status,
                    crate::session::Status::Idle
                        | crate::session::Status::Running
                        | crate::session::Status::Error
                ) || (quota.is_some() && inst.status == crate::session::Status::Stopped))
            {
                return false;
            }
            let mut queue = inst.queued_prompts.clone();
            queue.sort_by_key(|e| e.seq);
            if queue.is_empty() {
                return true;
            }
            let caller = match &inst.created_by_plugin {
                Some(plugin_id) => SessionCaller::Plugin {
                    plugin_id: plugin_id.clone(),
                },
                None => SessionCaller::User,
            };
            (caller, queue)
        };

        let Ok(control) = self.fold_control_state(id).await else {
            return false;
        };
        if !control.accepts_queue_drain() || (quota.is_some() && !control.connection_ready) {
            return false;
        }

        // Leading batch up to a clear or compact boundary. Publication reuses this profile, so a
        // settings change during delivery cannot reclassify a row the batch already cut.
        let Some(classified) = self.agent_profile(id, None).await else {
            return false;
        };
        let (sub, combined) = queue_drain_batch(&queue, classified.profile);
        if classified.profile.is_clear_command(&combined) && control.has_active_background_agent() {
            return false;
        }
        let caller = match &sub[0].origin_plugin {
            Some(plugin_id) => SessionCaller::PluginMessage {
                plugin_id: plugin_id.clone(),
            },
            None => caller,
        };
        let origin_session = sub[0].origin_session.clone();
        let origin = sub[0].origin;
        let sent_ids: Vec<String> = sub.iter().map(|e| e.id.clone()).collect();
        // Reload every buffered attachment blob for the batch, in queue order, so a queued
        // screenshot/file is forwarded with the text (matches the client's old
        // `snapshot.flatMap(q => q.attachments)`). Bytes live in the pending-attachment
        // store keyed by prompt id; a locking SQLite read, so do it off the runtime.
        let attachments: Vec<crate::acp::event_store::AttachmentBlob> = {
            let store = Arc::clone(&self.acp_event_store);
            let session_id = id.to_string();
            let batch_ids = sent_ids.clone();
            tokio::task::spawn_blocking(move || {
                batch_ids
                    .iter()
                    .flat_map(|pid| store.load_pending_attachments_for_ref(&session_id, pid))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default()
        };
        // An attachment-only batch has empty combined text but real blobs.
        if combined.trim().is_empty() && attachments.is_empty() {
            tracing::warn!(
                target: "acp.queue",
                session = %id,
                rows = sent_ids.len(),
                "queued prompts have neither text nor attachment bytes (buffered bytes expired?); \
                 retiring them so the queue behind them can drain"
            );
            self.retire_drained_rows(id, sent_ids).await;
            return true;
        }

        // Deliver as a fresh turn on the live worker.
        if let Err(e) = self
            .send_classified_turn(
                &caller,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text: &combined,
                    attachments: &attachments,
                    woke_idle_dormant: false,
                    prompt_ids: sent_ids.clone(),
                    synthesized: false,
                    origin,
                    origin_session,
                    no_revive: false,
                },
                Some(classified),
            )
            .await
        {
            if !matches!(e, SendTurnError::AgentChanged) {
                tracing::warn!(target: "acp.queue", session = %id, "queue drain delivery failed; will retry: {e}");
            }
            return false;
        }
        tracing::info!(
            target: "acp.queue",
            session = %id,
            rows = sent_ids.len(),
            "queued prompts delivered"
        );
        // Recorded before the retire, under the submission guard, so any later
        // POST of one of these ids sees it.
        self.record_delivered_prompts(id, &sent_ids);
        // Retire only the delivered rows; prompts enqueued during the send
        // survive into the next drain.
        self.retire_drained_rows(id, sent_ids).await;
        true
    }

    async fn quota_delivery_allowed(
        &self,
        id: &str,
        release: Option<&crate::server::acp_reconciler::QuotaDelivery>,
        explicit_input: bool,
    ) -> bool {
        let expected = release.map(|release| release.park_seq());
        let store = Arc::clone(&self.acp_event_store);
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || match store.rate_limit_park(&id) {
            Ok(crate::acp::event_store::ControlKnowledge::Known(Some(park))) => {
                expected == Some(park.seq)
            }
            Ok(crate::acp::event_store::ControlKnowledge::Known(None)) => expected.is_none(),
            Ok(crate::acp::event_store::ControlKnowledge::Indeterminate) => {
                explicit_input && expected.is_none()
            }
            Err(_) => false,
        })
        .await
        .unwrap_or(false)
    }

    fn record_delivered_prompts(&self, id: &str, ids: &[String]) {
        let mut all = self
            .delivered_prompt_ids
            .lock()
            .expect("delivered_prompt_ids mutex poisoned");
        let recent = all.entry(id.to_string()).or_default();
        recent.extend(ids.iter().cloned());
        while recent.len() > MAX_DELIVERED_PROMPT_IDS {
            recent.pop_front();
        }
    }

    /// Whether the drain delivered `prompt_id` recently and its row is gone.
    pub(crate) fn was_prompt_delivered(&self, id: &str, prompt_id: &str) -> bool {
        self.delivered_prompt_ids
            .lock()
            .expect("delivered_prompt_ids mutex poisoned")
            .get(id)
            .is_some_and(|recent| recent.iter().any(|p| p == prompt_id))
    }

    pub(crate) fn forget_delivered_prompts(&self, id: &str) {
        self.delivered_prompt_ids
            .lock()
            .expect("delivered_prompt_ids mutex poisoned")
            .remove(id);
    }

    /// Drop a set of queue rows and the attachment bytes buffered for them.
    /// Shared by the delivered path and the undeliverable-husk path so both
    /// leave the queue and the pending-attachment store consistent.
    async fn retire_drained_rows(self: &Arc<Self>, id: &str, ids: Vec<String>) {
        for pid in &ids {
            self.acp_event_store
                .delete_pending_attachments_for_ref(id, pid);
        }
        let retire: std::collections::HashSet<String> = ids.into_iter().collect();
        self.mutate_instance_persisted(id, move |inst| {
            inst.queued_prompts.retain(|q| !retire.contains(&q.id));
        })
        .await;
    }

    /// Clear the idle-dormant marker for a session that has queued work so the
    /// reconciler's resume pass respawns its worker, after which the next tick
    /// drains the queue (see `acp_reconciler::drain_queued_prompts`).
    ///
    /// Deliberately does NOT kick a resume directly: routing the wake through
    /// the resume pass keeps that pass's respawn budget/park guard and never
    /// spawns while holding a lock, so it cannot hit the #3172 re-entrant-spawn
    /// deadlock the way a `send_turn`-under-lock wake would. Persists the clear
    /// via the instances-write path (not `instance_lock`), so a daemon restart
    /// keeps the session awake and the write never blocks a spawn. Guards on
    /// `is_idle_dormant` so a session woken by another path between the
    /// reconciler snapshot and this call is left untouched.
    pub(crate) async fn wake_dormant_for_queue_drain(self: &Arc<Self>, id: &str) {
        if !self.instances.read().await.iter().any(|row| {
            row.id == id
                && row.ensure_startable().is_ok()
                && row.require_resolved_acp_selection().is_ok()
        }) {
            return;
        }
        let Ok(control) = self.fold_control_state(id).await else {
            return;
        };
        if control.connection_unavailable.is_some()
            || matches!(
                control.sidebar_phase,
                crate::acp::state::SidebarPhase::Error
                    | crate::acp::state::SidebarPhase::PromptFailed
            )
        {
            return;
        }
        self.mutate_instance_persisted(id, |inst| {
            if inst.is_idle_dormant()
                && inst.ensure_startable().is_ok()
                && inst.require_resolved_acp_selection().is_ok()
            {
                inst.idle_dormant_since = None;
            }
        })
        .await;
    }

    /// Per-session ordering for mirrored queue writes.
    pub(crate) async fn persist_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        {
            let guard = self.persist_locks.read().await;
            if let Some(lock) = guard.get(id) {
                return lock.clone();
            }
        }
        let mut guard = self.persist_locks.write().await;
        guard
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub async fn instance_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        crate::server::state::instance_lock_in(&self.instance_locks, id).await
    }

    /// The session's single prompt-submission authority: hold this guard
    /// across the whole decide-then-dispatch step, so the `Sent` / `Steered` /
    /// `Queued` disposition ([`crate::acp::dispatch::PromptDispatch`]) is
    /// settled atomically for every surface that can start a turn (both prompt
    /// endpoints, the plugin host's `sessions.turn.send`, the queue drain, and
    /// the pending-initial-turn drain). Every barrier that quiesces a worker
    /// holds it too: stop, trash, archive, snooze, ACP shutdown, agent switch,
    /// ACP disable, `attach_project`, the tied-worktree renames, and every
    /// permanent delete. The drain reads status and the
    /// trashed/archived/snoozed flags once and then reaches `send_turn`, which
    /// respawns a worker it finds gone, so a quiesce landing inside that window
    /// is undone and a delete races teardown against a live delivery. The
    /// supervisor's reapers stay outside this: they drop a handle rather than
    /// start a turn, so the worst they do to a delivery in flight is fail it,
    /// and a failed delivery leaves its rows queued for the next tick. See
    /// #3621 and #3650. Callers that have not yet proved the session exists take
    /// [`Self::prompt_submission_for_session`] instead.
    ///
    /// Two rules make this work, and neither is optional:
    ///
    /// 1. **Decide and dispatch under one hold.** Dispatch reads the qualified
    ///    [`Self::fold_control_state`]. Local intent publication does not prove
    ///    Native admission or open its canonical active turn.
    /// 2. **Never `instance_lock`.** `send_turn` waits on worker readiness, and
    ///    the resume it waits for builds its spawn request under `instance_lock`
    ///    (`acp_reconciler::build_spawn_request`). A submitter that held that
    ///    lock would stall the very resume it is waiting for and give up after
    ///    `WORKER_READY_TIMEOUT`. Where both are genuinely needed, take this
    ///    one first and release `instance_lock` before the wait: the prompt
    ///    handlers claim this guard on entry and wake under it, and
    ///    `touch_and_wake_on_prompt` drops `instance_lock` before returning.
    ///    Never the reverse order.
    pub(crate) async fn prompt_submission(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        #[cfg(test)]
        if let Some(tap) = self.submission_claims.get() {
            let _ = tap.send(id.to_string());
        }
        self.prompt_gate(id).await.lock_owned().await
    }

    /// [`Self::prompt_submission`] for a pass that treats contention as a
    /// refusal rather than a queue, so it never stalls behind a long-running
    /// submission (#4092). Not a claim: it does not report to
    /// [`Self::watch_submission_claims`].
    pub(crate) async fn try_prompt_submission(
        &self,
        id: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let guard = self.prompt_gate(id).await.try_lock_owned().ok()?;
        // A vanished session, as in `admit_prompt_submission`: forgetting
        // keeps `prompt_locks` from leaking an entry nothing else prunes.
        if self.admits_turn(&SessionCaller::User, id).await.is_err() {
            drop(guard);
            self.forget_prompt_lock(id).await;
            return None;
        }
        Some(guard)
    }

    /// The per-session submission gate, vivified on first use.
    async fn prompt_gate(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let lock = {
            let guard = self.prompt_locks.read().await;
            guard.get(id).cloned()
        };
        match lock {
            Some(lock) => lock,
            None => {
                let mut locks = self.prompt_locks.write().await;
                locks.retain(|_, lock| Arc::strong_count(lock) > 1);
                locks
                    .entry(id.to_owned())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                    .clone()
            }
        }
    }

    /// [`Self::prompt_submission`] for a caller that has not yet proved it may
    /// act on the session. `Err` means "do not act", and no registry entry is
    /// left behind for an id that was never admitted: the registry
    /// auto-vivifies per id it is asked for and nothing else prunes it, so an
    /// authenticated client probing random ids would otherwise grow it for the
    /// daemon's lifetime (#3651).
    ///
    /// The re-check under the guard is what makes a permanent delete a
    /// barrier (#3650). A delete holds this guard across its irreversible
    /// teardown and removes the session row before dropping its lock, so both
    /// a waiter parked on that lock and one that vivified a fresh entry after
    /// `forget_prompt_lock` observe the removal and decline.
    pub(crate) async fn admit_prompt_submission(
        &self,
        caller: &SessionCaller,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, TurnAdmissionError> {
        self.admits_turn(caller, id).await?;
        let guard = self.prompt_submission(id).await;
        if let Err(e) = self.admits_turn(caller, id).await {
            drop(guard);
            // Only for a vanished session.
            if matches!(e, TurnAdmissionError::SessionNotFound) {
                self.forget_prompt_lock(id).await;
            }
            return Err(e);
        }
        Ok(guard)
    }

    /// May `caller` open a turn on `id`? Existence plus, for a plugin, the
    /// immutable ownership gate: a plugin may act only on a session it
    /// created. Decided before any live state is folded, so a foreign session
    /// answers `not_owner` whatever it is currently doing (#3685).
    pub(crate) async fn admits_turn(
        &self,
        caller: &SessionCaller,
        id: &str,
    ) -> Result<(), TurnAdmissionError> {
        let instances = self.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return Err(TurnAdmissionError::SessionNotFound);
        };
        match caller {
            SessionCaller::User
            | SessionCaller::PluginMessage { .. }
            | SessionCaller::Session { .. } => Ok(()),
            SessionCaller::Plugin { plugin_id } => {
                if inst.created_by_plugin.as_deref() == Some(plugin_id.as_str()) {
                    Ok(())
                } else {
                    Err(TurnAdmissionError::NotOwner)
                }
            }
        }
    }

    /// [`Self::admit_prompt_submission`] for a user surface, which only ever
    /// fails on a session that no longer exists.
    pub(crate) async fn prompt_submission_for_session(
        &self,
        id: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.admit_prompt_submission(&SessionCaller::User, id)
            .await
            .ok()
    }

    /// Settle the prompt's disposition under a submission guard the caller
    /// already holds, so every turn-starting surface decides and dispatches as
    /// one step instead of dispatching unconditionally after the wait (#3649).
    ///
    /// Separate from the claim because the two are not adjacent: every caller
    /// takes [`Self::admit_prompt_submission`] on entry (a `/acp/cancel` must
    /// not be able to overtake the prompt it is meant to stop, see
    /// `api::acp::acp_cancel`) and only has an `idle_dormant` to decide with
    /// after the wake it runs under the hold.
    pub(crate) async fn prompt_dispatch_under_submission(
        &self,
        id: &str,
        text: &str,
        idle_dormant: bool,
        no_revive: bool,
    ) -> anyhow::Result<crate::acp::dispatch::PromptDispatch> {
        let control = self.fold_control_state(id).await?;
        if let Some(unavailability) = control.connection_unavailable {
            return Ok(crate::acp::dispatch::PromptDispatch::Unavailable { unavailability });
        }
        let running = self.acp_supervisor.is_running(id).await;
        if no_revive && !running {
            return Ok(crate::acp::dispatch::PromptDispatch::Queued {
                reason: crate::acp::dispatch::QueueReason::WorkerDown,
            });
        }
        // Settled here, under the guard, rather than probed by each handler before it
        // claims one.
        let rate_limit_parked = !running && !idle_dormant && self.is_rate_limit_parked(id).await?;
        let liveness = crate::acp::dispatch::WorkerLiveness {
            running,
            idle_dormant,
            rate_limit_parked,
        };
        let dispatch = crate::acp::dispatch::decide(&control, liveness);
        Ok(crate::acp::dispatch::hold_solo_command(
            dispatch,
            self.is_solo_command(id, text).await,
        ))
    }

    async fn is_solo_command(&self, id: &str, text: &str) -> bool {
        self.agent_profile(id, Some(text))
            .await
            .is_some_and(|classified| classified.profile.is_solo_command(text))
    }

    /// The agent and profile that classify the session's prompts: its worker's agent, else the
    /// agent its next spawn picks. Queue boundaries, solo-command holds, publication and the advertised
    /// aliases share this identity. Given `text` that cannot match a declared reset alias, a
    /// worker's profile skips the configuration read. `None` for an unknown session.
    pub(crate) async fn agent_profile(
        &self,
        id: &str,
        text: Option<&str>,
    ) -> Option<crate::acp::supervisor::Classified> {
        use crate::acp::supervisor::{Classified, SessionAgent};
        let (next, source_profile, project_path) = {
            let instances = self.instances.read().await;
            let inst = instances.iter().find(|i| i.id == id)?;
            (
                SessionAgent::Next {
                    tool: inst.tool.clone(),
                    explicit: inst.agent_name.clone(),
                },
                inst.source_profile.clone(),
                std::path::PathBuf::from(&inst.project_path),
            )
        };
        let agent = match self.acp_supervisor.worker_agent_key(id).await {
            Some(key)
                if text
                    .is_some_and(|t| !crate::acp::agent_profiles::could_be_declared_alias(t)) =>
            {
                let profile = crate::acp::agent_profiles::resolve(&key);
                return Some(Classified {
                    agent: key,
                    profile,
                });
            }
            Some(key) => SessionAgent::Worker(key),
            None => next,
        };
        Some(agent.classify(&source_profile, &project_path).await)
    }

    /// See [`crate::acp::dispatch::WorkerLiveness::rate_limit_parked`].
    async fn is_rate_limit_parked(&self, id: &str) -> anyhow::Result<bool> {
        let store = Arc::clone(&self.acp_event_store);
        let id = id.to_string();
        match tokio::task::spawn_blocking(move || store.rate_limit_park(&id)).await?? {
            crate::acp::event_store::ControlKnowledge::Known(park) => Ok(park.is_some()),
            crate::acp::event_store::ControlKnowledge::Indeterminate =>
                anyhow::bail!("Conversation control history is unconfirmed; attach the retained runtime before submitting work"),
        }
    }

    /// Prune unused submission authority without splitting held or queued guards.
    /// A miss also reaps unreferenced entries, so deferred deleted gates stay bounded.
    pub(crate) async fn forget_prompt_lock(&self, id: &str) {
        let mut locks = self.prompt_locks.write().await;
        if locks
            .get(id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(id);
        }
    }

    /// The cleanup caller owns native absence exclusion and runs on a blocking thread.
    pub(crate) fn forget_prompt_lock_blocking(&self, id: &str) {
        let mut locks = self.prompt_locks.blocking_write();
        if locks
            .get(id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(id);
        }
    }

    /// Registry size for a test asserting `prompt_locks` stays bounded (e.g.
    /// does not grow for ids that were never admitted past an existence
    /// check).
    #[cfg(test)]
    pub(crate) async fn prompt_locks_len(&self) -> usize {
        self.prompt_locks.read().await.len()
    }

    /// Arm the install barrier for one test. Each producer read reports its
    /// session id to the receiver and waits for the returned ack before it
    /// installs; dropping the receiver disarms the gate with the service.
    #[cfg(test)]
    pub(crate) fn arm_install_barrier(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<(String, tokio::sync::oneshot::Sender<()>)> {
        let (tx, reads) = tokio::sync::mpsc::unbounded_channel();
        *self
            .install_barrier
            .lock()
            .expect("install_barrier mutex poisoned") = Some(tx);
        reads
    }

    /// Block an armed install until the test releases it.
    #[cfg(test)]
    pub(super) async fn await_install_barrier(&self, id: &str) {
        let sender = self
            .install_barrier
            .lock()
            .expect("install_barrier mutex poisoned")
            .clone();
        let Some(tx) = sender else { return };
        let (ack, released) = tokio::sync::oneshot::channel();
        if tx.send((id.to_string(), ack)).is_ok() {
            let _ = released.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_native_prompt_send_gate(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (arrived, arrival) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        *self
            .native_prompt_send_gate
            .lock()
            .expect("prompt send gate poisoned") = Some((arrived, released));
        (arrival, release)
    }

    /// Report every [`Self::prompt_submission`] claim at the one moment a
    /// deletion-race test can use: the claimer has cleared
    /// [`Self::prompt_submission_for_session`]'s pre-acquisition existence
    /// check and has not yet touched `prompt_locks`, so a delete landing now
    /// is precisely the race the post-acquisition check exists for. Sampling
    /// the raw claim rather than the admission above it keeps the same
    /// checkpoint on a build where the drains take the vivifying guard, so the
    /// test still fails there instead of hanging. One watcher per service.
    #[cfg(test)]
    pub(crate) fn watch_submission_claims(&self) -> tokio::sync::mpsc::UnboundedReceiver<String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.submission_claims
            .set(tx)
            .expect("one submission watcher per service");
        rx
    }

    #[cfg(test)]
    pub(crate) fn arm_creation_commit(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<(String, tokio::sync::oneshot::Sender<()>)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self
            .creation_commit_barrier
            .lock()
            .expect("creation commit barrier poisoned") = Some(tx);
        rx
    }
}

const TERMINAL_INITIAL_TURN_READY_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// What holds a terminal initial prompt back: a one-time Claude Code dialog, never accepted
/// on the user's behalf, or a person's draft in the input box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalPromptBlocker {
    FolderNotTrusted,
    BypassNotAccepted,
    /// A status rule shows the agent on a dialog or question for a person.
    AgentWaiting,
    /// A person's unsent text is in the input box.
    InputLineBusy,
}

impl TerminalPromptBlocker {
    /// Recognizes the dialogs from the plain-text screen of a Claude Code pane.
    pub(crate) fn detect(tool: &str, screen: &str) -> Option<Self> {
        if tool != "claude" {
            return None;
        }
        let screen = screen.to_lowercase();
        if screen.contains("yes, i trust this folder") {
            Some(Self::FolderNotTrusted)
        } else if screen.contains("yes, i accept") && screen.contains("bypass permissions mode") {
            Some(Self::BypassNotAccepted)
        } else {
            None
        }
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::FolderNotTrusted => "agent_folder_not_trusted",
            Self::BypassNotAccepted => "agent_bypass_not_accepted",
            Self::AgentWaiting => "agent_waiting",
            Self::InputLineBusy => crate::daemon::ApiErrorCode::InputLineBusy.as_str(),
        }
    }
}

impl std::fmt::Display for TerminalPromptBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FolderNotTrusted => f.write_str(
                "Claude Code is asking whether to trust this folder, so the prompt was not typed. \
                 Turn on `pre_trust_agent_folders` (Settings, Agents, \"Skip the Agent's trust this \
                 folder prompt\", or `[session] pre_trust_agent_folders = true` in config.toml) to \
                 start new sessions trusted, or open the session once and trust the folder.",
            ),
            Self::BypassNotAccepted => f.write_str(
                "Claude Code is asking you to accept Bypass Permissions mode, so the prompt was not \
                 typed. Open the session once and accept it.",
            ),
            Self::AgentWaiting => f.write_str(
                "The agent is waiting on a dialog or question in its terminal, so the prompt was not \
                 typed. Answer it in the session, then send the prompt.",
            ),
            Self::InputLineBusy => f.write_str(
                "The agent's input box holds text someone typed and has not sent, so the prompt \
                 was not typed. Send it yourself once the box is clear.",
            ),
        }
    }
}

impl std::error::Error for TerminalPromptBlocker {}

/// Whether the visible screen, not its scrollback, shows the agent's input box. A first-run dialog
/// is an error carrying its [`TerminalPromptBlocker`]; any other screen without
/// a ready marker, such as a stale one that has since scrolled away, is `false`.
fn pane_accepts_automatic_input(
    instance: &Instance,
    tmux: &crate::tmux::Session,
    pane: &str,
) -> anyhow::Result<bool> {
    let capture = tmux.try_capture_pane_in(pane, 0)?;
    #[cfg(test)]
    crate::tmux::test_helpers::after_screen_captured(pane);
    let screen = crate::tmux::utils::strip_ansi(&capture);
    if let Some(blocker) = TerminalPromptBlocker::detect(&instance.tool, &screen) {
        return Err(blocker.into());
    }
    if instance.input_line_of(&capture) == crate::tmux::InputLine::Draft {
        return Err(TerminalPromptBlocker::InputLineBusy.into());
    }
    let markers = instance.ready_markers();
    if markers.is_empty() {
        // No marker says the box is drawn, but a status rule can still show the
        // agent parked on a question for a person: never type into that.
        if let Some((Some(crate::session::Status::Waiting), _)) = instance.detect_pane_now(
            &instance.source_profile,
            tmux,
            Some((&capture, 0)),
            Some(pane),
        ) {
            return Err(TerminalPromptBlocker::AgentWaiting.into());
        }
        // No marker says the box is drawn, so the caller's own wait stood in for it.
        return Ok(true);
    }
    let screen = screen.to_lowercase();
    Ok(markers.iter().any(|marker| screen.contains(marker)))
}

/// How long an agent without a ready marker gets to draw its input box before
/// the prompt is typed anyway.
const MARKERLESS_READY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Blocks until the terminal session's agent process is up (alive pane, not a
/// bare shell) and its ready marker is showing. An agent without a ready marker
/// cannot say when its box is drawn, so it holds [`MARKERLESS_READY_WAIT`] to
/// start instead.
fn wait_for_terminal_agent(instance: &Instance, budget: std::time::Duration) -> anyhow::Result<()> {
    // A shell or wrapper has no agent readiness signal; typing the prompt there
    // would run it as a command. A plugin launch stores its declared command, so
    // it is the agent's own program, not an override.
    anyhow::ensure!(
        !instance.expects_shell() && instance.launches_agent_itself(),
        "initial prompts are only typed into a known agent"
    );
    let markers = instance.ready_markers();
    let started = std::time::Instant::now();
    let deadline = started + budget;
    let probe_deadline = if markers.is_empty() {
        started + budget.min(MARKERLESS_READY_WAIT)
    } else {
        deadline
    };
    // A probe error is "not ready yet" while the pane is still starting; the
    // last one is reported only when the budget runs out.
    let (name, physical) = loop {
        match crate::server::api::sessions::ready_agent_target_for_automatic_input(instance) {
            Ok(Some(target)) => break target,
            probe if std::time::Instant::now() >= probe_deadline => {
                return Err(match probe {
                    Err(error) => error.context(format!(
                        "the agent was not running within {}s",
                        budget.as_secs()
                    )),
                    Ok(_) => {
                        anyhow::anyhow!("the agent was not running within {}s", budget.as_secs())
                    }
                });
            }
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let pane = &physical.identity.pane_id;
    let tmux = crate::tmux::Session::from_observation(&name, Arc::clone(&physical));
    if markers.is_empty() {
        std::thread::sleep(probe_deadline.saturating_duration_since(std::time::Instant::now()));
    } else {
        let ready = tmux
            .wait_until_ready_unless(remaining, &markers, |screen| {
                TerminalPromptBlocker::detect(&instance.tool, screen)
            })
            .map_err(anyhow::Error::from)?;
        anyhow::ensure!(
            ready,
            "the agent was not ready within {}s",
            budget.as_secs()
        );
    }
    // A person's draft is "not yet" too, until the budget runs out.
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if !instance.wait_for_input_line(&tmux, pane, remaining) {
        return Err(TerminalPromptBlocker::InputLineBusy.into());
    }
    Ok(())
}

/// Whether `current` is the same turn of the same launch as `waited`.
fn same_terminal_turn(
    current: &Instance,
    current_text: &str,
    waited: &Instance,
    waited_text: &str,
) -> bool {
    current.lifecycle_generation == waited.lifecycle_generation
        && current.title == waited.title
        && current.tool == waited.tool
        && current_text == waited_text
}

/// Disk writes tried before a consumed turn is only suppressed in memory.
const CLEAR_PERSIST_ATTEMPTS: u32 = 3;

/// Releases a session's `pending_drains` claim on every exit path of
/// [`SessionService::drain_pending_initial_turn`], including panics.
struct PendingDrainGuard {
    service: Arc<SessionService>,
    id: String,
}

impl Drop for PendingDrainGuard {
    fn drop(&mut self) {
        self.service
            .pending_drains
            .lock()
            .expect("pending_drains mutex poisoned")
            .remove(&self.id);
    }
}

pub(super) struct CreationProfileGuard {
    service: Arc<SessionService>,
    profile: String,
}

impl Drop for CreationProfileGuard {
    fn drop(&mut self) {
        let mut profiles = self
            .service
            .creations_by_profile
            .lock()
            .expect("creation profiles mutex poisoned");
        let count = profiles
            .get_mut(&self.profile)
            .expect("active creation profile");
        *count -= 1;
        if *count == 0 {
            profiles.remove(&self.profile);
        }
    }
}

/// Bounded live view: creation progress is display-only, so it never grows
/// with hook output. Output lines are also capped individually, because a
/// single hook line can be arbitrarily large.
const CREATION_PROGRESS_LINES: usize = 20;
const CREATION_PROGRESS_LINE_CHARS: usize = 400;
/// Minimum spacing between two published output lines, so a chatty hook cannot
/// drive a snapshot-sized write per line. Phase and command changes publish
/// immediately.
const CREATION_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

fn bounded_progress_line(line: &str) -> String {
    match line
        .char_indices()
        .nth(CREATION_PROGRESS_LINE_CHARS)
        .map(|(end, _)| end)
    {
        Some(end) => format!("{}...", &line[..end]),
        None => line.to_owned(),
    }
}

/// Let the next output line publish immediately. A hook that prints one line
/// and then blocks must not stay invisible behind the rate limit.
fn allow_immediate_output(entry: &mut CreationEntry) {
    entry.published_at = std::time::Instant::now()
        .checked_sub(CREATION_PROGRESS_INTERVAL)
        .unwrap_or_else(std::time::Instant::now);
}

/// Whether the creation may still be cancelled or launched.
enum CreationLifecycle {
    Running,
    Cancelled,
    Committed,
}

struct CreationEntry {
    lifecycle: CreationLifecycle,
    progress: CreationProgress,
    published_at: std::time::Instant,
    /// Fired by a cancel, for work that can stop early, such as an image pull.
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Debug, thiserror::Error)]
#[error("Session creation cancelled")]
pub(crate) struct CreationCancelled;

impl CreationCancelled {
    /// A create's setup that fails once `cancel` fired reads as cancelled, whatever the setup
    /// reported: a cancelled shared pull, say, or the create's own cancel ending its wait.
    pub(crate) fn or_error(
        cancel: &tokio_util::sync::CancellationToken,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if cancel.is_cancelled() {
            Self.into()
        } else {
            error
        }
    }
}

pub(super) struct CreationGuard {
    service: Arc<SessionService>,
    id: String,
    entry: Arc<std::sync::Mutex<CreationEntry>>,
}

impl CreationGuard {
    /// Fires when the creation is cancelled.
    pub(super) fn cancellation(&self) -> tokio_util::sync::CancellationToken {
        self.entry
            .lock()
            .expect("creation entry poisoned")
            .cancel
            .clone()
    }

    pub(super) fn check(&self) -> Result<(), CreationCancelled> {
        if matches!(
            self.entry
                .lock()
                .expect("creation entry poisoned")
                .lifecycle,
            CreationLifecycle::Cancelled
        ) {
            Err(CreationCancelled)
        } else {
            Ok(())
        }
    }

    pub(super) fn commit(&self) -> Result<(), CreationCancelled> {
        #[cfg(test)]
        if let Some(tx) = self
            .service
            .creation_commit_barrier
            .lock()
            .expect("creation commit barrier poisoned")
            .take()
        {
            let (ack, released) = tokio::sync::oneshot::channel();
            if tx.send((self.id.clone(), ack)).is_ok() {
                released
                    .blocking_recv()
                    .expect("creation commit barrier released");
            }
        }
        let mut entry = self.entry.lock().expect("creation entry poisoned");
        match entry.lifecycle {
            CreationLifecycle::Cancelled => Err(CreationCancelled),
            CreationLifecycle::Running | CreationLifecycle::Committed => {
                entry.lifecycle = CreationLifecycle::Committed;
                Ok(())
            }
        }
    }

    /// Enter a phase, discarding the previous phase's command and output.
    pub(super) fn phase(&self, phase: CreationPhase) {
        {
            let mut entry = self.entry.lock().expect("creation entry poisoned");
            entry.progress.phase = phase;
            entry.progress.command = None;
            entry.progress.output.clear();
            allow_immediate_output(&mut entry);
        }
        self.service.publish_creation_progress();
    }

    pub(super) fn command(&self, command: &str) {
        {
            let mut entry = self.entry.lock().expect("creation entry poisoned");
            entry.progress.command = Some(bounded_progress_line(command));
            allow_immediate_output(&mut entry);
        }
        self.service.publish_creation_progress();
    }

    fn output(&self, line: &str) {
        {
            let mut entry = self.entry.lock().expect("creation entry poisoned");
            let output = &mut entry.progress.output;
            if output.len() == CREATION_PROGRESS_LINES {
                output.remove(0);
            }
            output.push(bounded_progress_line(line));
            if entry.published_at.elapsed() < CREATION_PROGRESS_INTERVAL {
                return;
            }
            entry.published_at = std::time::Instant::now();
        }
        self.service.publish_creation_progress();
    }

    /// Route one hook event into the published progress.
    pub(super) fn hook_event(&self, event: crate::session::config::repo_config::HookProgress) {
        use crate::session::config::repo_config::HookProgress;
        match event {
            HookProgress::Started(command) => self.command(&command),
            HookProgress::Output(line) => self.output(&line),
        }
    }
}

impl Drop for CreationGuard {
    fn drop(&mut self) {
        self.service
            .active_creations
            .lock()
            .expect("creation registry poisoned")
            .remove(&self.id);
        self.service.publish_creation_progress();
    }
}

/// Releases the in-flight slot and wakes waiters on every exit path of the
/// winning create, including an error return or a panic unwinding through
/// the caller.
struct InFlightGuard {
    service: Arc<SessionService>,
    scope: (String, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut in_flight = self
            .service
            .create_in_flight
            .lock()
            .expect("create_in_flight mutex poisoned");
        if let Some(entry) = in_flight.remove(&self.scope) {
            entry.notify.notify_waiters();
        }
    }
}

/// Match a plugin create request against the persisted sessions by
/// `(created_by_plugin, idempotency key)`. Archived, snoozed, and trashed
/// sessions still match: the record exists, so the create already happened;
/// returning it does not restore or unarchive anything. Only a hard-deleted
/// record (absent from the list) frees the key.
fn find_idempotent_match(
    instances: &[Instance],
    plugin_id: &str,
    key: &str,
    payload_hash: &str,
) -> IdempotentMatch {
    for instance in instances {
        if instance.created_by_plugin.as_deref() != Some(plugin_id) {
            continue;
        }
        let Some(record) = &instance.plugin_create_idempotency else {
            continue;
        };
        if record.key != key {
            continue;
        }
        if record.payload_hash == payload_hash {
            if instance.status == crate::session::Status::Creating {
                return IdempotentMatch::Pending;
            }
            return IdempotentMatch::Same(Box::new(instance.clone()));
        }
        return IdempotentMatch::Conflict;
    }
    IdempotentMatch::None
}

/// Versioned request hash with fixed field order and length-prefixed values.
/// Plugin trust inputs are forced and are not part of request identity.
fn spec_payload_hash(spec: &StructuredSessionSpec) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut field = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0x1f]);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
        hasher.update([0x1e]);
    };
    field("version", "1");
    field("title", spec.title.as_deref().unwrap_or_default());
    field("path", &spec.path);
    field("group", &spec.group);
    field("tool", &spec.tool);
    field("worktree_enabled", &spec.worktree_enabled.to_string());
    field(
        "worktree_branch",
        spec.worktree_branch.as_deref().unwrap_or_default(),
    );
    field("create_new_branch", &spec.create_new_branch.to_string());
    field(
        "base_branch",
        spec.base_branch.as_deref().unwrap_or_default(),
    );
    field("sandbox", &spec.sandbox.to_string());
    field(
        "sandbox_image",
        spec.sandbox_image.as_deref().unwrap_or_default(),
    );
    field("yolo_mode", &spec.yolo_mode.to_string());
    field("extra_env", &spec.extra_env.join("\x1f"));
    field("extra_args", &spec.extra_args);
    field("command_override", &spec.command_override);
    field("extra_repo_paths", &spec.extra_repo_paths.join("\x1f"));
    field("scratch", &spec.scratch.to_string());
    field(
        "custom_instruction",
        spec.custom_instruction.as_deref().unwrap_or_default(),
    );
    field("profile", &spec.profile);
    field(
        "initial_turn",
        spec.pending_initial_turn
            .as_ref()
            .map_or("", |(text, _)| text.as_str()),
    );
    field(
        "acp_mode_id",
        spec.acp_mode_id.as_deref().unwrap_or_default(),
    );
    field("view", &format!("{:?}", spec.view));
    field("agent_name", spec.agent_name.as_deref().unwrap_or_default());
    field(
        "agent_model",
        spec.agent_model.as_deref().unwrap_or_default(),
    );
    field(
        "agent_effort",
        spec.agent_effort.as_deref().unwrap_or_default(),
    );
    field(
        "import_acp_session_id",
        spec.import_acp_session_id.as_deref().unwrap_or_default(),
    );
    if let Some(binding) = &spec.import_binding {
        field("import_binding", &format!("{binding:?}"));
    }
    if spec.pull_latest_image {
        field("pull_latest_image", "true");
    }
    use std::fmt::Write;
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn prompt_touch_rejection(
    row: &crate::session::Instance,
    generation: u64,
    title: &str,
    provider: Option<&str>,
    view: crate::session::View,
    no_revive: bool,
) -> Option<PromptTouch> {
    if let Err(blocked) = row.ensure_startable() {
        return Some(PromptTouch::Blocked(blocked));
    }
    if row.lifecycle_generation != generation
        || row.title != title
        || row.agent_provider.as_deref() != provider
        || row.view != view
        || row.terminal_handoff.is_some()
        || (row.is_structured() && !row.launch_is_finalized())
    {
        return Some(PromptTouch::WorkerNotReady);
    }
    if no_revive
        && (row.is_snoozed()
            || row.is_idle_dormant()
            || row.status == crate::session::Status::Stopped)
    {
        return Some(PromptTouch::RevivalRefused);
    }
    None
}

/// Apply an accepted prompt gesture to the authoritative row before native commit.
/// A wake lifts snooze/dormancy; other prompts advance recency monotonically.
/// Both paths clear Ignore, since the user engaged with the row.
///
/// Advancing `last_accessed_at` on disk is the signal `merge_user_action_diff`
/// (`session/instance/merge.rs`) keys on to clear a park, which is right for a
/// real user gesture (#3465 was about a passive stamp reaching that arm).
pub(crate) fn apply_prompt_persist_to_disk(disk: &mut crate::session::Instance, wake: bool) {
    if wake {
        disk.touch_last_accessed();
    } else {
        let now = crate::time::Timestamp::now();
        disk.last_accessed_at = disk.last_accessed_at.max(Some(now));
        disk.ignored_at = None;
    }
}

/// Slash commands (a first token like `/compact`, not a path) and daemon-generated
/// turns never carry the default instructions.
pub(crate) fn takes_default_instructions(
    text: &str,
    synthesized: bool,
    origin: crate::daemon::PromptOrigin,
) -> bool {
    !synthesized && origin != crate::daemon::PromptOrigin::Aoe && !is_slash_command(text)
}

fn is_slash_command(text: &str) -> bool {
    text.split_whitespace().next().is_some_and(|token| {
        token.strip_prefix('/').is_some_and(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
        })
    })
}

/// `instructions` and a blank line before `text`, when the instructions are
/// non-blank.
fn prepend_instructions(instructions: Option<&str>, text: &str) -> String {
    match instructions.map(str::trim) {
        Some(i) if !i.is_empty() => format!("{i}\n\n{text}"),
        _ => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::supervisor::test_support::save_agent_record;

    #[test]
    fn default_instructions_prepend_cases() {
        use crate::daemon::PromptOrigin::{Aoe, Dashboard};
        // (text, synthesized, origin, takes)
        let skip_cases = [
            ("hi", false, Dashboard, true),
            ("/clear", false, Dashboard, false),
            ("  /compact", false, Dashboard, false),
            ("/review foo", false, Dashboard, false),
            ("/home/me/x.rs panics", false, Dashboard, true),
            ("/tmp/a b", false, Dashboard, true),
            ("hi", true, Dashboard, false),
            ("hi", false, Aoe, false),
        ];
        for (text, synthesized, origin, takes) in skip_cases {
            assert_eq!(
                takes_default_instructions(text, synthesized, origin),
                takes,
                "{text} synthesized={synthesized} {origin:?}"
            );
        }

        // (instructions, text, expected)
        let cases = [
            (Some("Be terse."), "hi", "Be terse.\n\nhi"),
            (Some("  Be terse.\n"), "hi", "Be terse.\n\nhi"),
            (Some("  \n"), "hi", "hi"),
            (None, "hi", "hi"),
        ];
        for (instructions, text, expected) in cases {
            assert_eq!(
                prepend_instructions(instructions, text),
                expected,
                "{instructions:?}"
            );
        }
    }

    /// The default instructions decision is durable: once the first
    /// `UserPromptSent` is pruned, a later prompt is not prefixed.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_apply_once_across_event_retention() {
        // (first text, session id, expected payloads)
        let cases: [(&str, &str, bool, &[&str]); 4] = [
            ("one", "retained", false, &["Be terse.\n\none", "two"]),
            ("/compact", "retained-cmd", false, &["/compact", "two"]),
            // A driven reset forwards no prompt, but still consumes the flag.
            ("/clear", "retained-clear", false, &["two"]),
            // A session that predates the setting arrives with the flag set (v072).
            ("one", "retained-legacy", true, &["one", "two"]),
        ];
        for (first, id, sent, expected) in cases {
            default_instructions_once_after_retention(first, id, sent, expected).await;
        }
    }

    struct InstructionsFixture {
        _home: crate::session::test_support::AppDirGuard,
        _live: Option<std::os::unix::net::UnixListener>,
        storage: crate::session::Storage,
        store: Arc<crate::acp::event_store::EventStore>,
        service: Arc<SessionService>,
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
        state: Arc<crate::server::state::AppState>,
    }

    async fn instructions_fixture(id: &str, sent_at_creation: bool) -> InstructionsFixture {
        let home = crate::session::test_support::isolate_app_dir();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[session]\ndefault_instructions = \"Be terse.\"\n").unwrap();
        let mut row = structured_idle_row(id, "claude");
        row.source_profile = "default".into();
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
        row.default_instructions_sent = sent_at_creation;
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|instances, _| {
                instances.push(row.clone());
                Ok(())
            })
            .unwrap();
        let store = Arc::new(crate::acp::event_store::EventStore::temporary_for_test(3).unwrap());
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![row],
            Vec::new(),
            Vec::new(),
            None,
            Some(Arc::clone(&store)),
            |_| {},
            |supervisor| supervisor,
        );
        let service = state.session_service.clone();
        let live = save_agent_record(id, "claude", true);
        let mut record = crate::process::worker_registry::load_strict(id)
            .unwrap()
            .unwrap();
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        record.runner_identity = crate::process::process_birth_identity(record.pid).unwrap();
        crate::process::worker_registry::save(&record).unwrap();
        let prompts = service
            .acp_supervisor
            .test_insert_worker_prompt_recording(&state.instances.read().await[0])
            .await;
        InstructionsFixture {
            _home: home,
            _live: live,
            storage,
            store,
            service,
            prompts,
            state,
        }
    }

    /// Delivers `text`; the prompt's journal seq, `None` when the append failed.
    async fn send_text_result(
        service: &Arc<SessionService>,
        id: &str,
        text: &str,
    ) -> Result<Option<u64>, SendTurnError> {
        service
            .send_classified_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text,
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    no_revive: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                    origin_session: None,
                    resume_reservation: None,
                },
                None,
            )
            .await
    }

    async fn send_text(service: &Arc<SessionService>, id: &str, text: &str) -> Option<u64> {
        send_text_result(service, id, text)
            .await
            .unwrap_or_else(|error| panic!("{id} {text:?}: expected delivery: {error:?}"))
    }

    async fn default_instructions_once_after_retention(
        first: &'static str,
        id: &'static str,
        sent_at_creation: bool,
        expected: &[&str],
    ) {
        let InstructionsFixture {
            _home,
            _live,
            storage,
            store,
            service,
            prompts,
            ..
        } = instructions_fixture(id, sent_at_creation).await;
        let send = |text: &'static str| {
            let service = Arc::clone(&service);
            async move {
                send_text(&service, id, text)
                    .await
                    .expect("the prompt is persisted")
            }
        };

        if first == "/clear" {
            let result = send_text_result(&service, id, first).await;
            assert!(
                matches!(
                    result,
                    Err(SendTurnError::Send(
                        crate::acp::supervisor::SupervisorError::Establishment(
                            crate::acp::establishment::EstablishmentRefusal::Unconfirmed,
                        )
                    ))
                ),
                "{result:?}"
            );
        } else {
            send(first).await;
        }
        assert_eq!(store.first_user_prompt(id).as_deref(), Some(first));
        assert!(storage
            .load()
            .unwrap()
            .iter()
            .any(|i| i.id == id && i.default_instructions_sent));

        // Retention pruning the first prompt, with the next prompt still retained.
        store
            .hold_writer()
            .execute(
                "DELETE FROM acp_events WHERE session_id = ?1 AND discriminant = 'UserPromptSent'",
                [id],
            )
            .unwrap();

        send("two").await;
        service.acp_supervisor.test_flush_worker_commands(id).await;
        assert_eq!(*prompts.lock().unwrap(), expected);

        let on_disk = storage.load().unwrap();
        assert!(on_disk
            .iter()
            .any(|i| i.id == id && i.default_instructions_sent));
        crate::process::worker_registry::delete(id).ok();
    }

    /// A prompt whose journal append fails still reaches the worker raw and
    /// consumes the flag once accepted, so the next prompt is not prefixed.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_consumed_when_the_journal_append_fails() {
        let id = "unjournaled";
        let fx = instructions_fixture(id, false).await;
        fx.store
            .hold_writer()
            .execute_batch(
                "CREATE TRIGGER refuse_prompts BEFORE INSERT ON acp_events
                 BEGIN SELECT RAISE(ABORT, 'journal down'); END",
            )
            .unwrap();
        assert_eq!(send_text(&fx.service, id, "one").await, None);
        assert!(fx
            .service
            .instances
            .read()
            .await
            .iter()
            .any(|i| i.id == id && i.default_instructions_sent));

        fx.store
            .hold_writer()
            .execute_batch("DROP TRIGGER refuse_prompts")
            .unwrap();
        assert!(send_text(&fx.service, id, "two").await.is_some());
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*fx.prompts.lock().unwrap(), ["one", "two"]);
        crate::process::worker_registry::delete(id).ok();
    }

    /// A first prompt journaled before its classified receiver goes away
    /// consumes the claim, so the retry reaches the next worker raw; one
    /// neither journaled nor delivered leaves it for the retry.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_when_the_receiver_goes_after_publish() {
        // (session id, journaled, classified, retry payload)
        let cases = [
            ("receiver-lost", true, true, "one"),
            ("receiver-lost-unjournaled", false, true, "Be terse.\n\none"),
            ("worker-lost-unjournaled", false, false, "Be terse.\n\none"),
        ];
        for (id, journaled, classified, expected) in cases {
            default_instructions_after_the_receiver_goes(id, journaled, classified, expected).await;
        }
    }

    async fn default_instructions_after_the_receiver_goes(
        id: &'static str,
        journaled: bool,
        classified: bool,
        expected: &str,
    ) {
        use std::time::Duration;
        let fx = instructions_fixture(id, false).await;
        if !journaled {
            fx.store
                .hold_writer()
                .execute_batch(
                    "CREATE TRIGGER refuse_prompts BEFORE INSERT ON acp_events
                     BEGIN SELECT RAISE(ABORT, 'journal down'); END",
                )
                .unwrap();
        }
        let published = Arc::new(tokio::sync::Barrier::new(2));
        fx.service
            .acp_supervisor
            .test_gate_prompt_publish(Arc::clone(&published));
        let send = tokio::spawn({
            let service = Arc::clone(&fx.service);
            async move {
                service
                    .send_classified_turn(
                        &SessionCaller::User,
                        id,
                        SendTurnRequest {
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Automatic,
                            text: "one",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            no_revive: false,
                            origin: crate::daemon::PromptOrigin::Unknown,
                            origin_session: None,
                            resume_reservation: None,
                        },
                        classified.then(|| crate::acp::supervisor::Classified {
                            agent: "claude".into(),
                            profile: &crate::acp::agent_profiles::CLAUDE,
                        }),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), published.wait())
            .await
            .unwrap();
        fx.service.acp_supervisor.test_remove_worker(id).await;
        tokio::time::timeout(Duration::from_secs(10), published.wait())
            .await
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), send)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(ref e) if e.published()));
        assert!(fx.prompts.lock().unwrap().is_empty());

        if !journaled {
            fx.store
                .hold_writer()
                .execute_batch("DROP TRIGGER refuse_prompts")
                .unwrap();
        }
        let prompts = fx
            .service
            .acp_supervisor
            .test_insert_worker_prompt_recording(&fx.state.instances.read().await[0])
            .await;
        send_text(&fx.service, id, "one").await;
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*prompts.lock().unwrap(), [expected], "{id}");
        crate::process::worker_registry::delete(id).ok();
    }

    /// A failed claim write is retried by a later prompt, so a restart after
    /// the retry lands does not see the session as fresh.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_claim_persists_after_a_failed_write() {
        let id = "claim-retry";
        let fx = instructions_fixture(id, false).await;
        let failing = fx.storage.fail_writes_for_test();
        send_text(&fx.service, id, "one").await;
        drop(failing);
        assert!(!fx.storage.load().unwrap()[0].default_instructions_sent);

        send_text(&fx.service, id, "two").await;
        let restarted = fx.storage.load().unwrap();
        assert!(restarted[0].default_instructions_sent);
        *fx.service.instances.write().await = restarted;
        send_text(&fx.service, id, "three").await;
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*fx.prompts.lock().unwrap(), ["one", "two", "three"]);
        crate::process::worker_registry::delete(id).ok();
    }

    /// An ordinary disk reload after a failed claim write restores the old
    /// flag in memory; the pending claim still keeps the next prompt raw.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_stay_consumed_across_a_reload_after_a_failed_write() {
        let id = "claim-reload";
        let fx = instructions_fixture(id, false).await;
        let failing = fx.storage.fail_writes_for_test();
        send_text(&fx.service, id, "one").await;
        drop(failing);

        reload_restores_the_unclaimed_flag(&fx).await;

        send_text(&fx.service, id, "two").await;
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*fx.prompts.lock().unwrap(), ["one", "two"]);
        assert!(fx.storage.load().unwrap()[0].default_instructions_sent);
        crate::process::worker_registry::delete(id).ok();
    }

    /// A send dropped while its failed claim write is in flight still leaves
    /// the claim pending, so a reload cannot give the next prompt the
    /// instructions.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_stay_consumed_when_the_send_drops_mid_claim() {
        let id = "claim-cancel";
        let fx = instructions_fixture(id, false).await;
        let failing = fx.storage.fail_writes_for_test();
        let published = Arc::new(tokio::sync::Barrier::new(2));
        fx.service
            .acp_supervisor
            .test_gate_prompt_publish(Arc::clone(&published));
        let send = tokio::spawn({
            let service = Arc::clone(&fx.service);
            async move { send_text(&service, id, "one").await }
        });
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, published.wait())
            .await
            .unwrap();
        let app_dir = crate::session::get_app_dir().unwrap();
        let writes_parked = crate::session::StorageTransition::acquire_exclusive(&app_dir).unwrap();
        tokio::time::timeout(timeout, published.wait())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !fx.service.instances.read().await[0].default_instructions_sent {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the claim reaches its write");
        send.abort();
        assert!(send.await.unwrap_err().is_cancelled());

        drop(writes_parked);
        // The write's transaction holds the reload gate until it finishes.
        drop(fx.service.disk_reload_guard().await);
        drop(failing);
        reload_restores_the_unclaimed_flag(&fx).await;

        send_text(&fx.service, id, "two").await;
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*fx.prompts.lock().unwrap(), ["two"]);
        crate::process::worker_registry::delete(id).ok();
    }

    /// A send dropped while its claim is parked still claims, so the next
    /// prompt stays raw. An unjournaled prompt claims only after the worker
    /// accepted it, so the claim cannot land without a delivery.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_stay_consumed_when_the_send_drops_mid_claim_wait() {
        // (session id, journaled, delivered prompts)
        let cases: [(&str, bool, &[&str]); 2] = [
            ("claim-cancel-early", true, &["two"]),
            ("claim-cancel-unjournaled", false, &["one", "two"]),
        ];
        for (id, journaled, expected) in cases {
            default_instructions_when_the_send_drops(id, journaled, expected).await;
        }
    }

    async fn default_instructions_when_the_send_drops(
        id: &'static str,
        journaled: bool,
        expected: &[&str],
    ) {
        use std::time::Duration;
        let fx = instructions_fixture(id, false).await;
        if !journaled {
            fx.store
                .hold_writer()
                .execute_batch(
                    "CREATE TRIGGER refuse_prompts BEFORE INSERT ON acp_events
                     BEGIN SELECT RAISE(ABORT, 'journal down'); END",
                )
                .unwrap();
        }
        let published = Arc::new(tokio::sync::Barrier::new(2));
        fx.service
            .acp_supervisor
            .test_gate_prompt_publish(Arc::clone(&published));
        let send = tokio::spawn({
            let service = Arc::clone(&fx.service);
            async move { send_text(&service, id, "one").await }
        });
        tokio::time::timeout(Duration::from_secs(10), published.wait())
            .await
            .unwrap();
        // Holding the persist lock parks the claim before its write starts.
        let persist_lock = fx.service.persist_lock(id).await;
        let held = Arc::clone(&persist_lock).lock_owned().await;
        tokio::time::timeout(Duration::from_secs(10), published.wait())
            .await
            .unwrap();
        // The map, `persist_lock` and `held`, plus the parked claim's clone.
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(&persist_lock) < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the claim waits on the persist lock");
        send.abort();
        assert!(send.await.unwrap_err().is_cancelled());

        drop(held);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !fx.storage.load().unwrap()[0].default_instructions_sent {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the claim lands on disk");
        *fx.service.instances.write().await = fx.storage.load().unwrap();

        if !journaled {
            fx.store
                .hold_writer()
                .execute_batch("DROP TRIGGER refuse_prompts")
                .unwrap();
        }
        send_text(&fx.service, id, "two").await;
        fx.service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert_eq!(*fx.prompts.lock().unwrap(), expected, "{id}");
        crate::process::worker_registry::delete(id).ok();
    }

    /// Reloads instances from disk, where the claim write never landed.
    async fn reload_restores_the_unclaimed_flag(fx: &InstructionsFixture) {
        let disk = fx.storage.load().unwrap();
        assert!(!disk[0].default_instructions_sent);
        let metadata = fx.state.canonical_metadata.read().await.clone();
        crate::server::reload::reload_state_instances_from_disk(
            &fx.state,
            disk.into(),
            Vec::new(),
            crate::server::state::StatusSource::DiskOnly,
            fx.state
                .mutation_epoch
                .load(std::sync::atomic::Ordering::SeqCst),
            Ok(metadata),
            Default::default(),
        )
        .await;
        assert!(!fx.service.instances.read().await[0].default_instructions_sent);
    }

    fn plugin_instance(plugin_id: &str, key: &str, payload_hash: &str) -> Instance {
        let mut inst = Instance::new("scheduled", "/tmp/aoe-2897-project");
        inst.created_by_plugin = Some(plugin_id.to_string());
        inst.plugin_create_idempotency = Some(PluginCreateIdempotency {
            key: key.to_string(),
            payload_hash: payload_hash.to_string(),
        });
        inst
    }

    #[test]
    fn initial_prompt_is_never_typed_into_a_shell_or_custom_command() {
        for command in ["bash", "my-wrapper --flag"] {
            let mut inst = Instance::new("t", "/tmp/aoe-shell-prompt");
            inst.command = command.to_string();
            let err = wait_for_terminal_agent(&inst, std::time::Duration::ZERO).unwrap_err();
            assert!(err.to_string().contains("known agent"), "{command}: {err}");
        }
    }

    fn test_spec() -> StructuredSessionSpec {
        StructuredSessionSpec {
            title: Some("nightly".to_string()),
            title_typed: false,
            size: None,
            path: "/tmp/aoe-2897-project".to_string(),
            group: String::new(),
            tool: "claude".to_string(),
            worktree_enabled: false,
            worktree_branch: None,
            create_new_branch: false,
            base_branch: None,
            sandbox: false,
            sandbox_image: None,
            pull_latest_image: false,
            yolo_mode: false,
            extra_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: Vec::new(),
            workspace: false,
            repo_base_branches: Vec::new(),
            scratch: false,
            trust_hooks: None,
            trust_review: None,
            skip_on_create: false,
            custom_instruction: None,
            callback_url: None,
            idempotency_key: None,
            profile: "default".to_string(),
            created_by_plugin: None,
            plugin_create_idempotency: None,
            suggestion: None,
            pending_initial_turn: None,
            parent_session_id: None,
            acp_mode_id: None,
            view: crate::session::View::Structured,
            agent_name: Some("claude".to_string()),
            agent_model: None,
            agent_effort: None,
            import_acp_session_id: None,
            import_binding: None,
            fork_seed: None,
            session_id: None,
            progress: None,
            cli: None,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_creation_cannot_approve_or_skip_untrusted_hooks() -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let project = home.path().join("project");
        let config_dir = project.join(".agent-of-empires");
        std::fs::create_dir_all(&config_dir)?;
        std::fs::write(
            config_dir.join("config.toml"),
            "[hooks]\non_create = [\"false\"]\n",
        )?;
        let storage = crate::session::Storage::new_unwatched("default")?;
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for decision in [Some(false), Some(true)] {
            let mut spec = test_spec();
            spec.path = project.to_string_lossy().into_owned();
            spec.trust_hooks = decision;
            // Invalid Git input prevents launching a real agent if the trust gate regresses.
            spec.worktree_enabled = true;
            spec.worktree_branch = Some("planned".into());
            spec.create_new_branch = true;
            let error = state
                .session_service
                .create_structured_session(spec, Some("cron"), None, None)
                .await
                .err()
                .expect("plugin trust decisions must be refused");
            assert!(
                error.is::<crate::server::api::sessions::HooksNeedTrust>(),
                "{error:#}"
            );
        }
        assert!(storage.load()?.is_empty());
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_creation_cannot_skip_on_create() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app)?;
        crate::tmux::tool_retirement::initialize(&app)?;
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.hooks.on_create = vec!["exit 7".into()];
        })?;
        let storage = crate::session::Storage::new_unwatched("default")?;
        let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
        let state =
            crate::server::test_support::build_test_app_state_with_launcher(Vec::new(), launcher);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut spec = test_spec();
        spec.scratch = true;
        spec.skip_on_create = true;
        let error = state
            .session_service
            .create_structured_session(spec, Some("cron"), None, None)
            .await
            .err()
            .expect("the hook still runs and fails");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<crate::server::api::sessions::CreateHookFailed>()),
            "{error:#}"
        );
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(storage.load()?.is_empty());
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn create_time_prompt_keeps_the_origin_its_surface_passed() -> anyhow::Result<()> {
        use crate::daemon::PromptOrigin;
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app)?;
        crate::tmux::tool_retirement::initialize(&app)?;
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        crate::session::config::update_config(|config| config.systemd.enabled = false)?;
        let _storage = crate::session::Storage::new_unwatched("default")?;
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        for (plugin, origin) in [
            (None, PromptOrigin::Mcp),
            (Some("cron"), PromptOrigin::Plugin),
        ] {
            let mut spec = test_spec();
            spec.scratch = true;
            let (outcome, _) = state
                .session_service
                .create_structured_session(spec, plugin, None, Some(("go", origin)))
                .await?;
            let turn = outcome.instance.pending_initial_turn.expect("pending turn");
            assert_eq!((turn.text.as_str(), turn.origin), ("go", origin));
        }
        Ok(())
    }

    /// Skipping setup skips only on_create: on_launch still runs.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_create_without_setup_still_runs_on_launch() -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app)?;
        crate::tmux::tool_retirement::initialize(&app)?;
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        let launched = home.path().join("on-launch-ran");
        crate::session::config::update_config(|config| {
            config.hooks.on_create = vec!["exit 3".into()];
            config.hooks.on_launch = vec![format!("touch '{}'", launched.display())];
        })?;
        let storage = crate::session::Storage::new_unwatched("default")?;
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut spec = test_spec();
        spec.scratch = true;
        spec.view = crate::session::View::Terminal;
        spec.skip_on_create = true;
        let created =
            crate::server::session_spawn::spawn_structured_session(&state.session_service, spec)
                .await;
        // Kills the launched pane before `home` drops, even on a failed assertion; otherwise its
        // tmux server outlives the test process.
        let _sessions: Vec<_> = storage
            .load()
            .unwrap_or_default()
            .iter()
            .filter_map(|row| row.tmux_session().ok())
            .map(|session| crate::tmux::test_helpers::TmuxTestSession::from_name(session.name()))
            .collect();
        assert!(
            launched.exists(),
            "on_launch did not run: {:?}",
            created.err()
        );
        assert!(storage.load()?.iter().any(|row| row.created_without_setup));
        Ok(())
    }

    #[test]
    fn idempotent_match_survives_triage_but_not_removal() {
        let mut archived = plugin_instance("cron", "k", "h");
        archived.archived_at = Some(crate::time::Timestamp::now());
        let mut trashed = plugin_instance("cron", "k2", "h");
        trashed.trashed_at = Some(crate::time::Timestamp::now());
        let instances = vec![archived, trashed];

        assert!(matches!(
            find_idempotent_match(&instances, "cron", "k", "h"),
            IdempotentMatch::Same(_)
        ));
        assert!(matches!(
            find_idempotent_match(&instances, "cron", "k2", "h"),
            IdempotentMatch::Same(_)
        ));
        // Hard delete: the record is gone from the list, the key is free.
        assert!(matches!(
            find_idempotent_match(&[], "cron", "k", "h"),
            IdempotentMatch::None
        ));
    }

    #[tokio::test]
    async fn create_probe_waits_for_finalization_and_rejects_an_orphan() {
        let _home = crate::session::test_support::isolate_app_dir();
        let spec = test_spec();
        let hash = spec_payload_hash(&spec);
        let mut prior = plugin_instance("cron", "job-1", &hash);
        prior.status = crate::session::Status::Creating;
        let id = prior.id.clone();
        let service = crate::server::test_support::build_test_app_state(vec![prior])
            .session_service
            .clone();
        let error = service
            .probe_plugin_create_idempotency(&spec, "cron", "job-1")
            .await
            .err()
            .expect("orphaned creation must not replay");
        assert!(error.is::<CreationUnfinalized>());
        let scope = ("cron".to_owned(), "job-1".to_owned());
        assert!(matches!(
            service.try_claim_in_flight(&scope, &hash),
            ClaimOutcome::Claimed
        ));
        let owner = InFlightGuard {
            service: service.clone(),
            scope,
        };
        let probe = service.probe_plugin_create_idempotency(&spec, "cron", "job-1");
        tokio::pin!(probe);
        assert!(futures_util::poll!(probe.as_mut()).is_pending());
        let mut changed = test_spec();
        changed.title = Some("different".into());
        let conflict = service
            .probe_plugin_create_idempotency(&changed, "cron", "job-1")
            .await
            .err()
            .expect("conflicting payload must not wait for hooks");
        assert!(conflict.is::<IdempotencyConflict>());
        service.instances.write().await[0].status = crate::session::Status::Starting;
        drop(owner);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), probe)
            .await
            .expect("finalized creation must release its waiter")
            .unwrap();
        let CreateIdempotencyProbe::Replay(instance) = outcome else {
            panic!("must replay finalized result")
        };
        assert_eq!(instance.id, id);
    }

    #[tokio::test]
    async fn probe_resolves_replay_conflict_and_new() {
        // Seed a prior create whose stored hash matches `test_spec()`; the probe
        // must resolve replay/conflict from the persisted list alone, so a
        // caller can skip admission (rate/concurrency) for an idempotent retry.
        let spec = test_spec();
        let hash = spec_payload_hash(&spec);
        let mut prior = plugin_instance("cron", "job-1", &hash);
        prior.id = "sess-prior".to_string();
        let service = crate::server::test_support::build_test_app_state(vec![prior])
            .session_service
            .clone();

        // Same plugin, key, and payload: replay the existing session.
        match service
            .probe_plugin_create_idempotency(&spec, "cron", "job-1")
            .await
        {
            Ok(CreateIdempotencyProbe::Replay(inst)) => assert_eq!(inst.id, "sess-prior"),
            _ => panic!("expected replay"),
        }

        // Same plugin and key, different payload: conflict.
        let mut other = test_spec();
        other.title = Some("different".to_string());
        assert!(service
            .probe_plugin_create_idempotency(&other, "cron", "job-1")
            .await
            .is_err());

        // Unknown key: a genuinely new create.
        assert!(matches!(
            service
                .probe_plugin_create_idempotency(&spec, "cron", "job-2")
                .await,
            Ok(CreateIdempotencyProbe::New)
        ));

        // Another plugin's session with the same key: new (never cross-plugin).
        assert!(matches!(
            service
                .probe_plugin_create_idempotency(&spec, "other-plugin", "job-1")
                .await,
            Ok(CreateIdempotencyProbe::New)
        ));

        let spec = test_spec();
        let a = spec_payload_hash(&spec);
        let b = spec_payload_hash(&test_spec());
        assert_eq!(a, b, "same spec must hash identically across calls");

        let mut changed = test_spec();
        changed.path = "/tmp/aoe-2897-other".to_string();
        assert_ne!(
            a,
            spec_payload_hash(&changed),
            "a semantic field change must change the hash"
        );

        let mut with_turn = test_spec();
        with_turn.pending_initial_turn = Some((
            "run the nightly task".to_string(),
            crate::daemon::PromptOrigin::Unknown,
        ));
        assert_ne!(
            a,
            spec_payload_hash(&with_turn),
            "the initial turn is part of the request identity"
        );

        let mut pulling = test_spec();
        pulling.pull_latest_image = true;
        assert_ne!(
            a,
            spec_payload_hash(&pulling),
            "a pull is part of the request identity"
        );

        // Adjacent-field concatenation must not collide.
        let mut shifted_a = test_spec();
        shifted_a.extra_args = "ab".to_string();
        shifted_a.command_override = "c".to_string();
        let mut shifted_b = test_spec();
        shifted_b.extra_args = "a".to_string();
        shifted_b.command_override = "bc".to_string();
        assert_ne!(spec_payload_hash(&shifted_a), spec_payload_hash(&shifted_b));
        let mut imported = test_spec();
        imported.import_acp_session_id = Some("opaque-session-id".into());
        let mut binding = crate::session::ConversationBinding::unknown("opaque-session-id");
        binding.provenance = crate::session::ConversationProvenance::Imported;
        binding.execution = Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec!["/store/a".into()],
            configuration: Vec::new(),
            cwd: "/project".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        });
        imported.import_binding = Some(binding);
        let original = spec_payload_hash(&imported);
        let execution = imported
            .import_binding
            .as_mut()
            .unwrap()
            .execution
            .as_mut()
            .unwrap();
        execution.stores[0] = "/store/b".into();
        assert_ne!(
            original,
            spec_payload_hash(&imported),
            "a different store cannot replay an imported identity"
        );
        let changed_store = spec_payload_hash(&imported);
        imported
            .import_binding
            .as_mut()
            .unwrap()
            .execution
            .as_mut()
            .unwrap()
            .cwd = "/other/project".into();
        assert_ne!(
            changed_store,
            spec_payload_hash(&imported),
            "a changed import cwd must change request identity"
        );
    }

    #[tokio::test]
    async fn send_turn_enforces_plugin_ownership_before_any_side_effect() {
        let mut user_session = Instance::new("user-owned", "/tmp/aoe-2897-project");
        user_session.id = "sess-user".to_string();
        let mut cron_session = Instance::new("cron-owned", "/tmp/aoe-2897-project");
        cron_session.id = "sess-cron".to_string();
        cron_session.created_by_plugin = Some("cron".to_string());
        let service =
            crate::server::test_support::build_test_app_state(vec![user_session, cron_session])
                .session_service
                .clone();

        let cron = SessionCaller::Plugin {
            plugin_id: "cron".to_string(),
        };
        let other = SessionCaller::Plugin {
            plugin_id: "other-plugin".to_string(),
        };

        // A plugin cannot deliver to a user-created session, another
        // plugin's session, or a missing session.
        assert!(matches!(
            service
                .send_turn(
                    &cron,
                    "sess-user",
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Err(SendTurnError::NotOwner)
        ));
        assert!(matches!(
            service
                .send_turn(
                    &other,
                    "sess-cron",
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Err(SendTurnError::NotOwner)
        ));
        assert!(matches!(
            service
                .send_turn(
                    &cron,
                    "sess-gone",
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Err(SendTurnError::SessionNotFound)
        ));

        // The owner passes the gate; these terminal-view test sessions fail at a LATER
        // stage (resume snapshot or worker capacity, both environment dependent), proving
        // the denials above came from the ownership check specifically.
        assert!(!matches!(
            service
                .send_turn(
                    &cron,
                    "sess-cron",
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Ok(_) | Err(SendTurnError::NotOwner)
        ));
        assert!(!matches!(
            service
                .send_turn(
                    &SessionCaller::User,
                    "sess-user",
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Ok(_) | Err(SendTurnError::NotOwner)
        ));
    }

    #[tokio::test]
    async fn drain_is_a_noop_without_a_pending_turn_and_releases_its_claim() {
        let mut inst = Instance::new("no-pending", "/tmp/aoe-2897-project");
        inst.id = "sess-drain".to_string();
        inst.view = crate::session::View::Structured;
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        // No pending turn.
        service.drain_pending_initial_turn("sess-drain").await;
        service.drain_pending_initial_turn("sess-missing").await;
        assert!(
            service
                .pending_drains
                .lock()
                .expect("pending_drains mutex poisoned")
                .is_empty(),
            "drain must release its claim on the no-op paths"
        );
    }
    /// A failed or consumed turn is not deliverable by either view's drain, so a
    /// terminal-to-structured switch cannot replay it.
    #[tokio::test]
    async fn a_failed_or_consumed_turn_is_not_deliverable_after_a_view_switch() {
        let mut inst = Instance::new("switched", "/tmp/aoe-switch-project");
        inst.id = "sess-switch".to_string();
        inst.view = crate::session::View::Structured;
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();
        let turn = |text: &str, error: Option<&str>| crate::session::PendingInitialTurn {
            text: text.to_string(),
            attachments: Vec::new(),
            synthesized: false,
            error: error.map(str::to_string),
            error_code: None,
            id: String::new(),
            origin: crate::daemon::PromptOrigin::Unknown,
        };

        assert!(service.turn_is_deliverable("sess-switch", &turn("fresh", None)));
        assert!(!service.turn_is_deliverable("sess-switch", &turn("failed", Some("not running"))));

        service
            .unpersisted_clears
            .lock()
            .unwrap()
            .insert(("sess-switch".to_string(), turn("typed", None).key()));
        assert!(!service.turn_is_deliverable("sess-switch", &turn("typed", None)));
        assert!(service.turn_is_deliverable("sess-switch", &turn("other", None)));
        assert!(service.turn_is_deliverable("sess-other", &turn("typed", None)));

        // A later turn with the same text has its own identity.
        let mut later = turn("typed", None);
        later.id = crate::session::PendingInitialTurn::fresh_id();
        let mut failed = turn("typed", None);
        failed.id = "consumed".into();
        service
            .unpersisted_clears
            .lock()
            .unwrap()
            .insert(("sess-switch".to_string(), failed.key()));
        assert!(!service.turn_is_deliverable("sess-switch", &failed));
        assert!(service.turn_is_deliverable("sess-switch", &later));
    }

    /// Declare `bridge` as a custom ACP agent that resets with `alias`.
    fn declare_custom_reset(alias: &str) {
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            format!(
                "[session.agent_acp_cmd]\nbridge = \"bridge acp\"\n\n\
                 [session.agent_clear_alias]\nbridge = \"{alias}\"\n"
            ),
        )
        .unwrap();
    }

    fn structured_idle_row(id: &str, tool: &str) -> Instance {
        let mut row = Instance::new(id, &format!("/tmp/aoe-{id}"));
        row.id = id.into();
        row.tool = tool.into();
        row.view = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        row
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_custom_reset_is_classified_by_the_agent_the_session_runs() {
        let _home = crate::session::test_support::isolate_app_dir();
        declare_custom_reset("/new");
        // Stored as Claude, running the custom bridge: the worker decides.
        let rows = vec![
            structured_idle_row("runs-bridge", "claude"),
            structured_idle_row("next-bridge", "bridge"),
            {
                let mut row = structured_idle_row("explicit-bridge", "claude");
                row.agent_name = Some("bridge".into());
                row
            },
            structured_idle_row("runs-claude", "claude"),
            structured_idle_row("dead-bridge", "claude"),
        ];
        let service = crate::server::test_support::build_test_app_state(rows)
            .session_service
            .clone();
        let _live = save_agent_record("runs-bridge", "bridge", true);
        // An unclean death leaves the record behind; the next spawn picks Claude.
        save_agent_record("dead-bridge", "bridge", false);
        // (session, text, solo)
        let cases = [
            ("runs-bridge", "/new", true),
            ("runs-bridge", "/clear", false),
            ("runs-bridge", "/compact", false),
            // No worker: the agent the next spawn picks.
            ("next-bridge", "/new", true),
            ("explicit-bridge", "/new", true),
            ("explicit-bridge", "/clear", false),
            ("runs-claude", "/clear", true),
            ("runs-claude", "/new", false),
            ("dead-bridge", "/clear", true),
            ("dead-bridge", "/new", false),
        ];
        for (id, text, solo) in cases {
            assert_eq!(service.is_solo_command(id, text).await, solo, "{id} {text}");
        }
        assert!(service.agent_profile("missing", None).await.is_none());
        for id in ["runs-bridge", "dead-bridge"] {
            crate::process::worker_registry::delete(id).ok();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_queue_drain_keeps_a_custom_reset_as_its_own_turn() {
        use crate::acp::supervisor::test_support::managed::with_managed;

        with_managed(|scope| {
            Box::pin(async move {
                declare_custom_reset("/new");
                let dir = scope.tempdir();
                let mut generation = 0;
                let (config, native) = scope.native_peer(
                    dir.path().into(),
                    "bridge",
                    "claude",
                    move |request| {
                        let id = request.get("id")?;
                        let result = match request["method"].as_str().unwrap() {
                            "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                            "session/new" => {
                                generation += 1;
                                serde_json::json!({"sessionId":format!("queue-reset-{generation}")})
                            }
                            "session/prompt" => {
                                assert_eq!(request["params"]["prompt"][0]["text"], "first");
                                serde_json::json!({"stopReason":"end_turn"})
                            }
                            other => panic!("unexpected ACP request: {other}"),
                        };
                        Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                    },
                );
                let mut client = scope.spawn(config, "queue-reset").await.unwrap();
                client.ready().await;
                let state = client.app_state();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let service = &state.session_service;
                let id = client.id.clone();
                for (n, text) in ["first", "/new", "after"].into_iter().enumerate() {
                    service
                        .enqueue_prompt(&id, format!("q{n}"), text.into(), Vec::new(), None, QueueSender::default())
                        .await
                        .unwrap();
                }
                let remaining = || async {
                    service.queued_prompts_snapshot(&id).await.into_iter().map(|row| row.text).collect::<Vec<_>>()
                };
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(remaining().await, ["/new", "after"]);
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !matches!(client.next_event().await.expect("prompt completion"), crate::acp::Event::Stopped { reason } if reason == "prompt_complete") {}
                }).await.unwrap();
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(remaining().await, ["after"]);
                assert_eq!(native.requests(), ["initialize", "session/new", "session/prompt", "session/new"]);
            })
        })
        .await;
    }

    /// Publication uses the profile the drain cut the batch with, not a fresh configuration
    /// read, so a settings change during delivery cannot turn a cut row into a reset.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_carried_classification_decides_the_published_turn() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::server::test_support::managed_control_session_as;

        with_managed(|scope| {
            Box::pin(async move {
                declare_custom_reset("/clear");
                let mut live = managed_control_session_as(
                    scope, "carried", "bridge", "claude", None, false, None,
                )
                .await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                let cut_with = service.agent_profile(&id, None).await.unwrap();
                assert!(!cut_with.profile.is_clear_command("/new"));
                declare_custom_reset("/new");
                assert!(service
                    .agent_profile(&id, None)
                    .await
                    .unwrap()
                    .profile
                    .is_clear_command("/new"));
                service
                    .send_classified_turn(
                        &SessionCaller::User,
                        &id,
                        SendTurnRequest {
                            resume_reservation: None,
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Automatic,
                            text: "/new",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            origin_session: None,
                            no_revive: true,
                            origin: crate::daemon::PromptOrigin::Unknown,
                        },
                        Some(cut_with),
                    )
                    .await
                    .unwrap_or_else(|error| panic!("{error}"));
                let request = live.next_prompt().await;
                assert_eq!(request["params"]["prompt"][0]["text"], "/new");
                live.finish_prompt(&request, None).await;
            })
        })
        .await;
    }

    /// The drain cuts a batch while the worker is still starting. When the worker that becomes
    /// ready runs another agent, the batch is withheld and both rows stay queued; the next pass
    /// cuts them for the agent that runs.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_batch_cut_before_readiness_is_recut_for_the_agent_that_starts() {
        use crate::acp::supervisor::test_support::{managed::with_managed, spawn_request};
        use crate::acp::supervisor::ResumeKind;
        use crate::process::worker_registry::ResumeAuthority;
        use std::time::Duration;

        with_managed(|scope| Box::pin(async move {
        declare_custom_reset("/new");
        let original = crate::server::test_support::managed_control_session_as(
            scope, "starts-as-claude", "bridge", "claude", None, false, None,
        ).await;
        let id = original.id().to_owned();
        let state = original.state.clone();
        let service = state.session_service.clone();
        original.client.retire_connection().await.unwrap();
        let row = crate::session::Storage::open_reference("test").unwrap()
            .load_instances_complete().unwrap().into_iter().find(|row| row.id == id).unwrap();
        let sid = original.sid.clone();
        let (config, peer) = scope.native_peer(row.project_path.clone().into(), "claude", "claude", move |request| {
            let result = match request["method"].as_str().unwrap() {
                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                "session/load" => {
                    assert_eq!(request["params"]["sessionId"], sid);
                    serde_json::json!({})
                }
                "session/new" => serde_json::json!({"sessionId":"recut-fresh"}),
                other => panic!("unexpected ACP method: {other}"),
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        });
        let events = scope.bind_external_launch(&id, config);
        assert_eq!(service.agent_profile(&id, None).await.unwrap().agent, "bridge");
        for (n, text) in ["/clear", "after"].iter().enumerate() {
            service
                .enqueue_prompt(
                    &id,
                    format!("q{n}"),
                    text.to_string(),
                    Vec::new(),
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
        }
        let starting = service.acp_supervisor.begin_resume(&id, ResumeKind::Spawn, ResumeAuthority::Automatic).await.unwrap().unwrap();
        let mut waits = service.acp_supervisor.watch_worker_waits();
        let drain = tokio::spawn({
            let service = Arc::clone(&service);
            let id = id.clone();
            async move { service.drain_queued_prompts_once(&id).await }
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), waits.recv())
                .await
                .expect("the drain waits for the starting worker")
                .unwrap(),
            id
        );
        let mut request = spawn_request(&id);
        request.agent = "claude".into();
        request.tool = "claude".into();
        request.cwd = row.project_path.into();
        request.source_profile = Some("test".into());
        request.expected_lifecycle_generation = row.lifecycle_generation;
        request.stored_acp_session_id = Some(original.sid);
        request.prior_conversation = true;
        Box::pin(service.acp_supervisor.spawn_inner(request, starting)).await.unwrap();
        let replacement = scope.observe_external_resume(id.clone(), events).await;
        replacement.ready().await;
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("the drain finishes once the worker is ready")
            .unwrap();
        assert_eq!(peer.requests(), ["initialize", "session/load"]);
        let queued = || async {
            service.queued_prompts_snapshot(&id).await.into_iter().map(|row| row.text).collect::<Vec<_>>()
        };
        assert_eq!(queued().await, ["/clear", "after"]);
        assert!(!service.fold_control_state(&id).await.unwrap().turn_active);
        service.drain_queued_prompts_once(&id).await;
        assert_eq!(peer.requests(), ["initialize", "session/load", "session/new"]);
        assert_eq!(queued().await, ["after"]);
        })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lost_ready_receiver_preserves_the_batch_for_a_replacement() {
        use crate::acp::supervisor::test_support::{
            managed::with_managed, spawn_request, AgentKeyGate,
        };
        use crate::acp::supervisor::ResumeKind;
        use crate::process::worker_registry::ResumeAuthority;
        use std::time::Duration;

        for replacement_point in 0..3 {
            with_managed(|scope| Box::pin(async move {
            let after_publication = replacement_point == 2;
            declare_custom_reset("/new");
            let original = crate::server::test_support::managed_control_session_as(
                scope, "lost-ready-receiver", "bridge", "claude", None, false, None,
            ).await;
            let id = original.id().to_owned();
            let state = original.state.clone();
            let service = state.session_service.clone();
            original.client.retire_connection().await.unwrap();
            let selected = original.sid;
            let row = crate::session::Storage::open_reference("test").unwrap()
                .load_instances_complete().unwrap().into_iter().find(|row| row.id == id).unwrap();
            let request_for = |agent: &str| {
                let mut request = spawn_request(&id);
                request.agent = agent.into();
                request.tool = "claude".into();
                request.cwd = row.project_path.clone().into();
                request.source_profile = Some("test".into());
                request.expected_lifecycle_generation = row.lifecycle_generation;
                request.stored_acp_session_id = Some(selected.clone());
                request.prior_conversation = true;
                request
            };
            let handle = |sid: String| move |request: &serde_json::Value| {
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                    "session/load" => {
                        assert_eq!(request["params"]["sessionId"], sid);
                        serde_json::json!({})
                    }
                    "session/new" => serde_json::json!({"sessionId":"replacement-fresh"}),
                    other => panic!("unexpected ACP method: {other}"),
                };
                Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            };
            let (config, bridge_peer) = scope.native_peer(
                row.project_path.clone().into(), "bridge", "claude", handle(selected.clone())
            );
            let events = scope.bind_external_launch(&id, config);
            for (n, text) in ["/clear", "after"].iter().enumerate() {
                service
                    .enqueue_prompt(
                        &id,
                        format!("q{n}"),
                        text.to_string(),
                        Vec::new(),
                        None,
                        QueueSender::default(),
                    )
                    .await
                    .unwrap();
            }
            let starting = service.acp_supervisor.begin_resume(&id, ResumeKind::Spawn, ResumeAuthority::Automatic).await.unwrap().unwrap();
            let mut waits = service.acp_supervisor.watch_worker_waits();
            let drain = tokio::spawn({
                let service = Arc::clone(&service);
                let id = id.clone();
                async move { service.drain_queued_prompts_once(&id).await }
            });
            assert_eq!(tokio::time::timeout(Duration::from_secs(10), waits.recv()).await.unwrap().unwrap(), id);
            let before_read = Arc::new(tokio::sync::Barrier::new(2));
            let after_read = Arc::new(tokio::sync::Barrier::new(2));
            if after_publication {
                service
                    .acp_supervisor
                    .test_gate_prompt_publish(Arc::clone(&before_read));
            } else {
                service.acp_supervisor.test_gate_agent_key(AgentKeyGate {
                    before_read: Arc::clone(&before_read),
                    after_read: Arc::clone(&after_read),
                });
            }
            Box::pin(service.acp_supervisor.spawn_inner(request_for("bridge"), starting)).await.unwrap();
            let bridge = scope.observe_external_resume(id.clone(), events).await;
            bridge.ready().await;
            tokio::time::timeout(Duration::from_secs(10), before_read.wait())
                .await
                .unwrap();
            if replacement_point == 0 {
                bridge.retire_connection().await.unwrap();
            }
            if !after_publication {
                tokio::time::timeout(Duration::from_secs(10), before_read.wait())
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), after_read.wait())
                    .await
                    .unwrap();
            }

            if replacement_point != 0 {
                bridge.retire_connection().await.unwrap();
            }
            assert_eq!(bridge_peer.requests(), ["initialize", "session/load"]);
            let (config, claude_peer) = scope.native_peer(
                row.project_path.clone().into(), "claude", "claude", handle(selected.clone())
            );
            let events = scope.bind_external_launch(&id, config);
            let launch = async {
                let reservation = service.acp_supervisor.begin_resume(&id, ResumeKind::Spawn, ResumeAuthority::Automatic).await.unwrap().unwrap();
                Box::pin(service.acp_supervisor.spawn_inner(request_for("claude"), reservation)).await.unwrap();
            };
            tokio::pin!(launch);
            if !after_publication {
                launch.as_mut().await;
            }
            let release = if after_publication {
                &before_read
            } else {
                &after_read
            };
            tokio::time::timeout(Duration::from_secs(10), release.wait())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), drain)
                .await
                .unwrap()
                .unwrap();
            assert!(!service.fold_control_state(&id).await.unwrap().turn_active);
            let queued = || async {
                service.queued_prompts_snapshot(&id).await.into_iter().map(|row| row.text).collect::<Vec<_>>()
            };
            assert_eq!(queued().await, ["/clear", "after"]);
            if after_publication {
                launch.await;
            }
            let replacement = scope.observe_external_resume(id.clone(), events).await;
            replacement.ready().await;
            assert_eq!(claude_peer.requests(), ["initialize", "session/load"]);
            service.drain_queued_prompts_once(&id).await;
            assert_eq!(claude_peer.requests(), ["initialize", "session/load", "session/new"]);
            assert_eq!(queued().await, ["after"]);
            })).await;
        }
    }

    /// A forwarded clear publishes `SessionCleared` after its prompt, so a delivery failure
    /// after publication must still close the turn it opened.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_forwarded_clear_that_fails_after_publication_closes_its_turn() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        use std::time::Duration;

        with_managed(|scope| {
            Box::pin(async move {
                let live =
                    managed_control_session(scope, "forwarded-clear", "opencode", None).await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                let before = live.native.requests();
                let published = Arc::new(tokio::sync::Barrier::new(2));
                service
                    .acp_supervisor
                    .test_gate_prompt_publish(Arc::clone(&published));
                let send = tokio::spawn({
                    let service = Arc::clone(&service);
                    let id = id.clone();
                    async move {
                        service
                            .send_classified_turn(
                                &SessionCaller::User,
                                &id,
                                SendTurnRequest {
                                    resume_reservation: None,
                                    resume_authority:
                                        crate::process::worker_registry::ResumeAuthority::Automatic,
                                    text: "/new",
                                    attachments: &[],
                                    woke_idle_dormant: false,
                                    prompt_ids: Vec::new(),
                                    synthesized: false,
                                    origin_session: None,
                                    no_revive: false,
                                    origin: crate::daemon::PromptOrigin::Unknown,
                                },
                                Some(crate::acp::supervisor::Classified {
                                    agent: "opencode".into(),
                                    profile: crate::acp::agent_profiles::resolve("opencode"),
                                }),
                            )
                            .await
                    }
                });
                tokio::time::timeout(Duration::from_secs(10), published.wait())
                    .await
                    .unwrap();
                let _pause = live.client.pause_drain().await;
                live.native.close_stdout().await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while service
                        .prompt_native_unavailability(&id)
                        .await
                        .unwrap()
                        .is_none()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("physical EOF before forwarding");
                tokio::time::timeout(Duration::from_secs(10), published.wait())
                    .await
                    .unwrap();
                let outcome = tokio::time::timeout(Duration::from_secs(10), send)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(outcome, Err(ref e) if e.published()));
                assert_eq!(live.native.requests(), before);
                assert!(!service.fold_control_state(&id).await.unwrap().turn_active);
            })
        })
        .await;
    }

    /// A legacy runner record selects Claude's command aliases, but grants no input authority.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_worker_without_an_agent_key_classifies_as_claude() {
        let _home = crate::session::test_support::isolate_app_dir();
        declare_custom_reset("/new");
        let id = "unkeyed-runner";
        let service = crate::server::test_support::build_test_app_state(vec![structured_idle_row(
            id, "bridge",
        )])
        .session_service
        .clone();
        assert!(service
            .agent_profile(id, Some("/new"))
            .await
            .unwrap()
            .profile
            .is_clear_command("/new"));
        let recorded = service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = save_agent_record(id, "", true);
        let classified = service.agent_profile(id, Some("/new")).await.unwrap();
        assert_eq!(classified.agent, "claude");
        assert!(!classified.profile.is_clear_command("/new"));
        service
            .enqueue_prompt(
                id,
                "q0".into(),
                "hello".into(),
                Vec::new(),
                None,
                QueueSender::default(),
            )
            .await
            .unwrap();
        service.drain_queued_prompts_once(id).await;
        service.acp_supervisor.test_flush_worker_commands(id).await;
        assert!(recorded.lock().unwrap().is_empty());
        let queued = service.queued_prompts_snapshot(id).await;
        assert_eq!(queued[0].text, "hello");
        crate::process::worker_registry::delete(id).ok();
    }

    /// A batch cut for one agent is withheld from a worker a resume started as another, so the
    /// drain leaves its rows queued and cuts them again for the agent that now runs.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_turn_cut_for_one_agent_is_withheld_from_a_worker_running_another() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::server::test_support::managed_control_session;

        with_managed(|scope| {
            Box::pin(async move {
                let live =
                    managed_control_session(scope, "resumed-as-claude", "claude", None).await;
                let id = live.id();
                let service = &live.state.session_service;
                let before = live.native.requests();
                let cut_for_bridge = crate::acp::supervisor::Classified {
                    agent: "bridge".into(),
                    profile: crate::acp::agent_profiles::alias_profile("/new").unwrap(),
                };
                let outcome = service
                    .send_classified_turn(
                        &SessionCaller::User,
                        id,
                        SendTurnRequest {
                            resume_reservation: None,
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Automatic,
                            text: "/clear\n\nafter",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            origin_session: None,
                            no_revive: true,
                            origin: crate::daemon::PromptOrigin::Unknown,
                        },
                        Some(cut_for_bridge),
                    )
                    .await;
                assert!(matches!(outcome, Err(SendTurnError::AgentChanged)));
                assert_eq!(live.native.requests(), before);
                assert!(!service.fold_control_state(id).await.unwrap().turn_active);
            })
        })
        .await;
    }

    /// A drain records the origin each stored row or pending turn carries, and a queue batch
    /// stops where the origin changes.
    #[tokio::test]
    #[serial_test::serial]
    async fn drains_record_the_stored_origin() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::daemon::PromptOrigin;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| {
            Box::pin(async move {
                let stored_origin = |service: &Arc<SessionService>, id: &str, expected: &str| {
                    service
                        .acp_event_store
                        .replay_from(id, 0)
                        .unwrap()
                        .into_iter()
                        .find_map(|stored| match stored.event.as_ref() {
                            crate::acp::Event::UserPromptSent { text, origin, .. }
                                if text == expected =>
                            {
                                Some(*origin)
                            }
                            _ => None,
                        })
                };
                let rows = [
                    ("dashboard", PromptOrigin::Dashboard, PromptOrigin::Cli),
                    ("cli", PromptOrigin::Cli, PromptOrigin::Unknown),
                ];
                for (case, origin, next) in rows {
                    let mut live = managed_control_session(scope, case, "claude", None).await;
                    let id = live.id().to_owned();
                    let service = live.state.session_service.clone();
                    for (prompt_id, text, origin) in [("a", "first", origin), ("b", "second", next)]
                    {
                        service
                            .enqueue_prompt(
                                &id,
                                prompt_id.into(),
                                text.into(),
                                vec![],
                                None,
                                QueueSender {
                                    plugin: None,
                                    session: None,
                                    origin,
                                },
                            )
                            .await
                            .unwrap();
                    }
                    let submission = service.prompt_submission_for_session(&id).await.unwrap();
                    assert!(
                        service
                            .drain_queued_prompts_with_submission(&id, &submission, None)
                            .await,
                        "{case}: the ready worker must accept the queued turn"
                    );
                    drop(submission);
                    let request = live.next_prompt().await;
                    assert_eq!(request["params"]["prompt"][0]["text"], "first");
                    assert_eq!(
                        stored_origin(&service, &id, "first"),
                        Some(origin),
                        "{case}"
                    );
                    let left = service.queued_prompts_snapshot(&id).await;
                    assert_eq!(left.len(), 1, "{case}: the other origin stays queued");
                    assert_eq!(left[0].origin, next, "{case}");
                    live.finish_prompt(&request, None).await;
                }

                let mut live =
                    managed_control_session(scope, "origin-pending", "claude", None).await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                let baseline = live.start_prompt("establish an idle turn").await;
                live.finish_prompt(&baseline, None).await;
                service
                    .set_pending_initial_turn(&id, "wake up".into(), vec![], PromptOrigin::Aoe)
                    .await;
                let submission = service.prompt_submission_for_session(&id).await.unwrap();
                assert!(
                    service
                        .drain_pending_initial_turn_with_submission(&id, &submission, None)
                        .await
                );
                drop(submission);
                let request = live.next_prompt().await;
                assert_eq!(request["params"]["prompt"][0]["text"], "wake up");
                assert_eq!(
                    stored_origin(&service, &id, "wake up"),
                    Some(PromptOrigin::Aoe)
                );
                live.finish_prompt(&request, None).await;
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_running_worker_keeps_queued_prompts_instead_of_delivering_them() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "stopped-queue";
        let mut row = Instance::new("stopped", "/tmp/aoe-stopped-queue");
        row.id = id.into();
        row.view = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        let service = crate::server::test_support::build_test_app_state(vec![row])
            .session_service
            .clone();
        let commands = service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let record = crate::process::worker_registry::WorkerRecord::new(
            id.into(),
            std::process::id(),
            crate::process::worker_registry::socket_path_for(id).unwrap(),
            "agent".into(),
            "agent".into(),
            "/tmp".into(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
        );
        crate::process::worker_registry::save(&record).unwrap();
        crate::process::worker_registry::request_stop(&record).unwrap();
        let queued = service
            .enqueue_prompt(
                id,
                "pending".into(),
                "keep this turn queued".into(),
                Vec::new(),
                None,
                QueueSender::default(),
            )
            .await
            .unwrap();
        assert!(service.acp_supervisor.is_running(id).await);
        service.drain_queued_prompts_once(id).await;
        let retained = service.queued_prompts_snapshot(id).await;
        assert_eq!(
            retained
                .iter()
                .map(|row| (&row.id, &row.text))
                .collect::<Vec<_>>(),
            vec![(&queued.id, &queued.text)]
        );
        assert!(commands.lock().unwrap().is_empty());
    }
    /// The drain must not deliver into a turn prompt dispatch parked the
    /// prompt behind.
    ///
    /// `Instance.status` is applied by `acp_event_listener`, one serial task
    /// behind every session's event stream, while dispatch reads the fold
    /// `ChannelSink::publish_persisted` updates as it records. Whenever the
    /// listener is behind, a session with a live turn still reads `Idle`, and
    /// the pre-fix drain took that as "the turn ended" and sent the queued
    /// prompt as a second concurrent turn.
    ///
    /// Both rows below are undeliverable husks (empty text, no buffered
    /// bytes), because retiring a husk is the drain's only externally visible
    /// effect in a test with no live worker: the idle session's row is retired,
    /// the mid-turn session's row survives untouched.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_prompt_is_not_drained_into_a_turn_status_has_not_caught_up_with() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::supervisor::test_support::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "queue-lagging-mirror",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let request = live.start_prompt("go").await;
                let service = live.state.session_service.clone();
                assert_eq!(
                    live.state
                        .acp_event_store
                        .has_in_flight_main_turn(&id)
                        .unwrap(),
                    Known(true)
                );
                assert_eq!(
                    live.state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .status,
                    crate::session::Status::Idle
                );
                service
                    .enqueue_prompt(
                        &id,
                        "husk".into(),
                        String::new(),
                        vec![crate::daemon::PromptAttachmentRef {
                            id: "missing-att".into(),
                            kind: crate::daemon::PromptAttachmentKind::Image,
                            mime_type: "image/png".into(),
                            name: Some("shot.png".into()),
                            size: 9,
                        }],
                        None,
                        QueueSender::default(),
                    )
                    .await
                    .unwrap();
                let requests = live.native.requests();
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(service.queued_prompts_snapshot(&id).await.len(), 1);
                assert_eq!(live.native.requests(), requests);
                live.finish_prompt(&request, None).await;
                assert_eq!(
                    live.state
                        .acp_event_store
                        .has_in_flight_main_turn(&id)
                        .unwrap(),
                    Known(false)
                );
                service.drain_queued_prompts_once(&id).await;
                assert!(service.queued_prompts_snapshot(&id).await.is_empty());
                assert_eq!(live.native.requests(), requests);
            })
        })
        .await;
    }

    /// #3621: the queue drain must leave `instance_lock` free while it waits
    /// for a worker.
    ///
    /// The reconciler starts the drain on `is_running`, which is also true for
    /// a resume that has reserved its slot but has not produced a worker yet.
    /// The drain then parks in `send_turn`'s readiness wait, and the resume it
    /// is parked on cannot finish, because `build_spawn_request` needs that
    /// same lock. Pre-fix the two sat on each other for the whole
    /// `WORKER_READY_TIMEOUT`, after which the drain gave up and left the batch
    /// for a later tick.
    ///
    /// A held `ResumeReservation` stands in for the spawn in flight, the same
    /// fixture `acp::wake_prompt_frees_instance_lock_and_publishes_nothing_without_a_worker`
    /// uses: it makes `wait_for_worker` park exactly as it does mid-respawn,
    /// with no process, sandbox, or agent involved.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_queue_drain_frees_instance_lock_while_it_waits_for_a_resuming_worker() {
        use crate::acp::supervisor::ResumeKind;
        use std::time::Duration;

        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue-3621", "/tmp/aoe-3621-drain");
        inst.id = "sess-3621".to_string();
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        crate::server::test_support::select_retained_for_test(&mut inst);
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let service = state.session_service.clone();

        // Deliverable text, so the drain reaches `send_turn` rather than
        // retiring an undeliverable husk on the way.
        service
            .enqueue_prompt(
                "sess-3621",
                "q1".into(),
                "follow-up".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");

        // Hold the reservation for the whole probe so no worker can land.
        let reservation = match service
            .acp_supervisor
            .begin_resume(
                "sess-3621",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await
            .expect("begin_resume must not error under capacity")
        {
            Some(r) => r,
            None => panic!("expected a fresh reservation"),
        };

        let mut waits = service.acp_supervisor.watch_worker_waits();
        let drain = tokio::spawn({
            let service = Arc::clone(&service);
            async move { service.drain_queued_prompts_once("sess-3621").await }
        });

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), waits.recv())
                .await
                .expect("worker readiness reached")
                .expect("worker wait observation"),
            "sess-3621"
        );

        // The 2s budget is far under the 10s `WORKER_READY_TIMEOUT` the
        // pre-fix drain holds the lock for, and far over what the fixed one
        // needs, since it never takes the lock at all.
        let inst_lock = service.instance_lock("sess-3621").await;
        let acquired = tokio::time::timeout(Duration::from_secs(2), inst_lock.lock()).await;
        assert!(
            acquired.is_ok(),
            "the drain must leave instance_lock free for the resume's build_spawn_request"
        );
        drop(acquired);

        drop(reservation);
        tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .expect("the drain must finish once the reservation drops")
            .expect("drain task must not panic");

        assert_eq!(
            service.queued_prompts_snapshot("sess-3621").await.len(),
            1,
            "no worker ever arrived, so the batch stays queued for the next tick"
        );
    }

    #[tokio::test]
    async fn delivered_prompt_ids_are_bounded_and_dropped_with_the_session() {
        let service = crate::server::test_support::build_test_app_state(vec![])
            .session_service
            .clone();
        let ids = |n: usize| (0..n).map(|n| format!("q{n}")).collect::<Vec<_>>();
        // A full-queue batch keeps every id, so a retry of its first row is still answered.
        service.record_delivered_prompts("s", &ids(MAX_QUEUED_PROMPTS_PER_SESSION));
        assert!(service.was_prompt_delivered("s", "q0"));
        service.record_delivered_prompts(
            "s",
            &ids(MAX_DELIVERED_PROMPT_IDS + 1)[MAX_DELIVERED_PROMPT_IDS..],
        );
        assert!(!service.was_prompt_delivered("s", "q0"), "oldest evicted");
        assert!(service.was_prompt_delivered("s", &format!("q{MAX_DELIVERED_PROMPT_IDS}")));
        assert!(!service.was_prompt_delivered("other", "q1"));
        service.forget_delivered_prompts("s");
        assert!(!service.was_prompt_delivered("s", "q1"));
    }

    #[tokio::test]
    async fn editing_a_queued_prompt_keeps_its_origin_and_drops_the_plugin_sender() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("edit-origin", "/tmp/aoe-edit-origin");
        inst.id = "sess-edit-origin".to_string();
        inst.view = crate::session::View::Structured;
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let service = state.session_service.clone();
        service
            .enqueue_prompt(
                "sess-edit-origin",
                "q1".into(),
                "from the plugin".into(),
                vec![],
                None,
                QueueSender {
                    plugin: Some("cron".into()),
                    session: None,
                    origin: crate::daemon::PromptOrigin::Plugin,
                },
            )
            .await
            .expect("session exists");
        service
            .enqueue_prompt(
                "sess-edit-origin",
                "q2".into(),
                "from a peer".into(),
                vec![],
                None,
                QueueSender {
                    plugin: None,
                    session: Some("peer".into()),
                    origin: crate::daemon::PromptOrigin::Mcp,
                },
            )
            .await
            .expect("session exists");
        service
            .edit_queued_prompt("sess-edit-origin", "q2".into(), "peer reworded".into())
            .await;
        let outcome = service
            .edit_queued_prompt("sess-edit-origin", "q1".into(), "reworded".into())
            .await;
        assert!(matches!(outcome, EditQueuedOutcome::Updated));
        let queue = service.queued_prompts_snapshot("sess-edit-origin").await;
        assert_eq!(queue[0].text, "reworded");
        assert_eq!(queue[0].origin_plugin, None);
        assert_eq!(queue[0].origin, crate::daemon::PromptOrigin::Plugin);
        assert_eq!(queue[1].text, "peer reworded");
        assert_eq!(queue[1].origin_session, None);
    }

    /// A client restoring its cached queue reposts every row; unchanged ones keep their sender.
    #[tokio::test]
    async fn re_enqueueing_unchanged_content_keeps_the_plugin_sender() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("requeue-same", "/tmp/aoe-requeue-same");
        inst.id = "sess-requeue-same".to_string();
        inst.view = crate::session::View::Structured;
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let service = state.session_service.clone();
        let enqueue = |origin: Option<&str>, surface| {
            service.enqueue_prompt(
                "sess-requeue-same",
                "q1".into(),
                "from the plugin".into(),
                vec![],
                None,
                QueueSender {
                    plugin: origin.map(str::to_string),
                    session: None,
                    origin: surface,
                },
            )
        };
        enqueue(Some("cron"), crate::daemon::PromptOrigin::Plugin)
            .await
            .unwrap();
        let repost = enqueue(None, crate::daemon::PromptOrigin::Dashboard)
            .await
            .unwrap();
        assert_eq!(repost.origin_plugin.as_deref(), Some("cron"));
        assert_eq!(repost.origin, crate::daemon::PromptOrigin::Plugin);

        let peer = |session: Option<&str>| {
            service.enqueue_prompt(
                "sess-requeue-same",
                "q2".into(),
                "from a peer".into(),
                vec![],
                None,
                QueueSender {
                    plugin: None,
                    session: session.map(str::to_string),
                    origin: crate::daemon::PromptOrigin::Mcp,
                },
            )
        };
        peer(Some("peer-1")).await.unwrap();
        let repost = peer(None).await.unwrap();
        assert_eq!(repost.origin_session.as_deref(), Some("peer-1"));
    }

    #[tokio::test]
    async fn re_enqueueing_a_prompt_takes_the_new_sender_not_the_old_one() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("requeue", "/tmp/aoe-requeue-origin");
        inst.id = "sess-requeue".to_string();
        inst.view = crate::session::View::Structured;
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let service = state.session_service.clone();
        let enqueue = |text: &str, origin: Option<&str>, surface| {
            service.enqueue_prompt(
                "sess-requeue",
                "q1".into(),
                text.into(),
                vec![],
                None,
                QueueSender {
                    plugin: origin.map(str::to_string),
                    session: None,
                    origin: surface,
                },
            )
        };
        enqueue(
            "from the plugin",
            Some("cron"),
            crate::daemon::PromptOrigin::Plugin,
        )
        .await
        .unwrap();
        let replaced = enqueue(
            "typed in the dashboard",
            None,
            crate::daemon::PromptOrigin::Dashboard,
        )
        .await
        .unwrap();
        assert_eq!(replaced.text, "typed in the dashboard");
        assert_eq!(replaced.origin_plugin, None);
        assert_eq!(replaced.origin, crate::daemon::PromptOrigin::Dashboard);
        let queue = service.queued_prompts_snapshot("sess-requeue").await;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].origin_plugin, None);
        assert_eq!(queue[0].origin, crate::daemon::PromptOrigin::Dashboard);
    }

    /// Every queue mutation that can race a delivery waits for it.
    ///
    /// The drain snapshots its batch and only then sends, so a mutation
    /// landing inside that window changes rows the agent is already about to
    /// receive: an edit is delivered as its old text and then retired, losing
    /// the new text with nothing to retry, and a clear empties the durable
    /// queue for a batch that goes out anyway. `remove_queued_prompt` was
    /// already serialized for this reason; `edit` and `clear` were not.
    #[tokio::test]
    async fn queue_mutations_wait_for_an_in_flight_delivery() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        use std::time::Duration;

        let mut inst = Instance::new("queue-mut", "/tmp/aoe-queue-mutations");
        inst.id = "sess-mut".to_string();
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();
        service
            .enqueue_prompt(
                "sess-mut",
                "q1".into(),
                "original".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");

        // Stand in for a drain holding the session across snapshot -> send.
        let delivering = service.prompt_submission("sess-mut").await;
        let mut claims = service.watch_submission_claims();
        let edit = {
            let service = Arc::clone(&service);
            async move {
                service
                    .edit_queued_prompt("sess-mut", "q1".into(), "edited".into())
                    .await
            }
        };
        tokio::pin!(edit);
        assert!(
            futures_util::poll!(&mut edit).is_pending(),
            "an edit must not rewrite a row a delivery has already snapshotted"
        );
        assert_eq!(
            claims
                .try_recv()
                .expect("contender reached submission claim"),
            "sess-mut"
        );
        drop(delivering);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), edit)
                .await
                .expect("the edit lands once the delivery releases the session"),
            EditQueuedOutcome::Updated
        ));

        let delivering = service.prompt_submission("sess-mut").await;
        assert_eq!(claims.try_recv().expect("holder claim"), "sess-mut");
        let clear = {
            let service = Arc::clone(&service);
            async move { service.clear_queued_prompts("sess-mut").await }
        };
        tokio::pin!(clear);
        assert!(
            futures_util::poll!(&mut clear).is_pending(),
            "a clear must not empty the queue out from under a delivery"
        );
        assert_eq!(
            claims
                .try_recv()
                .expect("contender reached submission claim"),
            "sess-mut"
        );
        drop(delivering);
        tokio::time::timeout(Duration::from_secs(10), clear)
            .await
            .expect("the clear lands once the delivery releases the session");
        assert!(service.queued_prompts_snapshot("sess-mut").await.is_empty());
    }

    fn terminal_turn_instance(id: &str, title: &str, text: &str) -> Instance {
        let mut inst = Instance::new(title, "/tmp/aoe-term-drain");
        inst.id = id.to_string();
        inst.tool = "opencode".into();
        inst.view = crate::session::View::Terminal;
        inst.status = crate::session::Status::Idle;
        inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
            text: text.to_string(),
            attachments: Vec::new(),
            synthesized: false,
            error: None,
            error_code: None,
            id: String::new(),
            origin: crate::daemon::PromptOrigin::Unknown,
        });
        inst
    }

    /// Starts the pane `inst` resolves to, running `script`; the guard kills it.
    fn start_terminal_pane(
        inst: &Instance,
        script: &str,
        remain_on_exit: bool,
    ) -> crate::tmux::test_helpers::TmuxTestSession {
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let mut args: Vec<String> = [
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "80",
            "-y",
            "24",
            "sh",
            "-c",
            script,
        ]
        .map(String::from)
        .into();
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        if remain_on_exit {
            crate::tmux::utils::append_remain_on_exit_args(&mut args, &name);
        }
        let _diag = crate::test_diag::on_panic(
            "start_terminal_pane",
            crate::tmux::test_helpers::server_state,
        );
        crate::tmux::test_helpers::settle_server();
        let status = crate::tmux::tmux_command()
            .args(args)
            .status()
            .expect("tmux new-session");
        assert!(status.success());
        crate::tmux::refresh_session_cache();
        crate::tmux::test_helpers::TmuxTestSession::from_name(name)
    }

    const READY_AGENT_SCRIPT: &str = "echo 'ask anything'; exec cat";

    async fn pending_turn(
        service: &SessionService,
        id: &str,
    ) -> Option<crate::session::PendingInitialTurn> {
        service
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.pending_initial_turn.clone())
    }

    fn pane_text(pane: &crate::tmux::test_helpers::TmuxTestSession) -> String {
        crate::tmux::Session::from_name(pane.name())
            .capture_pane(20)
            .expect("capture pane")
    }

    /// Claude Code 2.1.326 first-run folder-trust dialog, as `capture-pane -p -e` returns it.
    const TRUST_DIALOG_CAPTURE: &str = concat!(
        "\x1b[39m \x1b[1m\x1b[38;5;220mAccessing\x1b[0m \x1b[1m\x1b[38;5;220mworkspace:\x1b[0m\n",
        " \x1b[1m/private/tmp/aoe-cap/untrusted3\x1b[0m\n",
        " Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source\n",
        " project, or work from your team). If not, take a moment to review what's in this folder first.\n",
        " Claude Code'll be able to read, edit, and execute files here.\n",
        " \x1b[38;5;246m\x1b]8;id=zaxmda;https://code.claude.com/docs/en/security\x1b\\Security guide\x1b[39m\x1b]8;;\x1b\\\n",
        " \x1b[38;5;153m\u{276f}\x1b[39m \x1b[38;5;153mNo,\x1b[39m \x1b[38;5;153mexit\x1b[39m\n",
        "   Yes, I trust this folder\n",
        " \x1b[38;5;246mEnter\x1b[39m \x1b[38;5;246mto\x1b[39m \x1b[38;5;246mconfirm\x1b[39m \x1b[38;5;246m\u{b7}\x1b[39m \x1b[38;5;246mEsc\x1b[39m \x1b[38;5;246mto\x1b[39m \x1b[38;5;246mcancel\x1b[39m\n",
    );

    /// Claude Code 2.1.326 Bypass Permissions acceptance screen, as `capture-pane -p -e` returns it.
    const BYPASS_DIALOG_CAPTURE: &str = concat!(
        "\x1b[39m  \x1b[1m\x1b[38;5;211mWARNING:\x1b[0m \x1b[1m\x1b[38;5;211mClaude\x1b[0m \x1b[1m\x1b[38;5;211mCode\x1b[0m \x1b[1m\x1b[38;5;211mrunning\x1b[0m \x1b[1m\x1b[38;5;211min\x1b[0m \x1b[1m\x1b[38;5;211mBypass\x1b[0m \x1b[1m\x1b[38;5;211mPermissions\x1b[0m \x1b[1m\x1b[38;5;211mmode\x1b[0m\n",
        "  In Bypass Permissions mode, Claude Code will not ask for your approval before running potentially dangerous\n",
        "  commands.\n",
        "  This mode should only be used in a sandboxed container/VM that has restricted internet access and can easily be\n",
        "  restored if damaged.\n",
        "  By proceeding, you accept all responsibility for actions taken while running in Bypass Permissions mode.\n",
        "  \x1b]8;id=zaxmda;https://code.claude.com/docs/en/security\x1b\\https://code.claude.com/docs/en/security\x1b]8;;\x1b\\\n",
        "  \x1b[38;5;153m\u{276f}\x1b[39m \x1b[38;5;153mNo,\x1b[39m \x1b[38;5;153mexit\x1b[39m\n",
        "    Yes, I accept\n",
        "  \x1b[3m\x1b[38;5;246mEnter\x1b[0m \x1b[3m\x1b[38;5;246mto\x1b[0m \x1b[3m\x1b[38;5;246mconfirm\x1b[0m \x1b[3m\x1b[38;5;246m\u{b7}\x1b[0m \x1b[3m\x1b[38;5;246mEsc\x1b[0m \x1b[3m\x1b[38;5;246mto\x1b[0m \x1b[3m\x1b[38;5;246mcancel\x1b[0m\n",
    );

    #[test]
    fn claude_dialogs_are_recognized_from_real_colored_captures() {
        let plain = |capture: &str| crate::tmux::utils::strip_ansi(capture);
        assert_eq!(
            TerminalPromptBlocker::detect("claude", &plain(TRUST_DIALOG_CAPTURE)),
            Some(TerminalPromptBlocker::FolderNotTrusted)
        );
        assert_eq!(
            TerminalPromptBlocker::detect("claude", &plain(BYPASS_DIALOG_CAPTURE)),
            Some(TerminalPromptBlocker::BypassNotAccepted)
        );
        assert_eq!(
            TerminalPromptBlocker::detect("opencode", &plain(TRUST_DIALOG_CAPTURE)),
            None
        );
        assert_eq!(
            TerminalPromptBlocker::detect(
                "claude",
                "❯ Try \"fix typecheck errors\"\n  ⏵⏵ auto mode on (shift+tab to cycle)"
            ),
            None
        );
    }

    /// Either dialog stops the wait within seconds, types nothing, and records a
    /// machine-readable code beside the message.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_stops_at_once_on_a_claude_dialog() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let fixtures = tempfile::tempdir().unwrap();
        for (case, capture, code, hint) in [
            (
                "trust",
                TRUST_DIALOG_CAPTURE,
                "agent_folder_not_trusted",
                "pre_trust_agent_folders",
            ),
            (
                "bypass",
                BYPASS_DIALOG_CAPTURE,
                "agent_bypass_not_accepted",
                "accept it",
            ),
        ] {
            let id = format!("sess-dialog-{case}");
            let mut inst =
                terminal_turn_instance(&id, &format!("term-dialog-{case}"), "must-not-type");
            inst.tool = "claude".into();
            let file = fixtures.path().join(case);
            std::fs::write(&file, capture).unwrap();
            let pane =
                start_terminal_pane(&inst, &format!("cat '{}'; exec cat", file.display()), false);
            let service = crate::server::test_support::build_test_app_state(vec![inst])
                .session_service
                .clone();

            let started = std::time::Instant::now();
            service
                .drain_terminal_initial_turn_within(&id, std::time::Duration::from_secs(40))
                .await;

            assert!(
                started.elapsed() < std::time::Duration::from_secs(15),
                "{case}"
            );
            assert!(!pane_text(&pane).contains("must-not-type"), "{case}");
            let turn = pending_turn(&service, &id).await.expect("turn is kept");
            assert_eq!(turn.error_code.as_deref(), Some(code), "{case}");
            assert!(turn.error.is_some_and(|e| e.contains(hint)), "{case}");
        }
    }

    /// The draft check reads the capture the dialog check took: a pane that can't be captured
    /// again doesn't turn the draft it showed into a ready screen.
    #[test]
    #[serial_test::serial]
    fn the_automatic_input_check_reads_its_draft_from_its_one_capture() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-one-capture", "term-one-capture", "unused");
        inst.tool = "claude".into();
        let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
        let pane_id = type_draft(&pane, "half typed");
        let target = pane_id.clone();
        crate::tmux::test_helpers::on_screen_captured(&pane_id, move || {
            let status = crate::tmux::tmux_command()
                .args(["kill-pane", "-t", &target])
                .status()
                .unwrap();
            assert!(status.success(), "kill-pane");
        });

        let tmux = crate::tmux::Session::from_name(pane.name());
        let error = pane_accepts_automatic_input(&inst, &tmux, &pane_id)
            .expect_err("the captured draft refuses");
        assert_eq!(
            error.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::InputLineBusy)
        );
    }

    /// The screen is read again under the final guards: a ready marker that has
    /// since gone, or a dialog that has since appeared, receives no input.
    #[test]
    #[serial_test::serial]
    fn the_final_send_rechecks_the_visible_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let (trust, go) = (dir.path().join("trust"), dir.path().join("go"));
        std::fs::write(&trust, TRUST_DIALOG_CAPTURE).unwrap();
        let mut inst = terminal_turn_instance("sess-final", "term-final", "unused");
        inst.tool = "claude".into();
        let pane = start_terminal_pane(
            &inst,
            &format!(
                "echo 'bypass permissions on (shift+tab to cycle)'; \
                 until [ -f '{go}' ]; do sleep 0.05; done; clear; cat '{trust}'; \
                 sleep 1; clear; echo loading; exec cat",
                go = go.display(),
                trust = trust.display()
            ),
            false,
        );
        let wait_for = |want: &dyn Fn(&str) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !want(&pane_text(&pane)) {
                assert!(std::time::Instant::now() < deadline, "{}", pane_text(&pane));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };

        let tmux = crate::tmux::Session::from_name(pane.name());
        let pane_id = tmux
            .live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())
            .unwrap();
        let accepts = || pane_accepts_automatic_input(&inst, &tmux, &pane_id);

        wait_for(&|screen| screen.contains("shift+tab to cycle"));
        assert!(accepts().unwrap());

        std::fs::write(&go, b"").unwrap();
        wait_for(&|screen| screen.contains("Yes, I trust this folder"));
        let error = accepts().unwrap_err();
        assert_eq!(
            error.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::FolderNotTrusted)
        );

        wait_for(&|screen| screen.contains("loading"));
        assert!(!accepts().unwrap());
    }

    use crate::tmux::test_helpers::INPUT_BOX_SCRIPT;

    /// Types `draft` into the box drawn by [`INPUT_BOX_SCRIPT`] and waits until it shows.
    fn type_draft(pane: &crate::tmux::test_helpers::TmuxTestSession, draft: &str) -> String {
        let tmux = crate::tmux::Session::from_name(pane.name());
        let pane_id = tmux
            .live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())
            .unwrap();
        wait_for_pane(pane, |screen| screen.contains("for shortcuts"));
        tmux_keys(&pane_id, &["-l", draft]);
        wait_for_pane(pane, |screen| screen.contains(&format!("❯ {draft}")));
        pane_id
    }

    fn wait_for_pane(
        pane: &crate::tmux::test_helpers::TmuxTestSession,
        want: impl Fn(&str) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !want(&crate::tmux::utils::strip_ansi(&pane_text(pane))) {
            assert!(std::time::Instant::now() < deadline, "{}", pane_text(pane));
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn tmux_keys(pane_id: &str, keys: &[&str]) {
        let status = crate::tmux::tmux_command()
            .args(["send-keys", "-t", pane_id])
            .args(keys)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// With the live target pinned to a pane other than pane 0, the draft check and the keys both
    /// address the pinned pane: a draft in pane 0 alone doesn't refuse the send, one in the pinned
    /// pane does, and then nothing is typed into either.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_terminal_send_checks_and_types_into_the_pinned_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        // (case, whether to prepare the session, whether the draft is in the pinned pane)
        for (case, revive, draft_in_pinned) in [
            ("draft-in-pane-0", false, false),
            ("draft-in-pinned", false, true),
            ("prepare-with-draft-in-pane-0", true, false),
        ] {
            let id = format!("sess-pinned-{case}");
            let mut inst =
                terminal_turn_instance(&id, &format!("term-pinned-{case}"), "initial-turn");
            inst.tool = "claude".into();
            inst.source_profile = "default".into();
            crate::server::test_support::seed_instances_on_disk_for_test(
                &inst.source_profile,
                vec![inst.clone()],
            );
            let session = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
            let tmux = crate::tmux::Session::from_name(session.name());
            let first = crate::tmux::test_helpers::only_pane_id(session.name());
            let pinned = crate::tmux::test_helpers::split_pane(session.name(), INPUT_BOX_SCRIPT);
            let dir = tempfile::tempdir().unwrap();
            let _pin =
                crate::tmux::vt::register_live_target_for_test(session.name(), dir.path(), &pinned);
            let screen = |pane: &str| {
                crate::tmux::utils::strip_ansi(
                    &tmux.try_capture_pane_in(pane, 0).unwrap_or_default(),
                )
            };
            let wait_for = |pane: &str, text: &str| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !screen(pane).contains(text) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "{case}: {}",
                        screen(pane)
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            };
            wait_for(&first, "for shortcuts");
            wait_for(&pinned, "for shortcuts");
            let drafted = if draft_in_pinned { &pinned } else { &first };
            tmux_keys(drafted, &["-l", "half typed"]);
            wait_for(drafted, "❯ half typed");
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let sent = crate::server::api::sessions::send_terminal_message(
                &state.session_service,
                &id,
                "hello".to_string(),
                revive,
                false,
                crate::server::api::sessions::SendPane::LIVE,
            )
            .await
            .map_err(|e| e.error);

            if draft_in_pinned {
                assert!(
                    matches!(
                        sent,
                        Err(crate::server::api::sessions::SendKeysError::InputLineBusy)
                    ),
                    "{case}: {}",
                    screen(&pinned)
                );
                assert!(disk_turn("default", &id).is_some(), "{case}");
                assert!(
                    !screen(&pinned).contains("hello"),
                    "{case}: {}",
                    screen(&pinned)
                );
            } else {
                assert!(matches!(sent, Ok(false)), "{case}: {}", screen(&pinned));
                wait_for(&pinned, "❯ hello");
                assert!(disk_turn("default", &id).is_none(), "{case}");
            }
            assert!(
                !screen(&first).contains("hello"),
                "{case}: {}",
                screen(&first)
            );
        }
    }

    /// A draft blocks until a read of an empty box completes within the budget. An unreadable
    /// pane after a draft, a box cleared once the budget is spent, or an empty read that
    /// completes after it, still refuses. A first read that is empty or can't tell, or an agent
    /// with no input-line rule, passes without waiting.
    #[test]
    #[serial_test::serial]
    fn a_seen_draft_blocks_until_a_clear_read_within_the_budget() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        enum Then {
            KillFirst,
            KillOnDraft,
            ClearFirst,
            ClearOnDraft,
            ClearOnDraftHeldPastDeadline,
            Leave,
        }
        for (name, tool, budget_ms, then, want) in [
            (
                "capture-fails-after-draft",
                "claude",
                3_000,
                Then::KillOnDraft,
                false,
            ),
            (
                "cleared-after-deadline",
                "claude",
                150,
                Then::ClearOnDraft,
                false,
            ),
            (
                "cleared-in-budget",
                "claude",
                3_000,
                Then::ClearOnDraft,
                true,
            ),
            (
                "empty-after-deadline",
                "claude",
                1_000,
                Then::ClearOnDraftHeldPastDeadline,
                false,
            ),
            ("no-rule", "opencode", 3_000, Then::Leave, true),
            ("unknown-first", "claude", 3_000, Then::KillFirst, true),
            ("initial-empty", "claude", 0, Then::ClearFirst, true),
            ("initial-unknown", "claude", 0, Then::KillFirst, true),
            // A zero budget still reads once, so a draft refuses rather than reading as unknown.
            ("zero-budget-draft", "claude", 0, Then::Leave, false),
        ] {
            let mut inst = terminal_turn_instance(&format!("sess-wait-{name}"), name, "unused");
            inst.tool = tool.into();
            let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
            let pane_id = type_draft(&pane, "half typed");
            let session = crate::tmux::Session::from_name(pane.name());
            let drafts = crate::tmux::test_helpers::watch_drafts(&pane_id);
            let kill = {
                let pane_id = pane_id.clone();
                move || {
                    let status = crate::tmux::tmux_command()
                        .args(["kill-pane", "-t", &pane_id])
                        .status()
                        .unwrap();
                    assert!(status.success(), "{name}: kill-pane");
                }
            };
            let clear = {
                let target = pane_id.clone();
                let name = pane.name().to_string();
                move || {
                    tmux_keys(&target, &["C-u"]);
                    let tmux = crate::tmux::Session::from_name(&name);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while tmux
                        .try_capture_pane_in(&target, 0)
                        .is_ok_and(|screen| screen.contains("half typed"))
                    {
                        assert!(std::time::Instant::now() < deadline, "the draft clears");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            };
            match then {
                Then::KillFirst => kill(),
                Then::Leave => {}
                Then::KillOnDraft => crate::tmux::test_helpers::on_draft_seen(&pane_id, kill),
                Then::ClearFirst => clear(),
                Then::ClearOnDraft => crate::tmux::test_helpers::on_draft_seen(&pane_id, clear),
                Then::ClearOnDraftHeldPastDeadline => {
                    let held = pane_id.clone();
                    crate::tmux::test_helpers::on_draft_seen(&pane_id, move || {
                        clear();
                        // The next read's capture returns only once the wait's deadline passed.
                        let pane = held.clone();
                        crate::tmux::test_helpers::on_input_captured(&held, move || {
                            let deadline = crate::tmux::test_helpers::input_wait_deadline(&pane)
                                .expect("the wait recorded its deadline");
                            let bound =
                                std::time::Instant::now() + std::time::Duration::from_secs(10);
                            while std::time::Instant::now() < deadline {
                                assert!(
                                    std::time::Instant::now() < bound,
                                    "the held capture was never released"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        });
                    });
                }
            }
            // A first read loads the detection manifest; the budget measures only the wait.
            let _ =
                inst.input_line_in(&session, &pane_id, &crate::tmux::TmuxCommandDeadline::new());
            let got = inst.wait_for_input_line(
                &session,
                &pane_id,
                std::time::Duration::from_millis(budget_ms),
            );
            assert_eq!(got, want, "{name}");
            let waited = drafts.try_recv().is_ok();
            assert_eq!(
                waited,
                tool == "claude" && !matches!(then, Then::KillFirst | Then::ClearFirst),
                "{name}: draft read"
            );
        }
    }

    /// A send waits for a person's draft to clear, and refuses one that stays, leaving it as
    /// typed.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_terminal_send_waits_out_a_draft_and_refuses_one_that_stays() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-draft", "term-draft", "initial-turn");
        inst.tool = "claude".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let send = |service: Arc<SessionService>| async move {
            crate::server::api::sessions::send_terminal_message(
                &service,
                "sess-draft",
                "hello".to_string(),
                false,
                false,
                crate::server::api::sessions::SendPane::LIVE,
            )
            .await
        };

        let pane_id = type_draft(&pane, "half typed");
        let refused = send(service.clone()).await.err().map(|e| e.error);
        assert!(
            matches!(
                refused,
                Some(crate::server::api::sessions::SendKeysError::InputLineBusy)
            ),
            "{}",
            pane_text(&pane)
        );
        let screen = crate::tmux::utils::strip_ansi(&pane_text(&pane));
        assert!(screen.contains("❯ half typed"), "{screen}");
        assert!(!screen.contains("hello"), "{screen}");
        assert!(pending_turn(&service, "sess-draft").await.is_some());

        let drafts = crate::tmux::test_helpers::watch_drafts(&pane_id);
        let sending = tokio::spawn(send(service.clone()));
        tokio::task::spawn_blocking(move || {
            drafts.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap()
        .expect("the gate reads the draft");
        tmux_keys(&pane_id, &["C-u"]);
        assert!(sending.await.unwrap().is_ok(), "{}", pane_text(&pane));
        wait_for_pane(&pane, |screen| screen.contains("❯ hello"));
    }

    /// An initial prompt that meets a draft waits within its budget, then fails as
    /// `input_line_busy` and is not typed. The wait fails by itself, so a draft cleared after
    /// the budget cannot let the prompt through.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn an_initial_prompt_that_meets_a_draft_fails_busy() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-draft-turn", "term-draft-turn", "initial-turn");
        inst.tool = "claude".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        type_draft(&pane, "half typed");
        let waited = state.instances.read().await[0].clone();
        let wait = tokio::task::spawn_blocking(move || {
            wait_for_terminal_agent(&waited, std::time::Duration::from_secs(1))
        })
        .await
        .unwrap()
        .expect_err("a draft that outlasts the budget fails the wait");
        assert_eq!(
            wait.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::InputLineBusy)
        );
        service
            .drain_terminal_initial_turn_within(
                "sess-draft-turn",
                std::time::Duration::from_secs(1),
            )
            .await;

        let turn = pending_turn(&service, "sess-draft-turn").await.unwrap();
        assert_eq!(turn.error_code.as_deref(), Some("input_line_busy"));
        let screen = crate::tmux::utils::strip_ansi(&pane_text(&pane));
        assert!(screen.contains("❯ half typed"), "{screen}");
        assert!(!screen.contains("initial-turn"), "{screen}");
    }

    /// Capture and send address the pane that was checked. When it is gone, a
    /// surviving pane of the session receives nothing.
    #[test]
    #[serial_test::serial]
    fn the_final_send_never_retargets_another_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-pane", "term-pane", "unused");
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let target = crate::tmux::test_helpers::only_pane_id(pane.name());
        crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
        let (name, physical) =
            crate::server::api::sessions::ready_agent_target_for_automatic_input(&inst)
                .unwrap()
                .expect("agent pane");
        let pane_id = physical.identity.pane_id.clone();
        let tmux = crate::tmux::Session::from_observation(&name, physical);
        let tmux_ok = |args: &[&str]| {
            let out = crate::tmux::tmux_command().args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let survivor = tmux_ok(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &pane_id,
            "exec cat",
        ]);
        tmux.send_keys_to_pane(&pane_id, "reaches-checked-pane", 0)
            .unwrap();

        tmux_ok(&["kill-pane", "-t", &pane_id]);
        assert!(tmux.try_capture_pane_in(&pane_id, 0).is_err());
        assert!(tmux
            .send_keys_to_pane(&pane_id, "must-not-land", 0)
            .is_err());
        let screen = tmux_ok(&["capture-pane", "-p", "-t", &survivor]);
        assert!(!screen.contains("must-not-land"), "{screen}");
    }

    /// A rate-limit continuation is ACP-only: the terminal drain skips it and
    /// anything carrying attachments, which it cannot send.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_drain_takes_only_creation_prompts() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let attachment = crate::daemon::PromptAttachmentRef {
            id: "a1".into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "text/plain".into(),
            name: None,
            size: 1,
        };
        for (synthesized, attachments, taken) in [
            (false, Vec::new(), true),
            (true, Vec::new(), false),
            (false, vec![attachment.clone()], false),
            (true, vec![attachment], false),
        ] {
            let mut inst = terminal_turn_instance("sess-kind", "term-kind", "continue");
            let turn = inst.pending_initial_turn.as_mut().unwrap();
            turn.synthesized = synthesized;
            turn.attachments = attachments;
            let service = crate::server::test_support::build_test_app_state(vec![inst])
                .session_service
                .clone();
            assert_eq!(
                service
                    .undelivered_terminal_turn("sess-kind")
                    .await
                    .is_some(),
                taken,
                "synthesized={synthesized}"
            );
        }
    }

    /// A row nobody has launched (`aoe add` without `--launch`) keeps its first
    /// turn until the agent starts, instead of spending the wait budget.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_drain_leaves_a_stopped_rows_turn_pending() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        for (status, taken) in [
            (crate::session::Status::Stopped, false),
            (crate::session::Status::Starting, true),
            (crate::session::Status::Idle, true),
        ] {
            let mut inst = terminal_turn_instance("sess-stopped", "term-stopped", "first");
            inst.status = status;
            let service = crate::server::test_support::build_test_app_state(vec![inst])
                .session_service
                .clone();
            assert_eq!(
                service
                    .undelivered_terminal_turn("sess-stopped")
                    .await
                    .is_some(),
                taken,
                "{status:?}"
            );
            if status == crate::session::Status::Stopped {
                service
                    .drain_terminal_initial_turn_within(
                        "sess-stopped",
                        std::time::Duration::from_millis(300),
                    )
                    .await;
                let turn = pending_turn(&service, "sess-stopped").await;
                assert!(
                    turn.is_some_and(|turn| turn.error.is_none()),
                    "a drain spent the turn of a row nobody launched"
                );
            }
        }
    }

    /// A turn a stopped row keeps is spent once that row is launched, without
    /// another create: the row's status, not the prompt, gates the drain.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_rows_turn_is_taken_once_the_row_is_launched() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-launched", "term-launched", "first");
        inst.status = crate::session::Status::Stopped;
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();
        assert!(
            service
                .undelivered_terminal_turn("sess-launched")
                .await
                .is_none(),
            "a row nobody launched spent its turn"
        );

        service.instances.write().await[0].status = crate::session::Status::Starting;

        assert!(
            service
                .undelivered_terminal_turn("sess-launched")
                .await
                .is_some(),
            "a launched row kept its turn instead of spending it"
        );
    }

    /// A Claude session is typed into once its input box shows the mode line,
    /// not while it is still starting.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_typed_into_claude_once_its_input_box_is_up() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-claude", "term-claude", "claude-first-turn");
        inst.tool = "claude".into();
        let pane = start_terminal_pane(
            &inst,
            "echo 'Starting Claude Code...'; sleep 1.5; clear; \
             echo '  bypass permissions on (shift+tab to cycle)'; exec cat",
            false,
        );
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within("sess-claude", std::time::Duration::from_secs(10))
            .await;

        let screen = pane_text(&pane);
        assert_eq!(screen.matches("claude-first-turn").count(), 2, "{screen}");
        assert!(pending_turn(&service, "sess-claude").await.is_none());
    }

    /// A ready agent is typed once even when the create-path and reconciler
    /// drains race, and the turn is cleared in memory and on disk.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_typed_once_when_the_agent_is_ready() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-term-ready", "term-ready", "run-the-nightly-task");
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let profile = inst.source_profile.clone();
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        let budget = std::time::Duration::from_secs(10);
        tokio::join!(
            service.drain_terminal_initial_turn_within("sess-term-ready", budget),
            service.drain_terminal_initial_turn_within("sess-term-ready", budget),
        );

        // `cat` echoes each typed line once as input and once as output.
        let typed = pane_text(&pane).matches("run-the-nightly-task").count();
        assert_eq!(
            typed,
            2,
            "typed more or less than once:\n{}",
            pane_text(&pane)
        );
        assert!(pending_turn(&service, "sess-term-ready").await.is_none());
        let on_disk = crate::session::Storage::new_unwatched(&profile)
            .unwrap()
            .load()
            .unwrap();
        assert!(on_disk[0].pending_initial_turn.is_none());
    }

    /// Stable output is not readiness: a bare shell or a dead pane is never
    /// typed into, the reason is recorded, and later drains do not retry.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_not_typed_into_a_shell_or_dead_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        for (case, script, remain_on_exit) in [
            (
                "shell",
                "echo 'login banner, nothing is running here'; exec sh",
                false,
            ),
            ("dead", "echo 'the agent exited with an error banner'", true),
            ("missing", "", false),
        ] {
            let id = format!("sess-term-{case}");
            let inst = terminal_turn_instance(&id, &format!("term-{case}"), "must-not-be-typed");
            let pane =
                (!script.is_empty()).then(|| start_terminal_pane(&inst, script, remain_on_exit));
            if let Some(pane) = &pane {
                let target = crate::tmux::test_helpers::only_pane_id(pane.name());
                if remain_on_exit {
                    crate::tmux::test_helpers::wait_for_pane_dead(&target);
                } else {
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while !pane_text(pane).contains("login banner, nothing is running here")
                            || !crate::tmux::utils::is_shell_command(
                                &crate::tmux::test_helpers::pane_field(
                                    &target,
                                    "#{pane_current_command}",
                                ),
                            )
                        {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("the login shell is observable");
                }
            }
            let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
                .session_service
                .clone();

            let budget = std::time::Duration::from_millis(600);
            service
                .drain_terminal_initial_turn_within(&id, budget)
                .await;

            let turn = pending_turn(&service, &id)
                .await
                .expect("the undelivered turn is kept");
            assert_eq!(turn.text, "must-not-be-typed", "{case}");
            assert!(
                turn.error.is_some_and(|e| e.contains("not running")),
                "{case}"
            );
            if let Some(pane) = &pane {
                assert!(!pane_text(pane).contains("must-not-be-typed"), "{case}");
            }

            // The agent comes up afterwards; an errored turn is still not retried.
            drop(pane);
            let ready = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
            service
                .drain_terminal_initial_turn_within(&id, budget)
                .await;
            assert!(!pane_text(&ready).contains("must-not-be-typed"), "{case}");
            assert!(
                pending_turn(&service, &id)
                    .await
                    .is_some_and(|t| t.error.is_some()),
                "{case}"
            );
        }
    }

    /// An agent that exited to a live shell leaves its hook status file
    /// behind; that must not make the pane look ready for typed input.
    #[tokio::test]
    #[serial_test::serial(hook_base)]
    async fn terminal_initial_turn_is_not_typed_into_a_shell_with_a_stale_hook_status() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let (_hooks, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let inst = terminal_turn_instance("sess-term-stale", "term-stale", "must-not-be-typed");
        let dir = crate::hooks::ensure_instance_dir_path(&inst.id).expect("hook dir");
        std::fs::write(dir.join("status"), "idle").unwrap();
        let pane = start_terminal_pane(&inst, "echo 'agent exited'; exec sh", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-term-stale",
                std::time::Duration::from_millis(600),
            )
            .await;

        assert!(!pane_text(&pane).contains("must-not-be-typed"));
        assert!(pending_turn(&service, "sess-term-stale")
            .await
            .is_some_and(|t| t.error.is_some()));
        crate::hooks::cleanup_hook_status_dir("sess-term-stale");
    }

    /// A session archived, snoozed or relaunched while the drain waits for the
    /// agent is not typed into, and the stale wait records no error on it.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_revalidates_the_row_after_the_readiness_wait() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        type Change = fn(&mut Instance);
        let changes: [(&str, Change); 3] = [
            ("archived", |i| i.archive()),
            ("snoozed", |i| i.snooze(60)),
            ("relaunched", |i| i.lifecycle_generation += 1),
        ];
        for (case, change) in changes {
            let id = format!("sess-term-wait-{case}");
            let inst =
                terminal_turn_instance(&id, &format!("term-wait-{case}"), "must-not-be-typed");
            let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
                .session_service
                .clone();
            let budget = std::time::Duration::from_secs(10);
            // The pane is up before the drain but shows no ready marker until
            // the gate exists, which is created only after the mutation.
            let gate_dir = tempfile::tempdir().unwrap();
            let gate = gate_dir.path().join("go");
            let pane = start_terminal_pane(
                &inst,
                &format!(
                    "until [ -f '{}' ]; do sleep 0.02; done; {READY_AGENT_SCRIPT}",
                    gate.display()
                ),
                false,
            );
            let (retry, ()) = tokio::join!(
                service.drain_terminal_initial_turn_once(&id, budget),
                async {
                    // Polled first, the drain has claimed and read the row.
                    assert!(service.pending_drains.lock().unwrap().contains(&id));
                    change(
                        service
                            .instances
                            .write()
                            .await
                            .iter_mut()
                            .find(|i| i.id == id)
                            .expect("row"),
                    );
                    std::fs::write(&gate, "").unwrap();
                },
            );
            assert!(!retry, "{case}: the wait failed:\n{}", pane_text(&pane));
            assert!(!pane_text(&pane).contains("must-not-be-typed"), "{case}");
            let turn = pending_turn(&service, &id).await.expect("turn is kept");
            assert!(turn.error.is_none(), "{case}");
        }
    }

    /// A failed wait for a launch that was replaced meanwhile is not recorded
    /// on the replacement; the new launch gets its own attempt.
    #[tokio::test]
    async fn a_failed_wait_does_not_poison_a_replacement_launch() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-term-replaced", "term-replaced", "later");
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();
        let (retry, ()) = tokio::join!(
            service.drain_terminal_initial_turn_once(
                "sess-term-replaced",
                std::time::Duration::from_millis(300),
            ),
            async {
                service
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|i| i.id == "sess-term-replaced")
                    .expect("row")
                    .lifecycle_generation += 1;
            },
        );
        assert!(retry);
        let turn = pending_turn(&service, "sess-term-replaced")
            .await
            .expect("turn is kept");
        assert!(turn.error.is_none());
    }

    fn disk_turn(profile: &str, id: &str) -> Option<crate::session::PendingInitialTurn> {
        let (rows, _groups) = crate::session::Storage::new_unwatched(profile)
            .expect("storage")
            .load_with_groups()
            .expect("load");
        rows.into_iter()
            .find(|i| i.id == id)
            .and_then(|i| i.pending_initial_turn)
    }

    /// A consumed turn whose clear cannot reach disk is not typed again after
    /// a reload restores the row.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_consumed_turn_is_not_retyped_after_a_failed_clear_write_and_reload() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-clear-fail", "term-clear-fail", "typed-once");
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let profile_dir = crate::session::get_profile_dir(&inst.source_profile).unwrap();
        let writable = std::fs::metadata(&profile_dir).unwrap().permissions();
        std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        service.clear_pending_initial_turn("sess-clear-fail").await;
        std::fs::set_permissions(&profile_dir, writable).unwrap();

        assert!(pending_turn(&service, "sess-clear-fail").await.is_none());
        assert!(disk_turn(&inst.source_profile, "sess-clear-fail").is_some());
        // The reload restores the row with its turn from the stale disk copy.
        service.instances.write().await[0].pending_initial_turn =
            disk_turn(&inst.source_profile, "sess-clear-fail");
        service
            .drain_terminal_initial_turn_within(
                "sess-clear-fail",
                std::time::Duration::from_secs(3),
            )
            .await;
        assert!(!pane_text(&pane).contains("typed-once"));
    }

    /// An agent with no ready marker gets a default wait for its input box, then
    /// the prompt is typed: nothing else can say when the box is drawn.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_typed_for_an_agent_without_a_ready_marker() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-no-marker", "term-no-marker", "typed-anyway");
        inst.tool = "gemini".into();
        assert!(crate::agents::ready_markers("gemini").is_empty());
        let pane = start_terminal_pane(&inst, "exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-no-marker",
                std::time::Duration::from_millis(500),
            )
            .await;

        assert!(pane_text(&pane).contains("typed-anyway"));
        assert!(pending_turn(&service, "sess-no-marker").await.is_none());
    }

    /// A markerless prompt is not typed as soon as the process exists: the
    /// acceptance check runs only once the startup allowance has elapsed, and
    /// the pane holds no prompt before then.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_markerless_turn_holds_its_startup_grace_before_typing() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-grace", "term-grace", "typed-after-grace");
        inst.tool = "gemini".into();
        let pane = start_terminal_pane(&inst, "exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        let started = std::time::Instant::now();
        let (seen, observed) = std::sync::mpsc::channel();
        let session_name = pane.name().to_string();
        crate::tmux::test_helpers::on_screen_captured(
            &crate::tmux::test_helpers::only_pane_id(&session_name),
            move || {
                let screen = crate::tmux::Session::from_name(&session_name)
                    .capture_pane(20)
                    .expect("capture pane");
                let _ = seen.send((started.elapsed(), screen));
            },
        );

        service
            .drain_terminal_initial_turn_within("sess-grace", std::time::Duration::from_secs(10))
            .await;

        let (elapsed, before_typing) = observed
            .recv()
            .expect("the automatic-input check runs before typing");
        assert!(
            elapsed >= MARKERLESS_READY_WAIT,
            "typed after only {elapsed:?}"
        );
        assert!(!before_typing.contains("typed-after-grace"));
        assert!(pane_text(&pane).contains("typed-after-grace"));
    }

    /// Gemini's first-run folder-trust dialog, in the lines its manifest reads.
    const GEMINI_TRUST_SCRIPT: &str = concat!(
        "printf '%s\\n' 'Do you trust the files in this folder?' ",
        "'\u{2502} 1. Trust folder (recommended)' ",
        "\"\u{2502} 2. Don't trust\"; exec cat",
    );

    /// A markerless agent's status rules still hold the prompt back at a
    /// dialog, so the keys are never typed into the answer.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_refused_at_a_markerless_agents_dialog() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-dialog", "term-dialog", "must-not-type");
        inst.tool = "gemini".into();
        assert!(crate::agents::ready_markers("gemini").is_empty());
        let pane = start_terminal_pane(&inst, GEMINI_TRUST_SCRIPT, false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-dialog",
                std::time::Duration::from_millis(500),
            )
            .await;

        assert!(!pane_text(&pane).contains("must-not-type"));
        let turn = pending_turn(&service, "sess-dialog")
            .await
            .expect("turn is kept");
        assert_eq!(turn.error_code.as_deref(), Some("agent_waiting"));
    }

    /// A plugin launch stores its declared command, so the automatic-input probe
    /// must still refuse a pane that has fallen back to a shell. The declared
    /// marker is on screen, so only the shell check can refuse it.
    #[test]
    #[serial_test::serial]
    fn a_plugin_launch_in_a_shell_pane_is_not_an_agent() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.marker"
name = "Marker"
version = "1.0.0"
api_version = 31
[[agent_integrations]]
tool = "marker-helper"
command = "marker-helper"

[agent_integrations.launch]
ready_markers = ["ask anything"]
"#,
        )
        .unwrap();
        let _registry =
            crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            }]);

        let mut inst =
            terminal_turn_instance("sess-plugin-shell", "term-plugin-shell", "must-not-type");
        inst.project_path = temp.path().to_string_lossy().to_string();
        inst.tool = "marker-helper".into();
        inst.command = "marker-helper".into();
        assert!(inst.has_command_override(), "the command classifies as one");
        assert!(inst.launches_agent_itself());
        assert_eq!(inst.ready_markers(), ["ask anything"]);

        let pane = start_terminal_pane(&inst, "echo 'ask anything'; exec sh", false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !pane_text(&pane).contains("ask anything")
            || !crate::tmux::utils::is_pane_running_shell(pane.name())
        {
            assert!(std::time::Instant::now() < deadline, "shell did not settle");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            crate::server::api::sessions::ready_agent_target_for_automatic_input(&inst)
                .unwrap()
                .is_none(),
            "a shell is not the agent, even with its marker on screen"
        );
    }

    /// A stored command for the agent's own binary, as a plugin launch writes
    /// from its declaration, is the agent; anything else is a wrapper and is
    /// refused before any capture.
    #[test]
    fn a_stored_launch_command_is_the_agent_or_a_wrapper() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let row = |command: &str| {
            let mut inst = terminal_turn_instance("sess-term-command", "term-command", "text");
            inst.tool = "claude".into();
            inst.command = command.into();
            inst
        };
        assert!(row("claude").launches_agent_itself());

        let error = wait_for_terminal_agent(&row("/tmp/wrapper.sh"), std::time::Duration::ZERO)
            .expect_err("a wrapper has no input box to type into");
        assert!(
            error.to_string().contains("only typed into a known agent"),
            "{error}"
        );
    }

    /// A launch replaced after the wait was inspected, but before the error
    /// is applied, keeps its turn clean in memory and on disk.
    #[tokio::test]
    async fn a_failure_is_fenced_to_the_waited_launch() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let waited = terminal_turn_instance("sess-fence", "term-fence", "same");
        crate::server::test_support::seed_instances_on_disk_for_test(
            &waited.source_profile,
            vec![waited.clone()],
        );
        let service = crate::server::test_support::build_test_app_state(vec![waited.clone()])
            .session_service
            .clone();
        service.instances.write().await[0].lifecycle_generation += 1;

        service
            .fail_pending_initial_turn(&waited, "same", "stale failure".to_string(), None)
            .await;

        assert!(pending_turn(&service, "sess-fence")
            .await
            .unwrap()
            .error
            .is_none());
        assert!(disk_turn(&waited.source_profile, "sess-fence")
            .unwrap()
            .error
            .is_none());
    }

    /// The failure write holds the reload gate through persistence, so a
    /// reload cannot sample the old disk row and overwrite the error.
    #[tokio::test]
    async fn a_failure_write_excludes_reload_until_persisted() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let waited = terminal_turn_instance("sess-gate", "term-gate", "turn");
        crate::server::test_support::seed_instances_on_disk_for_test(
            &waited.source_profile,
            vec![waited.clone()],
        );
        let service = crate::server::test_support::build_test_app_state(vec![waited.clone()])
            .session_service
            .clone();

        let reload = service.disk_reload_guard().await;
        let mut failing = Box::pin(service.fail_pending_initial_turn(
            &waited,
            "turn",
            "wait failed".to_string(),
            None,
        ));
        let blocked =
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut failing).await;
        assert!(blocked.is_err(), "the write must wait for the reload");
        assert!(pending_turn(&service, "sess-gate")
            .await
            .unwrap()
            .error
            .is_none());

        drop(reload);
        failing.await;
        let error = Some("wait failed".to_string());
        assert_eq!(
            pending_turn(&service, "sess-gate").await.unwrap().error,
            error
        );
        assert_eq!(
            disk_turn(&waited.source_profile, "sess-gate")
                .unwrap()
                .error,
            error
        );
    }

    /// Clearing a delivered turn holds the reload gate through persistence,
    /// so a reload cannot restore it from the still-pending disk row.
    #[tokio::test]
    async fn a_pending_turn_clear_excludes_reload_until_persisted() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-clear-gate", "term-clear-gate", "turn");
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
            .session_service
            .clone();

        let reload = service.disk_reload_guard().await;
        let mut clearing = Box::pin(service.clear_pending_initial_turn("sess-clear-gate"));
        let blocked =
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut clearing).await;
        assert!(blocked.is_err(), "the clear must wait for the reload");
        assert!(pending_turn(&service, "sess-clear-gate").await.is_some());

        drop(reload);
        clearing.await;
        assert!(pending_turn(&service, "sess-clear-gate").await.is_none());
        assert!(disk_turn(&inst.source_profile, "sess-clear-gate").is_none());
    }

    /// A user message supersedes an undelivered initial turn: the drain that
    /// was waiting never types it after the message.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_terminal_send_supersedes_the_pending_initial_turn() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-term-super", "term-super", "initial-turn-A");
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let sent = crate::server::api::sessions::send_terminal_message(
            &service,
            "sess-term-super",
            "user-message-B".to_string(),
            false,
            false,
            crate::server::api::sessions::SendPane::LIVE,
        )
        .await;
        assert!(sent.is_ok());
        service
            .drain_terminal_initial_turn_within(
                "sess-term-super",
                std::time::Duration::from_secs(5),
            )
            .await;

        let text = pane_text(&pane);
        assert!(text.contains("user-message-B"), "{text}");
        assert!(!text.contains("initial-turn-A"), "{text}");
        assert!(pending_turn(&service, "sess-term-super").await.is_none());
        assert!(disk_turn("default", "sess-term-super").is_none());
    }

    /// A send must settle supersession without waiting for a second blocking slot.
    #[test]
    #[serial_test::serial]
    fn a_terminal_send_clears_the_pending_turn_with_one_blocking_slot() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let _app_dir = crate::session::test_support::isolate_app_dir();
            let mut inst = terminal_turn_instance("sess-one-slot", "one-slot", "initial-turn-A");
            inst.source_profile = "default".into();
            crate::server::test_support::seed_instances_on_disk_for_test(
                &inst.source_profile,
                vec![inst.clone()],
            );
            let _pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
            let target = crate::tmux::test_helpers::only_pane_id(_pane.name());
            crate::tmux::test_helpers::wait_for_pane_command(&target, "cat");
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let service = state.session_service.clone();
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let sent = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                crate::server::api::sessions::send_terminal_message(
                    &service,
                    "sess-one-slot",
                    "user-message-B".to_string(),
                    false,
                    false,
                    crate::server::api::sessions::SendPane::LIVE,
                ),
            )
            .await
            .expect("the send finished instead of waiting on the blocking pool");
            assert!(
                sent.is_ok(),
                "terminal send must succeed with one blocking slot"
            );
            assert!(pending_turn(&service, "sess-one-slot").await.is_none());
            assert!(disk_turn("default", "sess-one-slot").is_none());
        });
    }

    /// A send dropped after tmux accepted the text still finishes under the
    /// profile namespace, so a profile rename cannot move the profile first.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancelled_terminal_send_keeps_the_profile_namespace_until_it_finishes() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-cancel-ns", "cancel-ns", "initial-turn-A");
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        // The clear after the typed text waits on this gate.
        let gate = service.disk_reload_guard().await;
        let sender = {
            let service = service.clone();
            tokio::spawn(async move {
                crate::server::api::sessions::send_terminal_message(
                    &service,
                    "sess-cancel-ns",
                    "user-message-B".to_string(),
                    false,
                    false,
                    crate::server::api::sessions::SendPane::LIVE,
                )
                .await
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !pane_text(&pane).contains("user-message-B") {
            assert!(std::time::Instant::now() < deadline, "{}", pane_text(&pane));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        sender.abort();
        assert!(matches!(sender.await, Err(error) if error.is_cancelled()));

        assert!(
            state.profile_namespace.try_write().is_err(),
            "the detached send released the profile namespace"
        );
        assert!(
            service
                .try_prompt_submission("sess-cancel-ns")
                .await
                .is_none(),
            "the detached send released the submission gate"
        );
        assert!(pending_turn(&service, "sess-cancel-ns").await.is_some());
        drop(gate);
        let _namespace = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            state.profile_namespace.write(),
        )
        .await
        .expect("detached send never released the profile namespace");
        assert!(pending_turn(&service, "sess-cancel-ns").await.is_none());
        assert!(disk_turn("default", "sess-cancel-ns").is_none());
    }

    /// The automatic drain holds the profile namespace through delivery and the
    /// clear, so a profile rename cannot move the profile under it.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_terminal_drain_holds_the_profile_namespace_through_delivery() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-drain-ns", "drain-ns", "run-the-nightly-task");
        inst.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        // The clear after the typed text waits on this gate.
        let gate = service.disk_reload_guard().await;
        let drain = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .drain_terminal_initial_turn_within(
                        "sess-drain-ns",
                        std::time::Duration::from_secs(10),
                    )
                    .await
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !pane_text(&pane).contains("run-the-nightly-task") {
            assert!(
                !drain.is_finished(),
                "drain finished without input: {:?}",
                pending_turn(&service, "sess-drain-ns").await
            );
            assert!(std::time::Instant::now() < deadline, "{}", pane_text(&pane));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert!(
            state.profile_namespace.try_write().is_err(),
            "the drain released the profile namespace before its bookkeeping"
        );
        drop(gate);
        drain.await.unwrap();
        assert!(pending_turn(&service, "sess-drain-ns").await.is_none());
        assert!(state.profile_namespace.try_write().is_ok());
    }

    /// An archived or snoozed session is set aside: its pending turn is
    /// neither typed nor marked failed.
    #[tokio::test]
    async fn terminal_initial_turn_skips_archived_and_snoozed_sessions() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut archived = terminal_turn_instance("sess-term-arch", "term-arch", "later");
        archived.archive();
        let mut snoozed = terminal_turn_instance("sess-term-snz", "term-snz", "later");
        snoozed.snooze(60);
        for inst in [archived, snoozed] {
            let id = inst.id.clone();
            let service = crate::server::test_support::build_test_app_state(vec![inst])
                .session_service
                .clone();
            service
                .drain_terminal_initial_turn_within(&id, std::time::Duration::from_millis(200))
                .await;
            let turn = pending_turn(&service, &id).await.expect("turn is kept");
            assert!(turn.error.is_none(), "{id}");
        }
    }

    /// An archive another process wrote to disk (`aoe archive --no-kill` keeps
    /// the pane) is honored although the cached row is still active, and the
    /// turn is delivered once the session is unarchived.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_honors_a_disk_only_archive() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-disk-arch", "disk-arch", "after-unarchive");
        inst.source_profile = "default".into();
        let mut archived = inst.clone();
        archived.archive();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![archived],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        service
            .drain_terminal_initial_turn_within("sess-disk-arch", std::time::Duration::from_secs(3))
            .await;
        assert!(!pane_text(&pane).contains("after-unarchive"));
        let turn = pending_turn(&service, "sess-disk-arch")
            .await
            .expect("turn is kept");
        assert!(turn.error.is_none());

        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        service
            .drain_terminal_initial_turn_within("sess-disk-arch", std::time::Duration::from_secs(3))
            .await;
        assert!(pending_turn(&service, "sess-disk-arch").await.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !pane_text(&pane).contains("after-unarchive") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restored delivery reaches the pane");
    }

    /// A trashed session receives nothing and records no delivery error, so
    /// restoring it delivers the turn.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_waits_out_trash_and_is_delivered_after_restore() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut trashed = terminal_turn_instance("sess-trash", "term-trash", "after-restore");
        trashed.source_profile = "default".into();
        trashed.trash();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &trashed.source_profile,
            vec![trashed.clone()],
        );
        let pane = start_terminal_pane(&trashed, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![trashed.clone()]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        service
            .drain_terminal_initial_turn_within("sess-trash", std::time::Duration::from_secs(3))
            .await;
        assert!(!pane_text(&pane).contains("after-restore"));
        let turn = pending_turn(&service, "sess-trash")
            .await
            .expect("turn is kept");
        assert!(turn.error.is_none());

        let mut restored = trashed.clone();
        restored.untrash();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &restored.source_profile,
            vec![restored.clone()],
        );
        service.instances.write().await[0] = restored;
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        service
            .drain_terminal_initial_turn_within("sess-trash", std::time::Duration::from_secs(3))
            .await;
        assert!(pending_turn(&service, "sess-trash").await.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !pane_text(&pane).contains("after-restore") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restored delivery reaches the pane");
    }

    /// A relaunch another process wrote to disk after the launch was probed
    /// (the cached row still holds the old generation) is not typed into.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_not_typed_after_a_disk_only_relaunch() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-relaunch", "term-relaunch", "old-launch-text");
        let mut relaunched = inst.clone();
        relaunched.lifecycle_generation += 1;
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![relaunched],
        );
        let pane = start_terminal_pane(&inst, READY_AGENT_SCRIPT, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        service
            .drain_terminal_initial_turn_within("sess-relaunch", std::time::Duration::from_secs(3))
            .await;

        assert!(!pane_text(&pane).contains("old-launch-text"));
        let turn = pending_turn(&service, "sess-relaunch")
            .await
            .expect("turn is kept");
        assert!(turn.error.is_none());
    }

    /// #3687: a background drain spawned from a pre-deletion snapshot must not
    /// re-create the deleted session's `prompt_locks` entry.
    ///
    /// The registry vivifies an entry per id it is asked for and only a
    /// permanent delete prunes it, so a drain claiming the raw guard after the
    /// row is gone leaves one behind for the daemon's lifetime. Both windows
    /// count: the drain that starts after the delete finished, and the one
    /// that proves existence first and then vivifies its entry after the
    /// delete's own `forget_prompt_lock` has already run.
    #[tokio::test]
    async fn drains_leave_no_prompt_lock_for_a_deleted_session() {
        use std::time::Duration;

        fn drainable(id: &str) -> Instance {
            let mut inst = Instance::new("drain-del", "/tmp/aoe-3687");
            inst.id = id.to_string();
            inst.view = crate::session::View::Structured;
            inst.status = crate::session::Status::Idle;
            inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
                text: "hello".to_string(),
                attachments: Vec::new(),
                synthesized: false,
                error: None,
                error_code: None,
                id: String::new(),
                origin: crate::daemon::PromptOrigin::Unknown,
            });
            inst
        }

        let service = crate::server::test_support::build_test_app_state(vec![
            drainable("sess-3687-a"),
            drainable("sess-3687-b"),
            drainable("sess-3687-live"),
        ])
        .session_service
        .clone();

        // Keep a surviving session's authority active so miss-GC cannot retire it.
        // Both deletion windows must return to that same held gate, not merely an empty map.
        let _live_submission = service.prompt_submission("sess-3687-live").await;
        let before = service.prompt_locks_len().await;
        assert_eq!(before, 1);

        // Window one: the delete completed before the reconciler's drain ran.
        service
            .instances
            .write()
            .await
            .retain(|i| i.id != "sess-3687-a");
        service.forget_prompt_lock("sess-3687-a").await;
        service.drain_pending_initial_turn("sess-3687-a").await;
        service.drain_queued_prompts_once("sess-3687-a").await;
        assert_eq!(
            service.prompt_locks_len().await,
            before,
            "a drain for an id that no longer exists must not vivify an entry"
        );

        // Window two.
        let mut claims = service.watch_submission_claims();
        let registry = service.prompt_locks.write().await;
        let drain = tokio::spawn({
            let service = Arc::clone(&service);
            async move { service.drain_pending_initial_turn("sess-3687-b").await }
        });
        loop {
            let claimed = tokio::time::timeout(Duration::from_secs(10), claims.recv())
                .await
                .expect("the drain must reach its submission claim")
                .expect("the tap outlives the drain");
            if claimed == "sess-3687-b" {
                break;
            }
        }
        service
            .instances
            .write()
            .await
            .retain(|i| i.id != "sess-3687-b");
        drop(registry);
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("the drain finishes once the registry is free")
            .expect("drain task must not panic");
        assert_eq!(
            service.prompt_locks_len().await,
            before,
            "an entry vivified after the delete's removal must be retired by the drain"
        );
    }

    /// Queueing a follow-up is a user gesture, so it must advance
    /// `last_accessed_at` in memory and on disk, and it must do so WITHOUT
    /// clearing a sink a peer wrote after this daemon's snapshot.
    ///
    /// Before #3465 the recency half was supplied by accident:
    /// `apply_status_intent` restamped the field on every worker-event
    /// transition, so the queued turn's Running/Idle edges kept it fresh.
    /// Dropping that stamp left the web composer's `POST /queue` path (the one
    /// it takes for a follow-up typed behind a live turn) advancing nothing, so
    /// the TUI activity column showed an actively-queued session's stale age.
    ///
    /// The sink assertion is the other half: mirroring this field with
    /// `touch_last_accessed()` instead of a monotone max would pass the recency
    /// checks and reintroduce #3465's wipe.
    #[tokio::test]
    #[serial_test::serial]
    async fn enqueueing_a_prompt_advances_recency_without_clearing_a_peer_sink() {
        use crate::session::test_support::isolate_app_dir;
        let _tmp = isolate_app_dir();
        let profile = "default";

        let stale = crate::time::Timestamp::now() - crate::time::Duration::seconds(600);
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-recency");
        inst.id = "sess-recency".to_string();
        inst.view = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        inst.last_accessed_at = Some(stale);

        // Disk carries a sink this daemon's memory has not observed, which is
        // exactly the shape #3465's wipe needs.
        let mut seed = inst.clone();
        seed.archive();
        let peer_archived_at = seed.archived_at;
        assert!(peer_archived_at.is_some());
        seed.last_accessed_at = Some(stale);
        crate::session::Storage::new_unwatched(profile)
            .unwrap()
            .update(|instances, _groups| {
                instances.push(seed);
                Ok(())
            })
            .unwrap();

        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();
        service
            .enqueue_prompt(
                "sess-recency",
                "q1".into(),
                "follow-up behind a live turn".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");

        let in_memory = service.instances.read().await[0].last_accessed_at;
        assert!(
            in_memory > Some(stale),
            "queueing is a user gesture; daemon memory must advance recency"
        );

        let on_disk = crate::session::Storage::new_unwatched(profile)
            .unwrap()
            .load()
            .unwrap();
        let row = on_disk
            .iter()
            .find(|i| i.id == "sess-recency")
            .expect("session on disk");
        assert!(
            row.last_accessed_at > Some(stale),
            "the gesture must survive a daemon restart, not just live in memory"
        );
        assert_eq!(
            row.archived_at, peer_archived_at,
            "a queued prompt is a recency advance, not a wake: it must not clear \
             a peer archive (#3465)"
        );
    }

    /// Concurrent enqueues all survive with distinct seqs, in memory and on
    /// disk. Guards review finding 8: the disk copy used to re-run the caller's
    /// closure and re-derive `seq` from whatever the file happened to hold, so
    /// racing enqueues could persist duplicate or reordered seqs.
    ///
    /// It does NOT prove the per-session persist lock. Copying a whole snapshot
    /// makes write ordering load-bearing (a stale `[a]` landing after `[a, b]`
    /// would drop `b`), and the lock exists to make that ordering guaranteed
    /// rather than incidental, but 32-way concurrency here never reordered the
    /// two `Storage::update` calls, so the lock is defensive and unproven.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn concurrent_enqueues_all_survive_to_disk() {
        use crate::session::test_support::isolate_app_dir;
        let _tmp = isolate_app_dir();
        let profile = "default";

        let mut inst = Instance::new("queue", "/tmp/aoe-queue-concurrent");
        inst.id = "sess-cc".to_string();
        inst.view = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        let seed = inst.clone();
        crate::session::Storage::new_unwatched(profile)
            .unwrap()
            .update(|instances, _groups| {
                instances.push(seed);
                Ok(())
            })
            .unwrap();
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        // Fire them together, the way two quick taps on Queue do.
        let mut tasks = Vec::new();
        for i in 0..32 {
            let svc = Arc::clone(&service);
            tasks.push(tokio::spawn(async move {
                svc.enqueue_prompt(
                    "sess-cc",
                    format!("p{i}"),
                    format!("prompt {i}"),
                    vec![],
                    None,
                    QueueSender::default(),
                )
                .await
            }));
        }
        for t in tasks {
            t.await.expect("task").expect("session exists");
        }

        let in_memory = service.queued_prompts_snapshot("sess-cc").await;
        assert_eq!(in_memory.len(), 32, "every enqueue lands in memory");
        // Seqs are unique, so the drain order is well defined.
        let mut seqs: Vec<u64> = in_memory.iter().map(|q| q.seq).collect();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), 32, "no two rows share a seq");

        let on_disk = crate::session::Storage::new_unwatched(profile)
            .unwrap()
            .load()
            .unwrap();
        let persisted = &on_disk
            .iter()
            .find(|i| i.id == "sess-cc")
            .expect("session on disk")
            .queued_prompts;
        assert_eq!(persisted.len(), 32, "every enqueue reaches disk");
        // The disk-side check is the one that fails on finding 8.
        let mut disk_seqs: Vec<u64> = persisted.iter().map(|q| q.seq).collect();
        disk_seqs.sort_unstable();
        disk_seqs.dedup();
        assert_eq!(disk_seqs.len(), 32, "no two persisted rows share a seq");
    }

    #[test]
    #[serial_test::serial]
    fn queue_persistence_cancellation_and_failure_keep_reload_ordered() {
        use std::{future::Future, task::Poll, time::Duration};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let ids = |queue: &[crate::daemon::QueuedPromptEntry]| {
                    queue.iter().map(|q| q.id.clone()).collect::<Vec<_>>()
                };
                for cancel in [true, false] {
                    let mut inst = Instance::new("queue", "/tmp/aoe-queue-terminal");
                    inst.source_profile = "default".into();
                    inst.view = crate::session::View::Structured;
                    let id = inst.id.clone();
                    let mut seed = inst.clone();
                    seed.title = "disk title".into();
                    let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
                    storage.update(|rows, _| {
                        *rows = vec![seed];
                        Ok(())
                    }).unwrap();
                    let state = crate::server::test_support::build_test_app_state(vec![inst]);
                    let service = &state.session_service;
                    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel();
                    let holder = tokio::task::spawn_blocking(move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    });
                    entered_rx.await.unwrap();
                    let mut enqueue = Some(Box::pin(service.enqueue_prompt(&id, "A".into(), "first".into(), vec![], None, QueueSender::default())));
                    std::future::poll_fn(|cx| {
                        assert!(enqueue.as_mut().unwrap().as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    }).await;
                    let read_epoch = state.mutation_epoch.load(std::sync::atomic::Ordering::SeqCst);
                    let stale = storage.load().unwrap();
                    assert!(stale[0].queued_prompts.is_empty());
                    let saved_path = storage.sessions_path().with_extension("saved");
                    let mut successor = if cancel {
                        drop(enqueue.take());
                        let mut b = Box::pin(service.enqueue_prompt(&id, "B".into(), "second".into(), vec![], None, QueueSender::default()));
                        std::future::poll_fn(|cx| {
                            assert!(b.as_mut().poll(cx).is_pending());
                            Poll::Ready(())
                        }).await;
                        Some(b)
                    } else {
                        std::fs::rename(storage.sessions_path(), &saved_path).unwrap();
                        std::fs::create_dir(storage.sessions_path()).unwrap();
                        None
                    };
                    assert_eq!(ids(&service.queued_prompts_snapshot(&id).await), ["A"], "before release, cancel={cancel}");
                    let mut sampler = Box::pin(service.disk_reload_guard());
                    std::future::poll_fn(|cx| {
                        assert!(sampler.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    }).await;
                    // Remove the exclusive waiter before polling the successor's shared claim.
                    drop(sampler);
                    release_tx.send(()).unwrap();
                    holder.await.unwrap();
                    if let Some(a) = enqueue.take() {
                        assert_eq!(tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().id, "A");
                        std::fs::remove_dir(storage.sessions_path()).unwrap();
                        std::fs::rename(&saved_path, storage.sessions_path()).unwrap();
                    }
                    let metadata = state.canonical_metadata.read().await.clone();
                    crate::server::reload::reload_state_instances_from_disk(&state, (stale).into(), vec![], crate::server::state::StatusSource::DiskOnly, read_epoch, Ok(metadata), Default::default()).await;
                    assert_eq!(ids(&service.queued_prompts_snapshot(&id).await), ["A"], "stale reload, cancel={cancel}");
                    let b = match successor.take() {
                        Some(b) => tokio::time::timeout(Duration::from_secs(10), b).await.unwrap(),
                        None => service.enqueue_prompt(&id, "B".into(), "second".into(), vec![], None, QueueSender::default()).await,
                    }.unwrap();
                    assert_eq!(b.seq, 1);
                    let guard = tokio::time::timeout(Duration::from_secs(10), service.disk_reload_guard()).await.unwrap();
                    let epoch = state.mutation_epoch.load(std::sync::atomic::Ordering::SeqCst);
                    let fresh = storage.load().unwrap();
                    assert_eq!(ids(&fresh[0].queued_prompts), ["A", "B"]);
                    let metadata = state.canonical_metadata.read().await.clone();
                    drop(guard);
                    crate::server::reload::reload_state_instances_from_disk(&state, (fresh).into(), vec![], crate::server::state::StatusSource::DiskOnly, epoch, Ok(metadata), Default::default()).await;
                    let memory = state.instances.read().await;
                    assert_eq!(ids(&memory[0].queued_prompts), ["A", "B"]);
                    assert_eq!(memory[0].title, "disk title", "fresh reload must apply, cancel={cancel}");
                    eprintln!("cancel={cancel}: pending sampler excluded; stale reload rejected; fresh reload applied; memory/disk=[A,B]");
                }
            });
    }

    #[test]
    #[serial_test::serial]
    fn reload_during_queue_persistence_keeps_acknowledged_prompts() {
        use std::{future::Future, task::Poll, time::Duration};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let contents = |queue: &[crate::daemon::QueuedPromptEntry]| {
                    queue.iter().map(|q| (q.id.clone(), q.seq)).collect::<Vec<_>>()
                };
                let mut outcomes = Vec::new();
                for apply_before_completion in [true, false] {
                    let _app_dir = crate::session::test_support::isolate_app_dir();
                    let mut inst = Instance::new("reload-queue", "/tmp/aoe-reload-queue");
                    inst.source_profile = "default".into();
                    inst.view = crate::session::View::Structured;
                    let id = inst.id.clone();
                    let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
                    storage.update(|rows, _| {
                        *rows = vec![inst.clone()];
                        Ok(())
                    }).unwrap();
                    let outside = tempfile::tempdir().unwrap();
                    let root = crate::session::get_profile_dir_path("default").unwrap()
                        .parent().unwrap().to_path_buf();
                    std::os::unix::fs::symlink(outside.path(), root.join("external-old")).unwrap();
                    let alias_path = outside.path().join("sessions.json");
                    let mut alias = Instance::new("alias accepted", "/tmp/aoe-reload-alias");
                    std::fs::write(&alias_path, serde_json::to_vec(std::slice::from_ref(&alias)).unwrap()).unwrap();
                    let state = crate::server::test_support::build_test_app_state(vec![inst]);
                    crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                    storage.update(|rows, _| {
                        rows[0].title = "canonical sampled".into();
                        Ok(())
                    }).unwrap();
                    alias.title = "alias sampled".into();
                    std::fs::write(&alias_path, serde_json::to_vec(std::slice::from_ref(&alias)).unwrap()).unwrap();
                    std::fs::rename(root.join("external-old"), root.join("external-new")).unwrap();
                    let unreadable = crate::session::get_profile_dir("unreadable").unwrap();
                    std::fs::write(unreadable.join("sessions.json"), b"[").unwrap();
                    let service = &state.session_service;
                    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel();
                    // Occupy the only blocking thread before the queue writer can run.
                    let holder = tokio::task::spawn_blocking(move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    });
                    entered_rx.await.unwrap();
                    let submission = service.prompt_submission(&id).await;
                    let mut enqueue = Box::pin(service.enqueue_prompt(&id, "A".into(), "first".into(), vec![], None, QueueSender::default()));
                    std::future::poll_fn(|cx| {
                        assert!(enqueue.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    }).await;
                    let read_epoch = state.mutation_epoch.load(std::sync::atomic::Ordering::SeqCst);
                    let (fresh, fresh_metadata) = crate::server::reload::load_profiles_for_reload(&state.file_watch);
                    assert_eq!(contents(&service.queued_prompts_snapshot(&id).await), [("A".into(), 0)]);
                    assert!(fresh.instances[0].queued_prompts.is_empty());
                    assert_eq!(fresh.instances[0].title, "canonical sampled");
                    assert_eq!(fresh.cache.alias_only_instances[0].title, "alias sampled");
                    assert_eq!(fresh.cache.alias_only_instances[0].source_profile, "external-new");
                    assert!(fresh.cache.health.unreadable_profiles.contains("unreadable"));
                    assert_eq!(fresh.cache.inventory.iter().map(|profile| profile.name.as_str()).collect::<Vec<_>>(), ["default", "external-new", "unreadable"]);
                    let mut reload = Box::pin(crate::server::reload::reload_state_instances_from_disk(&state, fresh, vec![], crate::server::state::StatusSource::DiskOnly, read_epoch, fresh_metadata, Default::default()));
                    let applied = if apply_before_completion {
                        std::future::poll_fn(|cx| Poll::Ready(reload.as_mut().poll(cx).is_ready())).await
                    } else {
                        false
                    };
                    let during = contents(&service.queued_prompts_snapshot(&id).await);
                    release_tx.send(()).unwrap();
                    holder.await.unwrap();
                    let a = tokio::time::timeout(Duration::from_secs(10), enqueue).await.unwrap().unwrap();
                    assert_eq!(a.id, "A");
                    assert_eq!(contents(&storage.load().unwrap()[0].queued_prompts), [("A".into(), 0)]);
                    drop(submission);
                    if !applied {
                        tokio::time::timeout(Duration::from_secs(10), reload).await.unwrap();
                    }
                    {
                        let rows = state.instances.read().await;
                        let cache = state.runtime_read_cache.read().unwrap();
                        assert_eq!(rows[0].title, "reload-queue", "stale canonical row must not publish");
                        assert_eq!(contents(&rows[0].queued_prompts), [("A".into(), 0)]);
                        assert_eq!(cache.alias_only_instances[0].title, "alias accepted");
                        assert_eq!(cache.alias_only_instances[0].source_profile, "external-old");
                        assert!(!cache.health.enumeration_failed);
                        assert!(cache.health.unreadable_profiles.is_empty());
                        assert_eq!(cache.inventory.iter().map(|profile| profile.name.as_str()).collect::<Vec<_>>(), ["default", "external-old"]);
                    }
                    let _submission = service.prompt_submission(&id).await;
                    service.enqueue_prompt(&id, "B".into(), "second".into(), vec![], None, QueueSender::default()).await.unwrap();
                    let snapshot_guard = service.disk_reload_guard().await;
                    let epoch = state.mutation_epoch.load(std::sync::atomic::Ordering::SeqCst);
                    let (fresh, fresh_metadata) = crate::server::reload::load_profiles_for_reload(&state.file_watch);
                    drop(snapshot_guard);
                    crate::server::reload::reload_state_instances_from_disk(&state, fresh, vec![], crate::server::state::StatusSource::DiskOnly, epoch, fresh_metadata, Default::default()).await;
                    {
                        let rows = state.instances.read().await;
                        let cache = state.runtime_read_cache.read().unwrap();
                        assert_eq!(rows[0].title, "canonical sampled", "following reload must publish");
                        assert_eq!(cache.alias_only_instances[0].title, "alias sampled");
                        assert_eq!(cache.alias_only_instances[0].source_profile, "external-new");
                        assert!(!cache.health.enumeration_failed);
                        assert_eq!(cache.health.unreadable_profiles, std::collections::HashSet::from(["unreadable".to_owned()]));
                        assert_eq!(cache.inventory.iter().map(|profile| profile.name.as_str()).collect::<Vec<_>>(), ["default", "external-new", "unreadable"]);
                    }
                    assert!(matches!(*state.canonical_health.read().await, crate::daemon::RuntimeHealth::Degraded { .. }));
                    let snapshot = state.runtime.publish(&state).await.unwrap();
                    assert!(!snapshot.value.contents.capabilities.mutations);
                    let memory = contents(&service.queued_prompts_snapshot(&id).await);
                    let disk = contents(&storage.load().unwrap()[0].queued_prompts);
                    eprintln!("apply_before_completion={apply_before_completion}, captured_epoch={read_epoch}, during={during:?}, memory={memory:?}, disk={disk:?}");
                    outcomes.push((apply_before_completion, during, memory, disk));
                }
                for (before, during, memory, disk) in outcomes {
                    assert_eq!(during, [("A".into(), 0)], "during persistence, before={before}");
                    assert_eq!(memory, [("A".into(), 0), ("B".into(), 1)], "memory, before={before}");
                    assert_eq!(disk, [("A".into(), 0), ("B".into(), 1)], "disk, before={before}");
                }
            });
    }

    /// A disk reload whose snapshot predates an in-memory row change must not
    /// replace that change with the stale disk row.
    #[tokio::test]
    async fn a_stale_disk_reload_keeps_in_memory_row_changes() {
        use crate::session::PendingInitialTurn;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let pending = || PendingInitialTurn {
            text: "resume".into(),
            attachments: vec![],
            synthesized: true,
            error: None,
            error_code: None,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        type Mutate = fn(Arc<SessionService>) -> futures_util::future::BoxFuture<'static, ()>;
        type Check = fn(&Instance) -> bool;
        let cases: [(&str, Option<PendingInitialTurn>, bool, Mutate, Check); 4] = [
            (
                "enqueue",
                None,
                false,
                |s| {
                    Box::pin(async move {
                        s.enqueue_prompt(
                            "s",
                            "p".into(),
                            "t".into(),
                            vec![],
                            None,
                            QueueSender::default(),
                        )
                        .await;
                    })
                },
                |i| i.queued_prompts.len() == 1,
            ),
            (
                "set pending turn",
                None,
                false,
                |s| {
                    Box::pin(async move {
                        s.set_pending_initial_turn(
                            "s",
                            "r".into(),
                            vec![],
                            crate::daemon::PromptOrigin::Unknown,
                        )
                        .await
                    })
                },
                |i| i.pending_initial_turn.is_some(),
            ),
            (
                "clear pending turn",
                Some(pending()),
                false,
                |s| Box::pin(async move { s.clear_pending_initial_turn("s").await }),
                |i| i.pending_initial_turn.is_none(),
            ),
            (
                "prompt wakes a dormant session",
                None,
                true,
                |s| {
                    Box::pin(async move {
                        s.touch_and_wake_on_prompt("s", false).await;
                    })
                },
                |i| !i.is_idle_dormant(),
            ),
        ];
        for (name, pending_turn, dormant, mutate, check) in cases {
            let mut inst = Instance::new("race", "/tmp/aoe-reload-race");
            inst.id = "s".to_string();
            inst.view = crate::session::View::Structured;
            inst.source_profile = "default".into();
            crate::server::test_support::select_retained_for_test(&mut inst);
            inst.pending_initial_turn = pending_turn;
            inst.idle_dormant_since = dormant.then(crate::time::Timestamp::now);
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    *rows = vec![inst.clone()];
                    Ok(())
                })
                .unwrap();
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let read_epoch = state
                .mutation_epoch
                .load(std::sync::atomic::Ordering::SeqCst);
            let metadata = state.canonical_metadata.read().await.clone();

            mutate(Arc::clone(&state.session_service)).await;
            crate::server::reload::reload_state_instances_from_disk(
                &state,
                vec![inst].into(),
                vec![],
                crate::server::state::StatusSource::DiskOnly,
                read_epoch,
                Ok(metadata),
                std::collections::HashMap::new(),
            )
            .await;

            assert!(check(&state.instances.read().await[0]), "{name}");
        }
    }

    /// A peer write is what counts: the canonical check sees an ignore the watcher has not
    /// delivered to the in-memory snapshot yet.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_peer_ignore_is_visible_to_the_canonical_check() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut managed = Instance::new("peer-ignored", "/tmp/aoe-peer-ignored");
        managed.id = "peer-ignored".into();
        managed.source_profile = "default".into();
        managed.parent_session_id = Some("manager".into());
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![managed.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![managed.clone()]);
        let service = state.session_service.clone();
        assert!(!service.is_ignored_on_disk("peer-ignored").await.unwrap());

        let mut ignored = managed;
        ignored.ignore();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![ignored]);
        assert!(service.is_ignored_on_disk("peer-ignored").await.unwrap());
        assert!(
            !state.instances.read().await[0].is_ignored(),
            "the snapshot was never refreshed, so the check above read the store"
        );
    }

    /// Input accepted while the snapshot still shows the row unignored clears a peer's
    /// Ignore: the snapshot lags the commit, so the store decides.
    #[tokio::test]
    #[serial_test::serial]
    async fn direct_input_clears_an_ignore_the_snapshot_has_not_seen() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut managed = Instance::new("peer-typed", "/tmp/aoe-peer-typed");
        managed.id = "peer-typed".into();
        managed.source_profile = "default".into();
        managed.parent_session_id = Some("manager".into());
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![managed.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![managed.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let service = state.session_service.clone();
        let bound = crate::session::Storage::open_reference("default").unwrap();
        let expected = crate::daemon::NativePreparationIdentity::from_instance(
            &managed,
            bound.bound_profile_identity().unwrap(),
        );

        // A peer commits the ignore; this daemon's snapshot still shows the row live.
        let mut ignored = managed;
        ignored.ignore();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![ignored]);
        assert!(!state.instances.read().await[0].is_ignored());

        service
            .touch_after_direct_input("peer-typed".into(), expected)
            .await
            .unwrap();

        assert!(
            !service.is_ignored_on_disk("peer-typed").await.unwrap(),
            "accepted input must clear the canonical marker"
        );
    }

    /// Typing in an open pane is user input, so it clears Ignore on a row that can still
    /// start; an archived row keeps the marker that its archive outranks.
    #[tokio::test]
    #[serial_test::serial]
    async fn direct_input_clears_ignore_only_on_a_startable_row() {
        let _home = crate::session::test_support::isolate_app_dir();
        let cases = [("live", false, false), ("sunk", true, true)];
        for (id, archived, still_ignored) in cases {
            let mut row = Instance::new(id, "/tmp/aoe-direct-input");
            row.id = id.into();
            row.source_profile = "default".into();
            row.parent_session_id = Some("manager".into());
            if archived {
                row.archive();
            }
            row.ignore();
            let stored = crate::session::Storage::new_unwatched("default").unwrap();
            stored
                .update(|rows, _| {
                    rows.retain(|row| row.id != id);
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            let bound = crate::session::Storage::open_reference("default").unwrap();
            let expected = crate::daemon::NativePreparationIdentity::from_instance(
                &row,
                bound.bound_profile_identity().unwrap(),
            );
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            state
                .session_service
                .touch_after_direct_input(id.into(), expected)
                .await
                .unwrap();

            let rows = stored.load().unwrap();
            let written = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(written.is_ignored(), still_ignored, "{id}");
            assert!(written.last_accessed_at.is_some(), "{id}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_prompt_wake_consumes_only_the_retired_native_stop_observation() {
        use crate::session::{LifecycleOperation, Status, Storage, View};
        for case in ["no_revive", "resume", "newer_stop"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new(case, project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            row.status = Status::Stopped;
            row.mark_idle_dormant();
            let observed = row
                .try_acquire_lifecycle_reservation(
                    LifecycleOperation::Stop,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    crate::time::Timestamp::now(),
                )
                .unwrap();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let _submission = state.session_service.prompt_submission(&row.id).await;
            let reservation = state
                .acp_supervisor
                .reserve_spawn(
                    &row.id,
                    crate::acp::supervisor::ResumeKind::SpawnFirst,
                    crate::process::worker_registry::ResumeAuthority::Automatic,
                )
                .await
                .unwrap();
            let lease = reservation.lease().clone();
            let storage = Storage::open_unwatched("default").unwrap();
            if case == "no_revive" {
                let before = std::fs::read(storage.sessions_path()).unwrap();
                let outcome = state
                    .session_service
                    .touch_and_wake_on_prompt(&row.id, true)
                    .await;
                assert!(!matches!(outcome, PromptTouch::Touched { .. }));
                assert!(!state.acp_supervisor.test_cancel_requested(&lease));
                assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
                drop(reservation);
                continue;
            }
            let service = state.session_service.clone();
            let id = row.id.clone();
            let wake =
                tokio::spawn(async move { service.touch_and_wake_on_prompt(&id, false).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !state.acp_supervisor.test_cancel_requested(&lease) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let before_retirement = storage.load().unwrap().remove(0);
            assert_eq!(before_retirement.status, Status::Stopped);
            assert_eq!(before_retirement.lifecycle_generation, observed);
            assert!(before_retirement.is_idle_dormant());
            let newer = if case == "newer_stop" {
                Some(
                    storage
                        .update(|rows, _| {
                            let row = &mut rows[0];
                            row.release_lifecycle_reservation_if_owned(
                                LifecycleOperation::Stop,
                                observed,
                            );
                            let newer = row.try_acquire_lifecycle_reservation(
                                LifecycleOperation::Stop,
                                Instance::LIFECYCLE_RESERVATION_TTL,
                                crate::time::Timestamp::now(),
                            )?;
                            row.status = Status::Stopped;
                            row.mark_idle_dormant();
                            Ok(newer)
                        })
                        .unwrap(),
                )
            } else {
                None
            };
            let memory_before = serde_json::to_value(&state.instances.read().await[0]).unwrap();
            let disk_before = std::fs::read(storage.sessions_path()).unwrap();
            let stop_before = crate::process::worker_registry::stop_intent(&row.id).unwrap();
            let mut status_rx = state.status_tx.subscribe();
            drop(reservation);
            state.acp_supervisor.retry_pending_teardowns().await;
            let outcome = wake.await.unwrap();
            let stored = storage.load().unwrap().remove(0);
            if let Some(newer) = newer {
                assert!(
                    !matches!(outcome, PromptTouch::Touched { .. }),
                    "a newer native Stop cannot authorize the old wake"
                );
                assert_eq!(
                    serde_json::to_value(&state.instances.read().await[0]).unwrap(),
                    memory_before
                );
                assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), disk_before);
                assert_eq!(
                    crate::process::worker_registry::stop_intent(&row.id).unwrap(),
                    stop_before
                );
                assert!(status_rx.try_recv().is_err());
                assert_eq!(stored.lifecycle_generation, newer);
                assert_eq!(stored.status, Status::Stopped);
                assert!(stored.is_idle_dormant());
            } else {
                let PromptTouch::Touched {
                    idle_dormant,
                    resume_reservation: Some(reservation),
                } = outcome
                else {
                    panic!("the retired native stop must yield its exact resume reservation");
                };
                assert!(idle_dormant);
                assert!(stored.lifecycle_generation > observed);
                assert_eq!(stored.status, Status::Idle);
                assert!(!stored.is_idle_dormant());
                let storage = Storage::open_unwatched("default").unwrap();
                let native_scope =
                    crate::acp::state::NativeObservationScope::capture(&stored, &storage).unwrap();
                let admission = crate::acp::supervisor::LaunchAdmission {
                    establishment: reservation.establishment.clone(),
                    store: Arc::new(storage),
                    generation: reservation.expected_lifecycle_generation.unwrap(),
                    namespace: None,
                    native_scope: Some(native_scope),
                };
                let mut child = crate::acp::supervisor::with_durable_launch(
                    Some(admission),
                    row.id.clone(),
                    || {
                        std::process::Command::new("true").spawn().map_err(|error| {
                            crate::acp::acp_client::AcpError::Spawn(error.to_string())
                        })
                    },
                )
                .await
                .unwrap();
                assert!(child.wait().unwrap().success());
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stopped_prompt_without_dormancy_launches_its_existing_reservation_once() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stopped-without-dormancy", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        row.acp_session_id = Some("retain-the-native-conversation".into());
        row.status = crate::session::Status::Stopped;
        assert!(row.idle_dormant_since.is_none());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row.clone()],
            launcher,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let _submission = state.session_service.prompt_submission(&row.id).await;
        let PromptTouch::Touched {
            idle_dormant,
            resume_reservation,
        } = state
            .session_service
            .touch_and_wake_on_prompt(&row.id, false)
            .await
        else {
            panic!("the stopped native row must prepare its explicit resume");
        };
        assert!(!idle_dormant);
        assert!(resume_reservation.is_some());
        assert!(
            state.acp_supervisor.is_running(&row.id).await,
            "the admitted construction already counts as coming up"
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.session_service.send_turn(
                &SessionCaller::User,
                &row.id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    resume_reservation,
                    text: "one explicit wake",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                    origin_session: None,
                    no_revive: false,
                },
            ),
        )
        .await
        .unwrap();
        assert!(
            result.is_err(),
            "the controlled launcher is a real construction failure"
        );
        assert_eq!(
            launches.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the same admitted reservation, not a second admission or an idle wait, reaches launch"
        );
        assert_eq!(
            crate::session::Storage::open_reference("default")
                .unwrap()
                .load()
                .unwrap()[0]
                .acp_session_id,
            row.acp_session_id
        );
        assert!(!state
            .acp_event_store
            .replay_from(&row.id, 0)
            .expect("read retained events")
            .iter()
            .any(|stored| matches!(
                stored.event.as_ref(),
                crate::acp::Event::UserPromptSent { .. }
            )));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_touch_refuses_persisted_blocks_without_a_replica_wake() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        for reason in [
            "archived",
            "trashed",
            "ignored",
            "no_revive",
            "unfinished",
            "superseded",
        ] {
            let mut visible = Instance::new("prompt-wake", "/tmp/aoe-prompt-wake");
            visible.source_profile = "default".into();
            visible.view = crate::session::View::Structured;
            visible.idle_dormant_since = Some(crate::time::Timestamp::now());
            let mut persisted = visible.clone();
            match reason {
                "archived" => persisted.archive(),
                "trashed" => persisted.trash(),
                "ignored" => persisted.ignore(),
                "unfinished" => persisted.status = crate::session::Status::Creating,
                "superseded" => persisted.lifecycle_generation += 1,
                _ => {}
            }
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    *rows = vec![persisted];
                    Ok(())
                })
                .unwrap();
            let state = crate::server::test_support::build_test_app_state(vec![visible.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let memory_before = serde_json::to_value(&visible).unwrap();
            let disk_before = std::fs::read(storage.sessions_path()).unwrap();
            let mut status_rx = state.status_tx.subscribe();
            let outcome = if reason == "ignored" {
                state
                    .session_service
                    .touch_and_wake_on_prompt_refusing_ignored(&visible.id, false)
                    .await
            } else {
                state
                    .session_service
                    .touch_and_wake_on_prompt(&visible.id, reason == "no_revive")
                    .await
            };
            match reason {
                "archived" => assert!(matches!(
                    outcome,
                    PromptTouch::Blocked(crate::session::StartBlocked::Archived)
                )),
                "trashed" => assert!(matches!(
                    outcome,
                    PromptTouch::Blocked(crate::session::StartBlocked::Trashed)
                )),
                "ignored" => assert!(matches!(outcome, PromptTouch::Ignored)),
                "no_revive" => assert!(matches!(outcome, PromptTouch::RevivalRefused)),
                _ => assert!(matches!(outcome, PromptTouch::WorkerNotReady)),
            }
            assert_eq!(
                serde_json::to_value(&state.instances.read().await[0]).unwrap(),
                memory_before,
                "{reason}"
            );
            assert_eq!(
                std::fs::read(storage.sessions_path()).unwrap(),
                disk_before,
                "{reason}"
            );
            assert!(status_rx.try_recv().is_err(), "{reason}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_prompt_touch_commit_does_not_wake_the_replica() {
        use std::os::unix::fs::PermissionsExt;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut instance = Instance::new("failed-prompt-wake", "/tmp/aoe-failed-prompt-wake");
        instance.source_profile = "default".into();
        instance.view = crate::session::View::Structured;
        instance.idle_dormant_since = Some(crate::time::Timestamp::now());
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|rows, _| {
                *rows = vec![instance.clone()];
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        // Existing exclusion files remain accessible; replacing the row file must fail.
        drop(crate::session::acquire_session_identity_lock().unwrap());
        drop(crate::session::acquire_session_title_lock(&instance.id).unwrap());
        drop(
            storage
                .acquire_instance_lifecycle_lock(&instance.id)
                .unwrap(),
        );
        drop(storage.acquire_write_transition().unwrap());
        let directory = storage.sessions_path().parent().unwrap();
        let permissions = std::fs::metadata(directory).unwrap().permissions();
        let memory_before = serde_json::to_value(&instance).unwrap();
        let disk_before = std::fs::read(storage.sessions_path()).unwrap();
        let stop_before = crate::process::worker_registry::stop_intent(&instance.id).unwrap();
        let mut status_rx = state.status_tx.subscribe();
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = state
            .session_service
            .touch_and_wake_on_prompt(&instance.id, false)
            .await;
        std::fs::set_permissions(directory, permissions).unwrap();
        assert!(
            !matches!(outcome, PromptTouch::Touched { .. }),
            "a failed native commit cannot accept the prompt wake"
        );
        assert_eq!(
            crate::process::worker_registry::stop_intent(&instance.id).unwrap(),
            stop_before
        );
        assert_eq!(
            serde_json::to_value(&state.instances.read().await[0]).unwrap(),
            memory_before
        );
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), disk_before);
        assert!(status_rx.try_recv().is_err());
    }

    /// #5253: the row and the continuation's removal reach disk in one write, so a restart
    /// cannot recover both. A plain enqueue leaves the continuation alone.
    #[tokio::test]
    async fn superseding_enqueue_drops_the_continuation_in_the_same_write() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-supersede".to_string();
        inst.view = crate::session::View::Structured;
        inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
            error: None,
            error_code: None,
            text: "continuation".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
        });
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        let profile = state.instances.read().await[0].source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &profile,
            vec![state.instances.read().await[0].clone()],
        );
        let on_disk = || {
            crate::server::test_support::load_instances_from_disk_for_test(&profile)
                .into_iter()
                .find(|i| i.id == "sess-supersede")
                .expect("row on disk")
        };

        service
            .enqueue_prompt(
                "sess-supersede",
                "a".into(),
                "plain".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");
        assert!(on_disk().pending_initial_turn.is_some());

        service
            .enqueue_prompt_superseding_continuation(
                "sess-supersede",
                "b".into(),
                "fresh".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");
        let row = on_disk();
        assert!(row.pending_initial_turn.is_none());
        assert_eq!(row.queued_prompts.len(), 2);
    }

    /// The disk clear follows the caller's intent, not what memory held: a continuation that
    /// only the disk row still has (an earlier clear failed) is dropped too.
    #[tokio::test]
    async fn superseding_enqueue_clears_a_continuation_only_the_disk_holds() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-disk-only".to_string();
        inst.view = crate::session::View::Structured;
        inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
            error: None,
            error_code: None,
            text: "continuation".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
        });
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let profile = state.instances.read().await[0].source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &profile,
            vec![state.instances.read().await[0].clone()],
        );
        state.instances.write().await[0].pending_initial_turn = None;

        state
            .session_service
            .enqueue_prompt_superseding_continuation(
                "sess-disk-only",
                "a".into(),
                "fresh".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("persisted")
            .expect("session exists");
        let row = crate::server::test_support::load_instances_from_disk_for_test(&profile)
            .into_iter()
            .find(|i| i.id == "sess-disk-only")
            .expect("row on disk");
        assert!(row.pending_initial_turn.is_none());
    }

    /// A write that fails is reported and undone: the prompt is not left queued only in
    /// memory, and the continuation is still there to be delivered.
    #[cfg(unix)]
    #[tokio::test]
    async fn superseding_enqueue_that_cannot_persist_is_undone() {
        use std::os::unix::fs::PermissionsExt;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let seeded = crate::session::PendingInitialTurn {
            error: None,
            error_code: None,
            text: "continuation".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-undo".to_string();
        inst.view = crate::session::View::Structured;
        inst.pending_initial_turn = Some(seeded.clone());
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let profile = state.instances.read().await[0].source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &profile,
            vec![state.instances.read().await[0].clone()],
        );
        let dir = crate::session::Storage::new_unwatched(&profile)
            .expect("storage")
            .sessions_path()
            .parent()
            .expect("sessions dir")
            .to_path_buf();
        let original = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = state
            .session_service
            .enqueue_prompt_superseding_continuation(
                "sess-undo",
                "a".into(),
                "fresh".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await;

        std::fs::set_permissions(&dir, original).unwrap();
        assert!(result.is_err(), "the failed write must be reported");
        let inst = state.instances.read().await[0].clone();
        assert!(inst.queued_prompts.is_empty());
        assert_eq!(inst.pending_initial_turn, Some(seeded));
    }

    /// The undo belongs to the blocking writer, so a caller dropped while the write is
    /// parked behind the storage lock still gets its memory restored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_superseding_enqueue_is_still_undone() {
        use std::os::unix::fs::PermissionsExt;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let seeded = crate::session::PendingInitialTurn {
            error: None,
            error_code: None,
            text: "continuation".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-cancel".to_string();
        inst.view = crate::session::View::Structured;
        inst.pending_initial_turn = Some(seeded.clone());
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let profile = state.instances.read().await[0].source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &profile,
            vec![state.instances.read().await[0].clone()],
        );
        let dir = crate::session::Storage::new_unwatched(&profile)
            .expect("storage")
            .sessions_path()
            .parent()
            .expect("sessions dir")
            .to_path_buf();
        // Hold the storage flock so the writer is parked after the in-memory mutation, then make
        // its write fail once released.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(crate::session::STORAGE_LOCK_FILENAME))
            .expect("storage lock file");
        fs2::FileExt::lock_exclusive(&lock).expect("hold the storage lock");
        let original = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let service = state.session_service.clone();
        let mut enqueue = Box::pin(service.enqueue_prompt_superseding_continuation(
            "sess-cancel",
            "a".into(),
            "fresh".into(),
            vec![],
            None,
            QueueSender::default(),
        ));
        let polled = futures_util::poll!(enqueue.as_mut());
        let parked = {
            let inst = state.instances.read().await;
            inst[0].queued_prompts.len() == 1 && inst[0].pending_initial_turn.is_none()
        };
        drop(enqueue);
        fs2::FileExt::unlock(&lock).expect("release the storage lock");

        let restored = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                {
                    let inst = state.instances.read().await;
                    if inst[0].queued_prompts.is_empty() && inst[0].pending_initial_turn.is_some() {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        std::fs::set_permissions(&dir, original).unwrap();
        assert!(
            polled.is_pending() && parked,
            "the writer must be parked behind the storage lock, mutation applied, when the caller is dropped"
        );
        assert!(restored.is_ok(), "the undo must run without the caller");
        assert_eq!(
            state.instances.read().await[0].pending_initial_turn,
            Some(seeded)
        );
    }

    #[tokio::test]
    async fn queue_store_enqueue_edit_remove_clear() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-q".to_string();
        inst.view = crate::session::View::Structured;
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        // Enqueue two.
        let a = service
            .enqueue_prompt(
                "sess-q",
                "a".into(),
                "first".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");
        let b = service
            .enqueue_prompt(
                "sess-q",
                "b".into(),
                "second".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");
        assert_eq!((a.seq, b.seq), (0, 1));
        let snap = service.queued_prompts_snapshot("sess-q").await;
        assert_eq!(
            snap.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );

        // Re-enqueue by the same id is an idempotent update, not a duplicate.
        let a2 = service
            .enqueue_prompt(
                "sess-q",
                "a".into(),
                "first edited".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .expect("session exists");
        assert_eq!(a2.seq, 0, "re-enqueue keeps the original seq");
        assert_eq!(service.queued_prompts_snapshot("sess-q").await.len(), 2);

        // Edit / remove / clear.
        assert_eq!(
            service
                .edit_queued_prompt("sess-q", "b".into(), "second edited".into())
                .await,
            EditQueuedOutcome::Updated
        );
        assert_eq!(
            service
                .edit_queued_prompt("sess-q", "missing".into(), "x".into())
                .await,
            EditQueuedOutcome::NotFound
        );
        // Blanking a text-only row is refused and leaves the text intact.
        for blank in ["", "   ", "\n\t "] {
            assert_eq!(
                service
                    .edit_queued_prompt("sess-q", "b".into(), blank.into())
                    .await,
                EditQueuedOutcome::WouldEmpty,
                "{blank:?}"
            );
        }
        assert_eq!(
            service
                .queued_prompts_snapshot("sess-q")
                .await
                .iter()
                .find(|q| q.id == "b")
                .map(|q| q.text.as_str()),
            Some("second edited"),
            "a refused edit must not have mutated the row"
        );
        assert!(service.remove_queued_prompt("sess-q", "a".into()).await);
        assert!(!service.remove_queued_prompt("sess-q", "a".into()).await);
        let snap = service.queued_prompts_snapshot("sess-q").await;
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].text, "second edited");
        service.clear_queued_prompts("sess-q").await;
        assert!(service.queued_prompts_snapshot("sess-q").await.is_empty());

        // A gone session is a None/no-op, never a panic.
        assert!(service
            .enqueue_prompt(
                "sess-gone",
                "z".into(),
                "x".into(),
                vec![],
                None,
                QueueSender::default()
            )
            .await
            .is_none());
    }

    /// A session sender reaches the published prompt on an immediate send and, after the
    /// queue, on a drain.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_sender_is_recorded_on_immediate_and_drained_prompts() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| {
            Box::pin(async move {
                let sent = |service: &Arc<SessionService>, id: &str| {
                    service
                        .acp_event_store
                        .replay_from(id, 0)
                        .unwrap()
                        .into_iter()
                        .find_map(|stored| match stored.event.as_ref() {
                            crate::acp::Event::UserPromptSent {
                                origin_plugin,
                                origin_session,
                                ..
                            } => Some((origin_plugin.clone(), origin_session.clone())),
                            _ => None,
                        })
                };
                let expected = (None, Some("peer-1".to_string()));
                let mut live =
                    managed_control_session(scope, "sender-immediate", "claude", None).await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                let caller = SessionCaller::Session {
                    session_id: "peer-1".into(),
                };
                service
                    .send_turn(
                        &caller,
                        &id,
                        SendTurnRequest {
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Explicit,
                            resume_reservation: None,
                            text: "hello",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            origin_session: None,
                            no_revive: false,
                            origin: crate::daemon::PromptOrigin::Mcp,
                        },
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(sent(&service, &id), Some(expected.clone()));
                assert_eq!(
                    live.next_prompt().await["params"]["prompt"][0]["text"],
                    "hello"
                );

                let mut live = managed_control_session(scope, "sender-drain", "claude", None).await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                service
                    .enqueue_prompt(
                        &id,
                        "a".into(),
                        "queued".into(),
                        vec![],
                        None,
                        QueueSender {
                            plugin: None,
                            session: Some("peer-1".into()),
                            origin: crate::daemon::PromptOrigin::Mcp,
                        },
                    )
                    .await
                    .unwrap();
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(sent(&service, &id), Some(expected));
                assert_eq!(
                    live.next_prompt().await["params"]["prompt"][0]["text"],
                    "queued"
                );
            })
        })
        .await;
    }

    /// A session-sent row drained on a plugin-created session keeps the creator's caller (mode
    /// reassertion) while the sender is still recorded.
    #[tokio::test]
    #[serial_test::serial]
    async fn draining_a_session_row_keeps_the_creator_caller() {
        use crate::acp::supervisor::test_support::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "sender-plugin", "claude", None).await;
                let id = live.id().to_owned();
                let service = live.state.session_service.clone();
                let configure = |row: &mut Instance| {
                    row.created_by_plugin = Some("cron".into());
                    row.acp_mode_id = Some("plan".into());
                };
                let mut instances = live.state.instances.write().await;
                let row = instances.iter_mut().find(|row| row.id == id).unwrap();
                crate::session::Storage::open_reference(&row.source_profile)
                    .unwrap()
                    .update(|rows, _| {
                        configure(rows.iter_mut().find(|stored| stored.id == id).unwrap());
                        Ok(())
                    })
                    .unwrap();
                configure(row);
                drop(instances);
                service
                    .enqueue_prompt(
                        &id,
                        "a".into(),
                        "queued".into(),
                        vec![],
                        None,
                        QueueSender {
                            plugin: None,
                            session: Some("peer-1".into()),
                            origin: crate::daemon::PromptOrigin::Mcp,
                        },
                    )
                    .await
                    .unwrap();
                service.drain_queued_prompts_once(&id).await;
                assert_eq!(
                    live.next_prompt().await["params"]["prompt"][0]["text"],
                    "queued"
                );
                assert_eq!(live.observed_mode().as_deref(), Some("plan"));
                let sender = service
                    .acp_event_store
                    .replay_from(&id, 0)
                    .unwrap()
                    .into_iter()
                    .find_map(|stored| match stored.event.as_ref() {
                        crate::acp::Event::UserPromptSent { origin_session, .. } => {
                            Some(origin_session.clone())
                        }
                        _ => None,
                    });
                assert_eq!(sender, Some(Some("peer-1".to_string())));
            })
        })
        .await;
    }

    #[test]
    fn queue_drain_batch_splits_on_clear_boundary() {
        use crate::daemon::QueuedPromptEntry;
        let entry = |id: &str, seq: u64, text: &str| QueuedPromptEntry {
            id: id.into(),
            seq,
            text: text.into(),
            attachments: vec![],
            created_at: "t".into(),
            origin_device: None,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        // claude's profile clears with "/clear".
        let claude = crate::acp::agent_profiles::resolve("claude");
        assert!(
            !claude.clear_aliases.is_empty(),
            "test assumes claude has a clear alias"
        );

        // A leading run of non-clear rows combines up to (not including) the
        // first clear command.
        let q = vec![
            entry("a", 0, "one"),
            entry("b", 1, "two"),
            entry("c", 2, "/clear"),
            entry("d", 3, "three"),
        ];
        let (sub, combined) = queue_drain_batch(&q, claude);
        assert_eq!(
            sub.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(combined, "one\n\ntwo");

        // A clear command at the head fires as its own turn.
        let q = vec![entry("c", 0, "/clear"), entry("a", 1, "one")];
        let (sub, combined) = queue_drain_batch(&q, claude);
        assert_eq!(sub.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["c"]);
        assert_eq!(combined, "/clear");

        // A compact command splits the batch the same way.
        let q = vec![entry("a", 0, "one"), entry("c", 1, "/compact focus")];
        let (sub, combined) = queue_drain_batch(&q, claude);
        assert_eq!(sub.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(combined, "one");
        let q = vec![entry("c", 0, "/compact"), entry("a", 1, "one")];
        let (sub, _) = queue_drain_batch(&q, claude);
        assert_eq!(sub.len(), 1);

        // No clear anywhere.
        let q = vec![
            entry("a", 0, "one"),
            entry("b", 1, ""),
            entry("c", 2, "three"),
        ];
        let (sub, combined) = queue_drain_batch(&q, claude);
        assert_eq!(sub.len(), 3);
        assert_eq!(combined, "one\n\nthree");
    }

    #[test]
    fn queue_drain_batch_never_merges_across_an_origin_boundary() {
        use crate::daemon::PromptOrigin;
        use crate::daemon::QueuedPromptEntry;
        let entry = |id: &str, seq: u64, origin: Option<&str>| QueuedPromptEntry {
            id: id.into(),
            seq,
            text: id.into(),
            attachments: vec![],
            created_at: "t".into(),
            origin_device: None,
            origin_plugin: origin.map(str::to_string),
            origin_session: None,
            origin: PromptOrigin::Unknown,
        };
        let surface = |mut e: QueuedPromptEntry, origin| {
            e.origin = origin;
            e
        };
        let profile = crate::acp::agent_profiles::resolve("claude");
        let ids = |sub: &[QueuedPromptEntry]| sub.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        let from = |mut e: QueuedPromptEntry, session: Option<&str>| {
            e.origin_session = session.map(str::to_string);
            e
        };
        let q = vec![
            from(entry("a", 0, None), Some("s1")),
            from(entry("b", 1, None), Some("s1")),
            from(entry("c", 2, None), Some("s2")),
            from(entry("d", 3, None), None),
        ];
        assert_eq!(ids(queue_drain_batch(&q, profile).0), ["a", "b"]);
        assert_eq!(ids(queue_drain_batch(&q[2..], profile).0), ["c"]);
        assert_eq!(ids(queue_drain_batch(&q[3..], profile).0), ["d"]);

        let q = vec![
            entry("a", 0, None),
            entry("b", 1, Some("cron")),
            entry("c", 2, Some("cron")),
            entry("d", 3, Some("other")),
        ];
        assert_eq!(ids(queue_drain_batch(&q, profile).0), ["a"]);
        assert_eq!(ids(queue_drain_batch(&q[1..], profile).0), ["b", "c"]);
        assert_eq!(ids(queue_drain_batch(&q[3..], profile).0), ["d"]);

        let q = vec![
            surface(entry("a", 0, None), PromptOrigin::Dashboard),
            surface(entry("b", 1, None), PromptOrigin::Dashboard),
            surface(entry("c", 2, None), PromptOrigin::Cli),
            surface(entry("d", 3, None), PromptOrigin::Unknown),
        ];
        assert_eq!(ids(queue_drain_batch(&q, profile).0), ["a", "b"]);
        assert_eq!(ids(queue_drain_batch(&q[2..], profile).0), ["c"]);
        assert_eq!(ids(queue_drain_batch(&q[3..], profile).0), ["d"]);
    }

    #[tokio::test]
    async fn plugin_message_caller_reaches_any_session_but_a_plugin_caller_stays_owner_gated() {
        let mut foreign = Instance::new("user-owned", "/tmp/aoe-msg-caller");
        foreign.id = "sess-foreign".to_string();
        let state = crate::server::test_support::build_test_app_state(vec![foreign]);
        let service = state.session_service.clone();
        let message = SessionCaller::PluginMessage {
            plugin_id: "cron".to_string(),
        };
        let owner = SessionCaller::Plugin {
            plugin_id: "cron".to_string(),
        };
        let session = SessionCaller::Session {
            session_id: "sess-peer".to_string(),
        };
        assert_eq!(service.admits_turn(&message, "sess-foreign").await, Ok(()));
        assert_eq!(service.admits_turn(&session, "sess-foreign").await, Ok(()));
        assert_eq!(
            service.admits_turn(&owner, "sess-foreign").await,
            Err(TurnAdmissionError::NotOwner)
        );
        assert_eq!(
            service.admits_turn(&message, "missing").await,
            Err(TurnAdmissionError::SessionNotFound)
        );
    }

    /// A turn for a stopped sandbox that needs the login is refused before any
    /// resume, and the session is held under the caller's origin.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_send_turn_refuses_before_resume() {
        use crate::server::sandbox_login::LaunchOrigin;
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let cases = [
            (SessionCaller::User, LaunchOrigin::Interactive),
            (
                SessionCaller::PluginMessage {
                    plugin_id: "cron".to_string(),
                },
                LaunchOrigin::Unattended,
            ),
        ];
        for (n, (caller, origin)) in cases.into_iter().enumerate() {
            let id = &format!("sess-login-turn-{n}");
            let mut row = Instance::new("login", "/tmp/aoe-login-turn");
            row.id = id.to_string();
            row.view = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
            let service = &state.session_service;

            let result = service
                .send_turn(
                    &caller,
                    id,
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await;

            assert!(
                matches!(result, Err(SendTurnError::LoginRequired(_))),
                "{caller:?}"
            );
            assert_eq!(service.sandbox_login.held_origin(id), Some(origin));
            let published: Vec<String> = state
                .acp_event_store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .map(|stored| match stored.event.as_ref() {
                    crate::acp::Event::AgentStartupError { message, .. } => message.clone(),
                    other => format!("unexpected {other:?}"),
                })
                .collect();
            assert_eq!(
                published,
                [crate::session::test_support::login_required("claude").to_string()],
                "{caller:?}: no resume started, so only the login guidance was published"
            );
            assert_eq!(
                service.acp_supervisor.worker_state(id).await,
                crate::daemon::AcpWorkerState::Absent
            );
        }
        assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default(), "");
    }

    /// A session that runs its own command for the tool waits on that command's file: the
    /// startup error it publishes carries the `command` the recovery needs, so the dashboard
    /// logs in what the message says.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_send_turn_publishes_the_command_its_recovery_needs() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let id = "sess-login-command";
        let mut row = Instance::new("personal", "/tmp/aoe-login-command");
        row.id = id.to_string();
        row.view = crate::session::View::Structured;
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        crate::session::config::update_config(|c| {
            c.session
                .custom_agents
                .insert("personal".to_string(), "codex".to_string());
            c.session
                .agent_config_dir
                .insert("personal".to_string(), "~/.claude-personal".to_string());
        })
        .unwrap();
        row.tool = "personal".to_string();
        row.command = "claude".to_string();
        crate::server::test_support::select_retained_for_test(&mut row);
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let service = &state.session_service;

        let result = service
            .send_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    text: "hi",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                    origin_session: None,
                    no_revive: false,
                },
            )
            .await;

        let Err(SendTurnError::LoginRequired(blocked)) = result else {
            panic!("the launch is held");
        };
        assert_eq!(blocked.command.as_deref(), Some("claude"));
        let events = state.acp_event_store.replay_from(id, 0).unwrap();
        let [stored] = events.as_slice() else {
            panic!("expected one startup error, got {events:?}");
        };
        let crate::acp::Event::AgentStartupError { message, cause, .. } = stored.event.as_ref()
        else {
            panic!("expected one startup error, got {events:?}");
        };
        assert_eq!(*message, blocked.to_string());
        assert_eq!(
            *cause,
            Some(crate::acp::state::StartupCause::SandboxLoginRequired {
                command: Some("claude".to_string()),
                profile: Some(crate::session::config::effective_profile("")),
            })
        );
    }

    /// On Apple Container the helper cannot run, so a turn that needs the login is refused
    /// by the launch, not held: no hold record (so no push and no kept-message episode),
    /// the refusal is the session's startup error, and the container runtime is never reached.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_apple_container_send_turn_is_refused_not_held() {
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let id = "sess-login-apple";
        let mut row = Instance::new("login", "/tmp/aoe-login-apple");
        row.id = id.to_string();
        row.view = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut row);
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime =
                crate::session::config::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let service = &state.session_service;

        let result = service
            .send_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    text: "hi",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_session: None,
                    no_revive: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            )
            .await;

        assert!(
            !matches!(result, Ok(_) | Err(SendTurnError::LoginRequired(_))),
            "the launch is refused"
        );
        assert!(!service.sandbox_login.is_held(id));
        let refusal = crate::session::SandboxLoginUnsupported.to_string();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let published = state.acp_event_store.replay_from(id, 0).unwrap().into_iter().any(
                    |stored| matches!(stored.event.as_ref(), crate::acp::Event::AgentStartupError { message, .. } if message.contains(&refusal)),
                );
                if published {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the refusal is the session's startup error");
        assert!(!service.sandbox_login.is_held(id), "still no hold");
        assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default(), "");
    }

    /// `host_seed` mode and a sandboxed session of an agent without a login resume as before: no hold, and the
    /// launch reaches the container runtime.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_send_turn_resumes_outside_the_gate() {
        for case in ["host_seed", "codex"] {
            let home = crate::session::test_support::isolate_app_dir();
            let (_runtime, calls) =
                crate::session::test_support::failing_container_runtime(home.path());
            let id = &format!("sess-login-free-{case}");
            let mut row = Instance::new("login", "/tmp/aoe-login-free");
            row.id = id.to_string();
            row.view = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            if case == "host_seed" {
                crate::session::config::update_config(|c| {
                    c.sandbox.shared_credential =
                        crate::session::config::SharedCredentialMode::HostSeed;
                })
                .unwrap();
            } else {
                row.tool = "codex".to_string();
            }
            let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
            let service = &state.session_service;

            let result = service
                .send_turn(
                    &SessionCaller::PluginMessage {
                        plugin_id: "cron".to_string(),
                    },
                    id,
                    SendTurnRequest {
                        resume_reservation: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await;

            assert!(
                !matches!(result, Ok(_) | Err(SendTurnError::LoginRequired(_))),
                "{case}: the fake runtime fails the resume"
            );
            assert!(!service.sandbox_login.is_held(id), "{case}");
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while std::fs::read_to_string(&calls)
                    .unwrap_or_default()
                    .is_empty()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: the resume reached the container runtime"));
        }
    }

    #[tokio::test]
    async fn sidebar_status_at_folds_only_the_tail_and_replays_behind_frames() {
        use crate::acp::state::test_support::{prompt, stopped};
        use crate::session::Status;

        let id = "sidebar-tail";
        let mut inst = Instance::new("sidebar-tail", "/tmp/aoe-sidebar-tail");
        inst.id = id.to_string();
        inst.view = crate::session::View::Structured;
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let at = crate::time::Timestamp::now().as_millis();
        let store = &state.acp_event_store;
        let service = &state.session_service;
        let first = prompt("go");
        let second = stopped("end_turn");
        store.record_at(id, 1, &first, at).unwrap();
        store.record_at(id, 2, &second, at).unwrap();

        let fold = service.fold_control_state(id).await.unwrap();
        assert_eq!(fold.last_seq, 2);

        let running = crate::acp::Event::ThinkingStarted;
        let metadata = crate::server::test_support::sql_projection_metadata();
        store.record(id, 3, &running, &metadata).unwrap();
        let ahead = service.sidebar_status_at(id, 3).await;
        assert_eq!(ahead, Some(Status::Running));

        // Advance the live fold beyond seq 3. A late frame at seq 3 still
        // projects the running transition at that sequence, not the later idle
        // level held by the fold.
        let ended = stopped("end_turn");
        let stopped_metadata = crate::acp::event_sender::EventMetadata::host(&ended);
        store.record(id, 4, &ended, &stopped_metadata).unwrap();
        assert_eq!(
            state
                .acp_control_cache
                .apply_if_cached(id, 3, &running, &metadata),
            Some(Status::Running)
        );
        assert_eq!(
            state
                .acp_control_cache
                .apply_if_cached(id, 4, &ended, &stopped_metadata),
            Some(Status::Idle)
        );
        let behind = service.sidebar_status_at(id, 3).await;
        assert_eq!(behind, Some(Status::Running));
        let folded = service.sidebar_status_at(id, 4).await;
        assert_eq!(folded, Some(Status::Idle));
    }
}
