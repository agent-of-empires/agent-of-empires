//! Shared session-domain service handle.
//!
//! Holds the narrow set of daemon state the session create/turn paths need
//! (live instances, ACP supervisor, storage file-watch, per-instance locks,
//! telemetry counter), so those paths can be driven by callers that do not
//! hold the HTTP `AppState`: today the HTTP handlers, next the plugin host
//! RPCs (#2897). `AppState` constructs one and keeps cloned handles to the
//! same underlying state, so both views stay consistent; neither owns the
//! other, which avoids an `AppState`/`PluginHost` reference cycle.

use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::acp::dispatch::PromptReceipt;
use crate::acp::state::PromptHandoffFailure;
use crate::daemon::{CreationPhase, CreationProgress, QueuedPromptEntry};
use crate::server::session_spawn::{spawn_structured_session, SpawnOutcome, StructuredSessionSpec};
use crate::session::{Instance, PluginCreateIdempotency, ScheduledPrompt};

mod scheduled_prompts;
pub(crate) use scheduled_prompts::{
    has_due_prompt, ScheduledPromptAction, ScheduledPromptError, DEFERRED_RATE_LIMIT_REPLAY,
};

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

enum PendingTurnClear {
    None,
    Any,
    Turn(String),
}

/// The `Instance` fields `mutate_instance_persisted` copies from memory to
/// disk. Deliberately explicit: the disk write no longer re-runs the caller's
/// closure, so a field that is not listed here is simply not persisted.
struct MirroredFields {
    pending_turn_clear: PendingTurnClear,
    /// `(lifecycle_generation, text, error, error_code)` of a failed pending turn; applied
    /// only to a disk row of the same launch and turn.
    pending_turn_failure: Option<(u64, String, String, Option<String>)>,
    queued_prompts: Vec<crate::daemon::QueuedPromptEntry>,
    scheduled_prompts: Vec<ScheduledPrompt>,
    queued_prompt_next_seq: u64,
    prompt_receipts: Option<IndexMap<String, PromptReceipt>>,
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

/// A plugin's turn to admit against what its worker launched with.
struct PluginTurn {
    plugin_id: String,
    /// Unset for a runner an older build launched.
    approval: Option<Arc<crate::acp::agent_profiles::LaunchApproval>>,
    stored: Option<String>,
    agent_key: String,
    profile: String,
    project_path: String,
}

/// The mode `turn` runs under, or the refusal when it needs `session.unattended`.
async fn admit_plugin_turn(turn: PluginTurn) -> Result<Option<String>, SendTurnError> {
    let admitted = tokio::task::spawn_blocking(move || {
        let PluginTurn {
            plugin_id,
            approval,
            stored,
            agent_key,
            profile,
            project_path,
        } = turn;
        let plugins = crate::plugin::registry();
        let unattended = plugins.get(&plugin_id).is_some_and(|p| {
            p.active()
                && p.manifest.capabilities.iter().any(|c| {
                    c.as_str() == crate::server::plugin_session_api::CAP_SESSION_UNATTENDED
                })
        });
        let refused = || {
            "The agent would run the plugin's turn without asking for approval, and the \
             plugin lacks the session.unattended grant. The turn was not sent."
                .to_string()
        };
        if let Some(approval) = approval {
            return match approval.admit(stored.as_deref()) {
                Some(mode) => Ok(mode),
                None if unattended => Ok(stored.or_else(|| approval.initial_mode.clone())),
                None => Err(refused()),
            };
        }
        // No launch classes: a stored mode needs the grant, and a turn without one is
        // admitted on the current declaration.
        if stored.is_some() {
            return if unattended {
                Ok(stored)
            } else {
                Err(refused())
            };
        }
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &profile,
            std::path::Path::new(&project_path),
        );
        crate::plugin::automation_policy::plugin_turn_mode(
            &agent_key,
            unattended,
            &crate::acp::AgentRegistry::with_snapshot(&plugins),
            &config.session,
            config.acp.resolved_default_agent(),
        )
    })
    .await
    .map_err(|_| SendTurnError::WorkerNotReady)?;
    admitted.map_err(|reason| {
        SendTurnError::ModeApplication(crate::acp::supervisor::SupervisorError::Acp(
            crate::acp::acp_client::AcpError::ModeNotApplied(reason),
        ))
    })
}

/// The owner and surface of a queued prompt.
#[derive(Debug, Clone, Default)]
pub(crate) struct QueueSender {
    pub owner: SessionCaller,
    pub origin: crate::daemon::PromptOrigin,
}

impl QueueSender {
    pub(crate) fn for_caller(caller: &SessionCaller, origin: crate::daemon::PromptOrigin) -> Self {
        Self {
            owner: caller.clone(),
            origin,
        }
    }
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
    let QueueSender { owner, origin } = sender;
    inst.last_accessed_at = inst
        .last_accessed_at
        .max(Some(crate::time::Timestamp::now()));
    if let Some(existing) = inst.queued_prompts.iter_mut().find(|q| q.id == prompt_id) {
        // A repost of unchanged content (a client restoring its cache) keeps the
        // sender; other content is the poster's.
        if existing.text != text || existing.attachments != attachments {
            existing.owner = owner;
            existing.origin = origin;
        }
        existing.text = text.clone();
        existing.attachments = attachments.clone();
        tracing::info!(
            target: "acp.queue",
            session = %inst.id,
            prompt_id = %existing.id,
            seq = existing.seq,
            owner = ?existing.owner,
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
        owner,
        origin,
    };
    tracing::info!(
        target: "acp.queue",
        session = %inst.id,
        prompt_id = %entry.id,
        seq,
        owner = ?entry.owner,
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

#[derive(Debug)]
pub(crate) enum QueuePersistFailed {
    RolledBack,
    Unconfirmed,
}

/// Cap on queue depth per session. The queue lives on the `Instance` and every mutation
/// rewrites the whole profile session file, so depth costs disk I/O on each enqueue rather
/// than just memory.
pub(crate) const MAX_QUEUED_PROMPTS_PER_SESSION: usize = 100;

pub(crate) enum PromptAdmission {
    Queued(Box<QueuedPromptEntry>),
    Recorded(PromptReceipt),
}

#[derive(Clone)]
enum PendingPromptOutcome {
    Ordinary {
        ids: Arc<[String]>,
        receipt: Option<PromptReceipt>,
    },
    Scheduled {
        prompt_id: String,
    },
}

struct PromptHandoffGuard {
    service: Arc<SessionService>,
    session_id: String,
}

impl Drop for PromptHandoffGuard {
    fn drop(&mut self) {
        self.service
            .active_prompt_handoffs
            .lock()
            .remove(&self.session_id);
        self.service.prompt_handoff_ended.notify_waiters();
    }
}

const PROMPT_RECEIPT_CAP: usize = 1_000;
const SCHEDULED_PROMPT_RECEIPT_PREFIX: &str = "scheduled:";

#[derive(Clone, Copy)]
enum PromptReceiptScope {
    Ordinary,
    Scheduled,
}

fn prompt_receipt_key(id: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    let digest = Sha256::digest(id);
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

fn evict_oldest_settled(receipts: &mut IndexMap<String, PromptReceipt>, scope: PromptReceiptScope) {
    let is_settled = |key: &str, receipt: &PromptReceipt| {
        key.starts_with(SCHEDULED_PROMPT_RECEIPT_PREFIX)
            == matches!(scope, PromptReceiptScope::Scheduled)
            && matches!(receipt, PromptReceipt::Delivered | PromptReceipt::Cleared)
    };
    let settled = receipts
        .iter()
        .filter(|(key, receipt)| is_settled(key, receipt))
        .count();
    let mut excess = settled.saturating_sub(PROMPT_RECEIPT_CAP);
    if excess == 0 {
        return;
    }
    receipts.retain(|key, receipt| {
        if excess > 0 && is_settled(key, receipt) {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

fn prompt_receipt(inst: &Instance, id: &str) -> Option<PromptReceipt> {
    inst.prompt_receipts
        .as_ref()?
        .get(&prompt_receipt_key(id))
        .copied()
}

/// `error_code` of a plugin turn whose mode is refused: see [`SendTurnError::mode_refusal`].
const MODE_NOT_APPLIED: &str = "mode_not_applied";

fn has_unconfirmed_queued_prompt(inst: &Instance) -> bool {
    inst.prompt_receipts.is_some()
        && inst
            .queued_prompts
            .iter()
            .any(|row| prompt_receipt(inst, &row.id) == Some(PromptReceipt::DeliveryUnknown))
}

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

/// How many removal tokens the Daemon remembers, across Sessions, beside those withdrawn for a
/// row that is still queued.
const REMOVAL_TOKENS_KEPT: usize = 4096;

/// Withdrawn removals of one queued row; keep refuses more rather than forget one.
const MAX_WITHDRAWN_PER_ROW: usize = 1024;

/// What became of a removal token, by (Session, token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalToken {
    /// Withdrawn by keep: a DELETE carrying it is refused.
    Withdrawn,
    /// Its DELETE took the row out of the queue: a repeat gets that answer and does nothing.
    Removed,
}

/// The newest removal tokens, and the withdrawn ones whose DELETE could still take a queued row.
#[derive(Default)]
pub(crate) struct WithdrawnRemovals {
    order: std::collections::VecDeque<(String, String)>,
    tokens: HashMap<(String, String), RemovalToken>,
    /// Session, queued row, tokens: never dropped to make room.
    queued: HashMap<String, HashMap<String, HashSet<String>>>,
}

impl WithdrawnRemovals {
    fn get(&self, session: &str, token: &str) -> Option<RemovalToken> {
        let withdrawn = self
            .queued
            .get(session)
            .is_some_and(|rows| rows.values().any(|tokens| tokens.contains(token)));
        if withdrawn {
            return Some(RemovalToken::Withdrawn);
        }
        self.tokens
            .get(&(session.to_owned(), token.to_owned()))
            .copied()
    }

    /// Withdraws `removals` for as long as `row` is queued. False when the row has too many.
    fn withdraw_queued(&mut self, session: &str, row: &str, removals: Vec<String>) -> bool {
        let withdrawn: HashSet<String> = removals
            .into_iter()
            .filter(|token| self.get(session, token) != Some(RemovalToken::Removed))
            .collect();
        let rows = self.queued.entry(session.to_owned()).or_default();
        let tokens = rows.entry(row.to_owned()).or_default();
        if tokens.union(&withdrawn).count() > MAX_WITHDRAWN_PER_ROW {
            return false;
        }
        tokens.extend(withdrawn);
        true
    }

    /// Lets go of the rows that left `session`'s queue, and of Sessions that are gone. Their tokens
    /// join the newest ones.
    fn release(&mut self, session: &str, instances: &[crate::session::Instance]) {
        self.queued
            .retain(|id, _| instances.iter().any(|inst| inst.id == *id));
        let Some(rows) = self.queued.get_mut(session) else {
            return;
        };
        let queued = instances
            .iter()
            .find(|inst| inst.id == session)
            .map_or(&[][..], |inst| inst.queued_prompts.as_slice());
        let mut left = Vec::new();
        rows.retain(|row, tokens| {
            let stays = queued.iter().any(|queued| queued.id == *row);
            if !stays {
                left.extend(tokens.drain());
            }
            stays
        });
        if rows.is_empty() {
            self.queued.remove(session);
        }
        for token in left {
            self.record(session, token, RemovalToken::Withdrawn);
        }
    }

    /// Records what became of a token the Daemon has not seen.
    fn record(&mut self, session: &str, token: String, what: RemovalToken) {
        let key = (session.to_owned(), token);
        if self.tokens.contains_key(&key) {
            return;
        }
        self.tokens.insert(key.clone(), what);
        self.order.push_back(key);
        if self.order.len() > REMOVAL_TOKENS_KEPT {
            if let Some(oldest) = self.order.pop_front() {
                self.tokens.remove(&oldest);
            }
        }
    }
}

/// Result of `SessionService::keep_queued_prompt`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeptRow {
    pub(crate) queued: bool,
    /// Not queued because a removal cleared it.
    pub(crate) cleared: bool,
}

/// Result of `SessionService::remove_queued_prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueuedRemoval {
    Removed,
    NotQueued,
    Withdrawn,
}

/// Result of `SessionService::edit_queued_prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditQueuedOutcome {
    Updated,
    PersistFailed,
    DeliveryUnknown,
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
/// combines with blank-line separators (empty-text rows skipped), up to the
/// attachments one prompt may carry. An agent with no clear aliases has no solo
/// rows. Pure, so the boundary logic is unit-tested without a live worker.
fn queue_drain_batch<'a>(
    queue: &'a [crate::daemon::QueuedPromptEntry],
    execution: &crate::acp::agent_profiles::Execution,
) -> (&'a [crate::daemon::QueuedPromptEntry], String) {
    if queue.is_empty() {
        return (&[], String::new());
    }
    let batch_end = if execution.is_solo_command(&queue[0].text) {
        1
    } else {
        queue
            .iter()
            .position(|e| execution.is_solo_command(&e.text))
            .unwrap_or(queue.len())
    };
    // One turn has one owner and origin, so a message never merges into another sender's.
    let batch_end = queue[..batch_end]
        .iter()
        .position(|e| (e.origin, &e.owner) != (queue[0].origin, &queue[0].owner))
        .unwrap_or(batch_end);
    // A refused turn is retried as one prompt, which may carry no more files than one row.
    let (mut files, mut bytes) = (0usize, 0u64);
    let fits = queue[..batch_end]
        .iter()
        .take_while(|e| {
            files += e.attachments.len();
            bytes += e.attachments.iter().map(|a| a.size).sum::<u64>();
            files <= super::api::MAX_ATTACHMENTS
                && bytes <= super::api::MAX_TOTAL_ATTACHMENT_BYTES as u64
        })
        .count();
    let sub = &queue[..fits.max(1)];
    let combined = sub
        .iter()
        .map(|e| e.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (sub, combined)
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
    /// Memory only: a DELETE sent to an earlier Daemon process died with its connection.
    withdrawn_removals: std::sync::Mutex<WithdrawnRemovals>,
    /// A live handoff and an interrupted one share the same durable receipt.
    active_prompt_handoffs: parking_lot::Mutex<HashMap<String, Arc<[String]>>>,
    prompt_handoff_ended: tokio::sync::Notify,
    /// Known handoff outcomes awaiting a write, at most one per Session.
    pending_prompt_outcomes: std::sync::Mutex<HashMap<String, PendingPromptOutcome>>,
    /// Failed handoffs, as (Session id, row id, failure), whose event the store refused.
    unstored_handoffs: parking_lot::Mutex<Vec<(String, String, PromptHandoffFailure)>>,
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
    #[cfg(test)]
    creation_commit_barrier: std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<()>)>>,
    >,
}

/// Who is asking the session service to act: set by the transport that received the turn,
/// or read back from a stored turn.
pub(crate) use crate::daemon::SessionCaller;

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
pub(crate) enum SendTurnError {
    /// Pre-publish: the session vanished (or was triaged) before the resume
    /// snapshot. Nothing was published; the honest answer is "not found",
    /// not a retryable worker_not_ready. See #1748.
    SessionNotFound,
    /// Pre-publish: a plugin caller targeted a session it did not create
    /// (user-created, another plugin's, or a legacy row). Nothing was
    /// published; no side effects ran.
    NotOwner,
    /// Pre-publish: the adapter did not confirm the session's persisted
    /// explicit mode before a plugin-delivered turn, so the prompt is withheld.
    ModeApplication(crate::acp::supervisor::SupervisorError),
    /// Pre-publish: reserving the resume slot failed (includes
    /// `SupervisorError::CapacityFull`). Nothing was published.
    ResumeFailed(crate::acp::supervisor::SupervisorError),
    /// Pre-publish: the resume's launch was refused after the prompt was admitted.
    Sandbox(SandboxRefusal),
    /// Pre-publish: the worker did not become ready within
    /// `WORKER_READY_TIMEOUT` (slow sandbox / spawn). The worker is still
    /// coming; retryable, and nothing was published, so the transcript is
    /// not left with a prompt no agent ever received. See #1748 and #3172.
    WorkerNotReady,
    /// Pre-publish: the ready worker runs a different agent from the one the turn was classified
    /// for (a resume picked another agent). Nothing was published; retryable.
    AgentChanged,
    /// Pre-publish: `no_revive` was set and delivering this turn would have
    /// required resuming a worker that is not currently running.
    RevivalRefused,
    /// Pre-publish: the sandbox container is gone, or whether it is can't be read.
    ContainerMissing,
    /// Post-publish: the forward found the resumed worker gone.
    WorkerLostAfterPublish,
    /// Pre-publish: resuming the worker needs the sandbox login first.
    LoginRequired(crate::session::SandboxLoginRequired),
    /// Pre-publish: the sandbox login admission ran a `host_hooks.before_start` hook and it
    /// failed; the message is the hook's own error. The caller keeps the turn.
    HookFailed(String),
    /// The handoff state could not be saved.
    PromptReceipt { published: bool },
    /// Post-publish: the forward to the agent failed.
    Send(crate::acp::supervisor::SupervisorError),
}

impl SendTurnError {
    /// The adapter refused the plugin turn's mode or does not advertise it, or the plugin's
    /// grants do not cover it, so a retry cannot succeed. A timeout is not a refusal.
    pub(crate) fn mode_refusal(&self) -> Option<String> {
        match self {
            Self::ModeApplication(crate::acp::supervisor::SupervisorError::Acp(
                crate::acp::acp_client::AcpError::ModeNotApplied(_),
            )) => Some(self.to_string()),
            _ => None,
        }
    }

    /// Whether the prompt reached the transcript before this error.
    pub(crate) fn published(&self) -> bool {
        matches!(
            self,
            Self::WorkerLostAfterPublish | Self::PromptReceipt { published: true } | Self::Send(_)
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
    },
    /// `no_revive` was set and the session needed snoozed/idle-dormant
    /// revival to accept this prompt; refused before any mutation.
    RevivalRefused,
    /// The session is archived or trashed; refused before any mutation.
    Blocked(crate::session::StartBlocked),
    /// The caller refuses ignored rows and this one is ignored; refused before
    /// any mutation. Checked under the per-session lock, so an ignore that
    /// committed after the caller's own read still wins.
    Ignored,
    /// Waking the session would start a host worker; refused before any mutation.
    Sandbox(SandboxRefusal),
    WorkerNotReady,
}

/// Why a message that needs a new host worker is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxRefusal {
    /// `sandbox.required` is on.
    Required,
    /// The global config cannot be read, so it may hold the setting.
    ConfigUnreadable,
}

impl SandboxRefusal {
    /// The refusal to launch a worker for a row with this `sandboxed`, if any.
    fn for_launch(sandboxed: bool) -> Option<Self> {
        let error = crate::session::config::enforce_sandbox(sandboxed).err()?;
        if error.is::<crate::session::config::SandboxRequired>() {
            return Some(Self::Required);
        }
        tracing::warn!(target: "server.session_service", %error, "cannot read sandbox.required; refusing the prompt");
        Some(Self::ConfigUnreadable)
    }

    pub(crate) fn code(self) -> crate::daemon::ApiErrorCode {
        match self {
            Self::Required => crate::daemon::ApiErrorCode::SandboxRequired,
            Self::ConfigUnreadable => crate::daemon::ApiErrorCode::SandboxConfigUnreadable,
        }
    }

    pub(crate) fn response(self) -> axum::response::Response {
        super::api::api_error_with_code_header(self.code(), self.to_string())
    }
}

impl std::fmt::Display for SandboxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Required => crate::session::config::SandboxRequired.fmt(f),
            Self::ConfigUnreadable => f.write_str(super::api::SANDBOX_CONFIG_UNREADABLE),
        }
    }
}

/// Everything [`SessionService::send_turn`] needs beyond the caller and
/// session id, bundled so the function stays under clippy's argument-count
/// lint.
pub(crate) struct SendTurnRequest<'a> {
    pub resume_authority: crate::process::worker_registry::ResumeAuthority,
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
}

impl std::fmt::Display for SendTurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound => write!(f, "session not found"),
            Self::NotOwner => write!(f, "session was not created by the calling plugin"),
            Self::ModeApplication(e) => write!(f, "mode application failed: {e}"),
            Self::ResumeFailed(e) => write!(f, "worker resume failed: {e}"),
            Self::Sandbox(refused) => refused.fmt(f),
            Self::WorkerNotReady | Self::WorkerLostAfterPublish => write!(f, "worker not ready"),
            Self::AgentChanged => write!(f, "the ready worker runs another agent"),
            Self::RevivalRefused => write!(f, "no_revive: reviving a stopped worker is required"),
            Self::ContainerMissing => write!(f, "the session waits for its sandbox container"),
            Self::LoginRequired(blocked) => write!(f, "{blocked}"),
            Self::HookFailed(message) => write!(f, "{message}"),
            Self::PromptReceipt { published: false } => {
                write!(f, "could not save prompt handoff state")
            }
            Self::PromptReceipt { published: true } => {
                write!(f, "could not save prompt handoff outcome")
            }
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

#[derive(Default)]
struct SendTurnContext<'a> {
    classified_as: Option<crate::acp::supervisor::Classified>,
    observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
    submission: Option<SubmissionHold>,
    scheduled_prompt_id: Option<&'a str>,
}

impl SessionService {
    pub fn new(
        instances: Arc<RwLock<Vec<Instance>>>,
        instance_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
        file_watch: Arc<crate::file_watch::FileWatchService>,
        telemetry_session_creates: Arc<std::sync::atomic::AtomicU32>,
        mutation_epoch: Arc<std::sync::atomic::AtomicU64>,
        acp: AcpDeps,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            work: Arc::new(super::runtime::RuntimeWork::with_shutdown(shutdown)),
            native_state: std::sync::OnceLock::new(),
            creations_by_profile: std::sync::Mutex::new(HashMap::new()),
            active_creations: std::sync::Mutex::new(HashMap::new()),
            withdrawn_removals: std::sync::Mutex::default(),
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
            active_prompt_handoffs: parking_lot::Mutex::default(),
            prompt_handoff_ended: tokio::sync::Notify::new(),
            pending_prompt_outcomes: std::sync::Mutex::new(HashMap::new()),
            unstored_handoffs: Default::default(),
            unpersisted_instruction_claims: std::sync::Mutex::new(std::collections::HashSet::new()),
            unpersisted_clears: std::sync::Mutex::new(std::collections::HashSet::new()),
            persist_locks: RwLock::new(HashMap::new()),
            reload_gate: Arc::new(RwLock::new(())),
            prompt_locks: RwLock::new(HashMap::new()),
            #[cfg(test)]
            submission_claims: std::sync::OnceLock::new(),
            #[cfg(test)]
            install_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            creation_commit_barrier: std::sync::Mutex::new(None),
        }
    }

    pub(super) fn bind_native_state(&self, state: &Arc<super::AppState>) {
        assert!(
            self.native_state.set(Arc::downgrade(state)).is_ok(),
            "native session context is bound once"
        );
    }

    pub(crate) fn native_state(&self) -> anyhow::Result<Arc<super::AppState>> {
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
    ) -> anyhow::Result<(SpawnOutcome, bool)> {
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
        // A plugin cannot ask for a host session under `sandbox.required`; the key still hashes
        // the requested value, so a retry of a create made before it turned on replays.
        let required = crate::session::config::sandbox_required();

        let Some(key) = idempotency_key else {
            spec.sandbox |= required;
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
        spec.sandbox |= required;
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
        self.touch_and_wake_on_prompt_with(id, no_revive, false)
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
        self.touch_and_wake_on_prompt_with(id, no_revive, true)
            .await
    }

    async fn touch_and_wake_on_prompt_with(
        &self,
        id: &str,
        no_revive: bool,
        refuse_if_ignored: bool,
    ) -> PromptTouch {
        let Ok(state) = self.native_state() else {
            return PromptTouch::WorkerNotReady;
        };
        let work = state.runtime.work.clone();
        let service = state.session_service.clone();
        let id = id.to_owned();
        work.run("server.prompt_touch", async move {
            service
                .touch_and_wake_on_prompt_inner(&id, no_revive, refuse_if_ignored)
                .await
        })
        .await
        .unwrap_or(PromptTouch::WorkerNotReady)
    }

    async fn touch_and_wake_on_prompt_inner(
        &self,
        id: &str,
        no_revive: bool,
        refuse_if_ignored: bool,
    ) -> PromptTouch {
        let Ok(state) = self.native_state() else {
            return PromptTouch::WorkerNotReady;
        };
        let namespace = state.profile_namespace.clone().read_owned().await;
        let guard = self.instance_lock(id).await.lock_owned().await;
        let (
            worker_id,
            profile,
            title,
            generation,
            provider,
            view,
            needs_resume,
            was_idle_dormant,
            sandboxed,
        ) = {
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
                row.is_structured()
                    && (row.status == crate::session::Status::Stopped || row.is_idle_dormant()),
                row.is_idle_dormant(),
                row.is_sandboxed(),
            )
        };
        // An unreadable global config also fails the runtime reload, so the store below can't
        // open: refuse a prompt that would start a host worker before trying.
        if !sandboxed && (needs_resume || !state.acp_supervisor.has_reachable_worker(&worker_id)) {
            if let Some(refused @ SandboxRefusal::ConfigUnreadable) =
                SandboxRefusal::for_launch(false)
            {
                return PromptTouch::Sandbox(refused);
            }
        }
        // Ordinary live prompts retain their single existing commit producer.
        let mut account_move = None;
        let (native, worker_id, profile, title, generation, provider, view, namespace, guard) =
            if needs_resume {
                let probe_state = state.clone();
                let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                    let _identity = crate::session::acquire_session_identity_lock()?;
                    let _title = crate::session::acquire_session_title_lock(&worker_id)?;
                    let native = super::session_store::NativeSessionStore::open(
                        probe_state,
                        &profile,
                        None,
                    )?;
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
                    if let Some(refused) = SandboxRefusal::for_launch(row.is_sandboxed()) {
                        return Ok(Err(PromptTouch::Sandbox(refused)));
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
                // No lifecycle/title flock crosses late-construction retirement.
                let expected =
                    match crate::server::api::sessions::resume_structured_stop(&state, expected)
                        .await
                    {
                        Ok(expected) => expected,
                        Err(refused)
                            if refused
                                .headers()
                                .get(crate::daemon::ERROR_CODE_HEADER)
                                .is_some_and(|code| code == "sandbox_required") =>
                        {
                            return PromptTouch::Sandbox(SandboxRefusal::Required)
                        }
                        Err(_) => return PromptTouch::WorkerNotReady,
                    };
                // The wake starts the worker, so it also starts it on the account the pool
                // order prefers. The transcript copy runs under the instance lock only; the
                // commit below takes the move only if the row has not changed since.
                if !no_revive {
                    if let Some(tool) =
                        crate::server::acp_reconciler::preferred_account(&state, &expected).await
                    {
                        let before = expected.clone();
                        account_move = tokio::task::spawn_blocking(move || {
                            crate::server::api::sessions::wake_account_move(&before, &tool)
                                .map(|moved| (before, moved))
                        })
                        .await
                        .ok()
                        .flatten();
                    }
                }
                (
                    Some(native),
                    expected.id,
                    expected.source_profile,
                    expected.title,
                    expected.lifecycle_generation,
                    expected.agent_provider,
                    expected.view,
                    namespace,
                    guard,
                )
            } else {
                (
                    None, worker_id, profile, title, generation, provider, view, namespace, guard,
                )
            };
        // A row the wake did not resume reaches a worker only if one runs or is being attached.
        let check_launch = native.is_none();
        let supervisor = state.acp_supervisor.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<PromptTouch> {
            // Runtime-owned wake retains exclusion if its HTTP/plugin caller disappears.
            let _exclusion = (namespace, guard);
            let _identity = crate::session::acquire_session_identity_lock()?;
            let _title = crate::session::acquire_session_title_lock(&worker_id)?;
            use crate::session::SessionStore;
            let native = match native {
                Some(native) => native,
                None => super::session_store::NativeSessionStore::open(state, &profile, None)?,
            };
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
                if check_launch && !supervisor.has_reachable_worker(&row.id) {
                    refused = SandboxRefusal::for_launch(row.is_sandboxed())
                        .map(PromptTouch::Sandbox);
                    if refused.is_some() {
                        anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                    }
                }
                if let Some((before, moved)) = &account_move {
                    if row.tool == before.tool
                        && row.agent_session_binding == before.agent_session_binding
                    {
                        crate::server::api::sessions::apply_wake_account_move(row, moved);
                    } else {
                        tracing::debug!(target: "server.session_service", session = %row.id, to = %moved.tool,
                            "the row changed while the wake carried its conversation; it wakes on its account");
                    }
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
                    Ok(PromptTouch::Touched { idle_dormant })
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
    pub(crate) async fn touch_after_direct_input_if(
        &self,
        id: &str,
        selected: impl Fn(&Instance) -> bool + Send + 'static,
        mut still_bound: impl FnMut() -> anyhow::Result<bool> + Send + 'static,
    ) -> anyhow::Result<()> {
        // The snapshot lags a peer's commit, so an already-ignored row is the only case
        // that needs no store read here; anything else asks the canonical store.
        if !self
            .instances
            .read()
            .await
            .iter()
            .any(|row| row.id == id && row.is_ignored())
            && !self.is_ignored_on_disk(id).await?
        {
            return Ok(());
        }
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
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use crate::session::SessionStore;
            let native = super::session_store::NativeSessionStore::open(state, &profile, None)?;
            let store: &dyn SessionStore = &native;
            let mut lifecycle = store.storage().acquire_instance_lifecycle_lock(&id)?;
            let bound = match still_bound() {
                Ok(bound) => bound,
                Err(_) => {
                    drop(lifecycle);
                    lifecycle = store.storage().acquire_instance_lifecycle_lock(&id)?;
                    still_bound()?
                }
            };
            if !bound {
                return Ok(());
            }
            store.update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == id && selected(row)) {
                    if row.is_ignored() {
                        row.touch_after_input();
                    }
                }
                Ok(())
            })?;
            drop(lifecycle);
            Ok(())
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
        self.send_turn_inner(caller, id, turn, SendTurnContext::default())
            .await
    }

    /// [`Self::send_turn`] admitting its resume against `observed_stop` (`Some`: the stop
    /// intent the caller decided on), so a newer stop is refused instead of cleared.
    /// `submission` is the caller's submission guard, held through the default
    /// instructions claim and the receipt save even if the caller is dropped.
    pub(crate) async fn send_turn_observing(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
        observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
        submission: Option<SubmissionHold>,
    ) -> Result<Option<u64>, SendTurnError> {
        // Boxed: inline, the whole send path overflows a 2 MiB thread under `acp_prompt`.
        Box::pin(self.send_turn_inner(
            caller,
            id,
            turn,
            SendTurnContext {
                observed_stop,
                submission,
                ..Default::default()
            },
        ))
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
        self.send_turn_inner(
            caller,
            id,
            turn,
            SendTurnContext {
                classified_as,
                ..Default::default()
            },
        )
        .await
    }

    /// Why the session has no worker after a wait for one, if its launch is refused. A runner
    /// still to be reattached needs no launch, so that wait can be retried.
    pub(crate) async fn refused_launch(&self, id: &str) -> Option<SandboxRefusal> {
        if self.acp_supervisor.worker_state(id).await != crate::daemon::AcpWorkerState::Absent
            || self.acp_supervisor.has_reachable_worker(id)
        {
            return None;
        }
        self.host_launch_refusal(id).await
    }

    /// The refusal for a message that would wait for a host worker nothing may start.
    pub(crate) async fn undeliverable_message(&self, id: &str) -> Option<SandboxRefusal> {
        let resumes = self.instances.read().await.iter().any(|row| {
            row.id == id && (row.status == crate::session::Status::Stopped || row.is_idle_dormant())
        });
        if !resumes && self.acp_supervisor.has_reachable_worker(id) {
            return None;
        }
        self.host_launch_refusal(id).await
    }

    async fn host_launch_refusal(&self, id: &str) -> Option<SandboxRefusal> {
        let host = self
            .instances
            .read()
            .await
            .iter()
            .any(|row| row.id == id && row.is_structured() && !row.is_sandboxed());
        host.then(|| SandboxRefusal::for_launch(false)).flatten()
    }

    async fn send_turn_inner(
        self: &Arc<Self>,
        caller: &SessionCaller,
        id: &str,
        turn: SendTurnRequest<'_>,
        context: SendTurnContext<'_>,
    ) -> Result<Option<u64>, SendTurnError> {
        let SendTurnContext {
            classified_as,
            observed_stop,
            submission,
            scheduled_prompt_id,
        } = context;
        let SendTurnRequest {
            resume_authority,
            text,
            attachments,
            woke_idle_dormant,
            prompt_ids,
            synthesized,
            origin,
            no_revive,
        } = turn;
        use crate::server::acp_reconciler::ResumeTrigger;
        // Ownership gate, before ANY side effect (no wake, resume, publish, or forward for
        // a denied caller).
        let (acp_mode_id, plugin_turn, plugin_mode, yolo_mode, agent_key, profile, project_path) = {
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
            (
                inst.acp_mode_id.clone(),
                match caller {
                    SessionCaller::Plugin { plugin_id } => Some(plugin_id.clone()),
                    _ => None,
                },
                // Whether the stored mode is still the one the plugin was admitted on.
                inst.acp_mode_id.is_some() && inst.acp_mode_id == inst.plugin_admitted_mode,
                inst.yolo_mode,
                inst.agent_name.clone().unwrap_or_else(|| inst.tool.clone()),
                inst.source_profile.clone(),
                inst.project_path.clone(),
            )
        };
        if resume_authority == crate::process::worker_registry::ResumeAuthority::Automatic
            && crate::process::worker_registry::stop_requested(id)
        {
            return Err(SendTurnError::RevivalRefused);
        }
        // Resume a worker that is not currently live.
        let needs_resume = woke_idle_dormant || !self.acp_supervisor.is_running(id).await;
        if no_revive && needs_resume {
            return Err(SendTurnError::RevivalRefused);
        }
        if needs_resume && self.waits_on_missing_container(id).await != Some(false) {
            return Err(SendTurnError::ContainerMissing);
        }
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
                        if let Err(e) = self
                            .acp_supervisor
                            .begin_resume_observing(
                                id,
                                crate::acp::supervisor::ResumeKind::Attach,
                                resume_authority,
                                observed_stop,
                            )
                            .await
                        {
                            return Err(SendTurnError::ResumeFailed(e));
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
            match crate::server::acp_reconciler::trigger_resume_observing(
                self,
                id,
                resume_authority,
                origin,
                observed_stop,
            )
            .await
            {
                Ok(ResumeTrigger::NotFound) => return Err(SendTurnError::SessionNotFound),
                Ok(_) => {}
                Err(e) => return Err(SendTurnError::ResumeFailed(e)),
            }
        }
        // Gate the publish below on the worker actually being there.
        if let Err(e) = self.acp_supervisor.wait_until_ready(id).await {
            if let Some(refused) = self.refused_launch(id).await {
                return Err(SendTurnError::Sandbox(refused));
            }
            return match e {
                crate::acp::supervisor::SupervisorError::UnknownSession(_) => {
                    Err(SendTurnError::WorkerNotReady)
                }
                other => Err(SendTurnError::ResumeFailed(other)),
            };
        }
        // Classified last, so every other refusal keeps its precedence. A plugin turn is held
        // to what its worker launched with: without a stored mode (as after an agent switch),
        // and on the admitted mode of a turn the plugin wrote.
        let to_classify = plugin_turn
            .as_ref()
            .filter(|_| acp_mode_id.is_none() || plugin_mode);
        // Read once, so a turn goes to the worker it was checked against.
        let confirms_mode = acp_mode_id.is_some()
            && (matches!(caller, SessionCaller::PluginMessage { .. }) || plugin_turn.is_some());
        let pinned_turn = to_classify.is_some() || confirms_mode;
        let worker = if pinned_turn || classified_as.is_some() {
            Some(
                self.acp_supervisor
                    .classified_receiver(id)
                    .await
                    .ok_or(SendTurnError::WorkerNotReady)?,
            )
        } else {
            None
        };
        if pinned_turn {
            let (client, _, _, _) = worker.as_ref().ok_or(SendTurnError::WorkerNotReady)?;
            // Explicit sends can arrive during a cold handshake. Automatic retries leave
            // their held row in place instead of waiting inside the reconciliation pass.
            if resume_authority == crate::process::worker_registry::ResumeAuthority::Explicit {
                client
                    .wait_for_assignment(crate::acp::supervisor::WORKER_READY_TIMEOUT)
                    .await
                    .map_err(|_| SendTurnError::WorkerNotReady)?;
            } else if !client.can_accept_pinned_prompt() {
                return Err(SendTurnError::WorkerNotReady);
            }
        }
        let acp_mode_id = match to_classify {
            Some(plugin_id) => {
                let approval = worker
                    .as_ref()
                    .and_then(|(_, _, _, pinned)| pinned.as_ref()?.approval.clone());
                admit_plugin_turn(PluginTurn {
                    plugin_id: plugin_id.clone(),
                    approval,
                    stored: acp_mode_id,
                    agent_key,
                    profile,
                    project_path,
                })
                .await?
            }
            None => acp_mode_id,
        };
        if let Some((client, _, epoch, _)) = &worker {
            if !self
                .acp_supervisor
                .classified_client_is_ready(id, client, *epoch)
                .await
            {
                return Err(SendTurnError::WorkerNotReady);
            }
        }
        // Confirm and deliver on the same client. Do not resolve the session ID again.
        if let (true, Some(mode_id)) = (pinned_turn, &acp_mode_id) {
            let (client, _, _, _) = worker.as_ref().ok_or(SendTurnError::WorkerNotReady)?;
            client
                .set_mode_confirmed(mode_id)
                .await
                .map_err(|e| SendTurnError::ModeApplication(e.into()))?;
        }
        if resume_authority == crate::process::worker_registry::ResumeAuthority::Automatic
            && crate::process::worker_registry::stop_requested(id)
        {
            return Err(SendTurnError::RevivalRefused);
        }
        let receiver;
        let classified = match classified_as {
            // A turn cut for one agent must not reach a worker a resume started as another.
            Some(cut) => {
                let (client, receiving, epoch, pinned) =
                    worker.ok_or(SendTurnError::WorkerNotReady)?;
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
                // The next drain cuts the rows again against the worker's pin.
                let pinned = match pinned {
                    Some(execution) => Some(
                        self.live_pin(
                            id,
                            crate::acp::supervisor::Classified {
                                agent: receiving.clone(),
                                execution,
                            },
                        )
                        .await
                        .execution,
                    ),
                    None => None,
                };
                // Launch classes change no prompt handling, and a cut made before the worker
                // was up has none.
                let approval = &cut.execution.approval;
                if pinned.is_some_and(|mut pinned| {
                    pinned.approval.clone_from(approval);
                    pinned != cut.execution
                }) {
                    tracing::info!(
                        target: "acp.queue",
                        session = %id,
                        "the ready worker runs another execution; withholding the turn"
                    );
                    return Err(SendTurnError::AgentChanged);
                }
                receiver = Some((client, receiving, epoch));
                Some(cut)
            }
            None => {
                receiver = worker.map(|(client, agent, epoch, _)| (client, agent, epoch));
                self.agent_profile(id, Some(text)).await
            }
        };
        let execution = match (classified, caller.message_origin()) {
            (Some(classified), Some(_)) => self.plugin_message_execution(id, classified).await,
            (Some(classified), None) => classified.execution,
            (None, _) => self.acp_supervisor.execution_for_session(id, text).await,
        };
        let reset_yolo_mode_id = execution.yolo_mode_id.clone();
        let receipt_ids: Arc<[String]> = Arc::from(prompt_ids.as_slice());
        if !prompt_ids.is_empty() || scheduled_prompt_id.is_some() {
            self.flush_prompt_outcome(id)
                .await
                .map_err(|_| SendTurnError::PromptReceipt { published: false })?;
        }
        if pinned_turn {
            let (client, _, epoch) = receiver.as_ref().ok_or(SendTurnError::WorkerNotReady)?;
            if !self
                .acp_supervisor
                .classified_client_is_ready(id, client, *epoch)
                .await
            {
                return Err(SendTurnError::WorkerNotReady);
            }
        }
        let mut handoff = None;
        if !prompt_ids.is_empty() {
            self.active_prompt_handoffs
                .lock()
                .insert(id.to_owned(), Arc::clone(&receipt_ids));
            handoff = Some(PromptHandoffGuard {
                service: Arc::clone(self),
                session_id: id.to_owned(),
            });
            self.persist_prompt_receipts(id, &prompt_ids, Some(PromptReceipt::DeliveryUnknown))
                .await
                .map_err(|_| SendTurnError::PromptReceipt { published: false })?;
        }
        if let Some(prompt_id) = scheduled_prompt_id {
            if self.work.shutdown.is_cancelled() {
                return Err(SendTurnError::WorkerNotReady);
            }
            // Claim only after the worker is ready. A crash after this point
            // leaves an unconfirmed handoff for manual review.
            self.claim_scheduled_delivery(id, prompt_id)
                .await
                .map_err(|_| SendTurnError::PromptReceipt { published: false })?;
        }
        // Establish the first-turn delivery identity before the turn can complete.
        {
            let mut instances = self.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.mark_first_turn_delivered();
            }
        }
        // Persist the transcript before forwarding it to the agent.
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
                    owner: caller.clone(),
                    classified_as: Some(execution),
                },
            )
            .await;
        let journaled = published.seq.is_some();
        // Spawned before any await, so a dropped request cannot skip the claim.
        let claim = tokio::spawn({
            let service = Arc::clone(self);
            let (id, text) = (id.to_string(), text.to_string());
            let expected = receiver
                .as_ref()
                .map(|(client, _, epoch)| (Arc::clone(client), *epoch));
            let forward = matches!(
                published.disposition,
                crate::acp::supervisor::PromptDisposition::Forward
            );
            let submission = submission.clone();
            async move {
                let _submission = submission;
                let receiver_ready = match expected {
                    Some((client, epoch)) => {
                        service
                            .acp_supervisor
                            .classified_client_is_ready(&id, &client, epoch)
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
        let (mut receiver_ready, forwarded) =
            claim.await.unwrap_or_else(|_| (false, text.to_string()));
        if pinned_turn && receiver_ready {
            if let Some((client, _, epoch)) = &receiver {
                receiver_ready = self
                    .acp_supervisor
                    .classified_client_is_ready(id, client, *epoch)
                    .await;
            }
        }
        let forwarded = forwarded.as_str();
        let outcome = if !receiver_ready {
            Err(crate::acp::supervisor::SupervisorError::spawn_cancelled(id))
        } else {
            match published.disposition {
                crate::acp::supervisor::PromptDisposition::Forward => match &receiver {
                    Some((client, _, _)) => {
                        let sent = if pinned_turn {
                            client
                                .send_prompt_as_pinned(forwarded, text, attachments)
                                .await
                        } else {
                            client.send_prompt_as(forwarded, text, attachments).await
                        };
                        sent.map_err(Into::into)
                    }
                    None => {
                        self.acp_supervisor
                            .send_prompt(id, forwarded, text, attachments)
                            .await
                    }
                },
                crate::acp::supervisor::PromptDisposition::ResetContext => match &receiver {
                    Some((client, _, _)) => {
                        self.acp_supervisor
                            .reset_client_context(
                                client,
                                id,
                                reset_yolo_mode_id.as_deref(),
                                text,
                                acp_mode_id.as_deref(),
                                yolo_mode,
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
            self.consume_default_instructions_after_acceptance(id, submission.clone())
                .await;
        }
        if receiver.is_some() && outcome.is_err() {
            if let Some(seq) = published.last_seq {
                self.acp_supervisor
                    .publish_stopped_if_seq(id, "delivery_failed", seq);
            }
        }
        use crate::acp::supervisor::SupervisorError;
        let unknown = matches!(
            outcome,
            Err(SupervisorError::Acp(
                crate::acp::acp_client::AcpError::ResetOutcomeUnknown(_)
            ))
        );
        // After the stop above, which lands only while the prompt is the latest event.
        if let (Err(error), Some(seq)) = (&outcome, published.seq) {
            use crate::acp::state::PromptHandoffOutcome;
            self.record_failed_handoff(
                id,
                crate::acp::transcript::prompt_row_id(receipt_ids.first().map(String::as_str), seq),
                PromptHandoffFailure {
                    outcome: if unknown {
                        PromptHandoffOutcome::Unknown
                    } else {
                        PromptHandoffOutcome::Refused
                    },
                    reason: error.to_string(),
                    attempt: seq,
                },
            );
        }
        let pending = if let Some(prompt_id) = scheduled_prompt_id {
            outcome.is_ok().then(|| PendingPromptOutcome::Scheduled {
                prompt_id: prompt_id.to_owned(),
            })
        } else if !receipt_ids.is_empty() && !unknown {
            Some(PendingPromptOutcome::Ordinary {
                ids: receipt_ids,
                receipt: outcome.is_ok().then_some(PromptReceipt::Delivered),
            })
        } else {
            None
        };
        if let Some(pending) = pending {
            self.pending_prompt_outcomes
                .lock()
                .expect("pending prompt outcomes mutex poisoned")
                .insert(id.to_string(), pending);
            // A confirmed handoff stands while the reconciler retries the receipt write.
            match submission {
                Some(submission) if outcome.is_ok() => {
                    let (service, id) = (Arc::clone(self), id.to_string());
                    self.work.spawn("acp.receipt_save", async move {
                        let _ = service.flush_prompt_outcome(&id).await;
                        drop(handoff);
                        drop(submission);
                    });
                }
                _ => {
                    if self.flush_prompt_outcome(id).await.is_err() && outcome.is_err() {
                        return Err(SendTurnError::PromptReceipt { published: true });
                    }
                }
            }
        }
        match outcome {
            Ok(()) => Ok(published.seq),
            Err(SupervisorError::UnknownSession(_)) if needs_resume => {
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
            .mutate_instance_persisted_with(id, |inst, _| {
                (
                    !std::mem::replace(&mut inst.default_instructions_sent, true),
                    Some(record_pending),
                )
            })
            .await;
        if !(eligible && matches!(claim, Some((true, Ok(()))))) {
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
                self.mutate_instance_persisted_with(id, |inst, _| {
                    inst.default_instructions_sent = true;
                    ((), None)
                })
                .await,
                Some(((), Ok(())))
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
        let Some((instance, turn)) = self.undelivered_terminal_turn(id).await else {
            return false;
        };
        let text = turn.text.clone();
        let probe = instance.clone();
        let ready =
            tokio::task::spawn_blocking(move || wait_for_terminal_agent(&probe, ready_budget))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
        if let Err(error) = ready {
            return match self.undelivered_terminal_turn(id).await {
                Some((current, current_turn))
                    if same_terminal_turn(&current, &current_turn.text, &instance, &text) =>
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
        let Some((current, current_turn)) = self.undelivered_terminal_turn(id).await else {
            return false;
        };
        if current.lifecycle_reservation.is_some()
            || !same_terminal_turn(&current, &current_turn.text, &instance, &text)
        {
            return false;
        }
        let turn_key = current_turn.key();
        {
            let mut instances = self.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.arm_first_turn_handoff(&turn_key);
                inst.mark_first_turn_delivered();
            }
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
            let pane = crate::server::api::sessions::ready_agent_pane_for_automatic_input(&target)?
                .ok_or_else(|| anyhow::anyhow!("the agent is no longer running"))?;
            // The waits ran before these guards; what is on screen now decides.
            // Check, capture and type address the pane the process check saw.
            let tmux = target.tmux_session()?;
            let receipt = tmux.observe_input_pane(&pane)?;
            if !pane_accepts_automatic_input(&target, &tmux, &pane)? {
                return Ok(false);
            }
            crate::tmux::Session::send_keys_to_observed_pane(
                &receipt,
                &typed,
                target.send_keys_enter_delay(),
                || {},
            )?;
            Ok(true)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        match delivered {
            Ok(true) => {
                self.clear_pending_initial_turn(id).await;
            }
            Ok(false) => {
                let mut instances = self.instances.write().await;
                if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                    inst.abandon_first_turn_handoff(&turn_key);
                }
            }
            Err(error) => {
                {
                    let mut instances = self.instances.write().await;
                    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                        inst.abandon_first_turn_handoff(&turn_key);
                    }
                }
                self.report_undelivered_turn(&current, &text, &error).await;
            }
        }
        false
    }

    /// The row and text of a terminal session's pending turn that has not
    /// failed, once its launch is finalized.
    async fn undelivered_terminal_turn(
        &self,
        id: &str,
    ) -> Option<(Instance, crate::session::PendingInitialTurn)> {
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
                    .then(|| (i.clone(), turn.clone()))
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
            .map(|blocker| blocker.code().as_str());
        if matches!(
            code,
            Some("agent_folder_not_trusted" | "agent_folder_trust_refused")
        ) && waited.suggestion.is_some()
        {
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
            .mutate_instance_persisted_with(&waited.id.clone(), move |inst, _| {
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
        if matches!(outcome, Some(((), Err(_)))) {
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
    /// live, except after a mode refusal, which sets the turn's `error`. Clearing writes memory first,
    /// then disk: a crash (or failed persist) between the forward and the
    /// disk clear re-delivers after restart, which is the documented
    /// at-least-once contract.
    pub(crate) async fn drain_pending_initial_turn(self: &Arc<Self>, id: &str) {
        let Some(_claim) = self.claim_pending_drain(id) else {
            return;
        };
        // Non-vivifying.
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        let Some((turn, profile)) = ({
            let instances = self.instances.read().await;
            instances
                .iter()
                .find(|i| i.id == id && i.launch_is_finalized() && i.terminal_handoff.is_none())
                .and_then(|i| {
                    i.pending_initial_turn
                        .clone()
                        .filter(|turn| self.turn_is_deliverable(id, turn))
                        .map(|turn| (turn, i.source_profile.clone()))
                })
        }) else {
            return;
        };
        let turn_key = turn.key();
        let crate::session::PendingInitialTurn {
            text,
            attachments: attachment_refs,
            synthesized,
            origin,
            owner,
            ..
        } = turn;
        // Reload the attachment blobs so a rate-limit resume continuation replays the
        // interrupted prompt's images/files, not just its text.
        let attachments = if attachment_refs.is_empty() {
            Vec::new()
        } else {
            let store = Arc::clone(&self.acp_event_store);
            let id_load = id.to_string();
            tokio::task::spawn_blocking(move || {
                attachment_refs
                    .into_iter()
                    .filter_map(|r| {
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
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default()
        };
        {
            let mut instances = self.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.arm_first_turn_handoff(&turn_key);
            }
        }
        let result = self
            .send_turn(
                &owner,
                id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text: &text,
                    attachments: &attachments,
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized,
                    origin,
                    no_revive: false,
                },
            )
            .await;
        if let Err(e) = result {
            {
                let mut instances = self.instances.write().await;
                if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                    inst.abandon_first_turn_handoff(&turn_key);
                }
            }
            if let Some(reason) = e.mode_refusal() {
                tracing::warn!(target: "acp.supervisor", session = %id, "pending initial turn refused: {reason}");
                self.mutate_instance_persisted(id, move |inst| {
                    if let Some(turn) = inst
                        .pending_initial_turn
                        .as_mut()
                        .filter(|turn| turn.key() == turn_key)
                    {
                        turn.error = Some(reason);
                        turn.error_code = Some(MODE_NOT_APPLIED.to_string());
                    }
                })
                .await;
                return;
            }
            tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                "pending initial turn delivery failed; the reconciler will retry: {e}"
            );
            return;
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
        // Whose work this continues; `None` when nothing recorded it.
        owner: Option<SessionCaller>,
    ) {
        let (turn, profile) = {
            let mut instances = self.instances.write().await;
            match instances.iter_mut().find(|i| i.id == id) {
                Some(inst)
                    if inst.pending_initial_turn.as_ref().is_none_or(|turn| {
                        turn.error_code.as_deref() == Some(DEFERRED_RATE_LIMIT_REPLAY)
                    }) =>
                {
                    let owner = owner.unwrap_or_else(|| inst.default_turn_owner());
                    let turn = crate::session::PendingInitialTurn::continuation(
                        text,
                        attachments,
                        origin,
                        owner,
                    );
                    inst.pending_initial_turn = Some(turn.clone());
                    self.invalidate_disk_snapshots();
                    (turn, inst.source_profile.clone())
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
                .mutate_instance_persisted_with(id, |inst, clear| {
                    inst.pending_initial_turn = None;
                    *clear = PendingTurnClear::Any;
                    ((), None)
                })
                .await;
            if !matches!(outcome, Some(((), Err(_)))) {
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

    /// Run the mutation once and copy the fields in `MirroredFields` to disk.
    /// The per-session persist lock orders snapshots through their writes so
    /// a later snapshot cannot be overwritten by an earlier one.
    async fn mutate_instance_persisted<T, F>(self: &Arc<Self>, id: &str, mutate: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::session::Instance) -> T,
    {
        self.mutate_instance_persisted_with(id, |inst, _| (mutate(inst), None))
            .await
            .map(|(result, _persisted)| result)
    }

    /// [`Self::mutate_instance_persisted`] for a mutation that can be undone. Also reports
    /// whether the write reached disk. When it did not, the `Undo` the closure returned
    /// runs before the persist lock is released, so memory matches the durable state (or the
    /// hook records why it does not).
    async fn mutate_instance_persisted_with<T, F>(
        self: &Arc<Self>,
        id: &str,
        mutate: F,
    ) -> Option<(T, Result<(), QueuePersistFailed>)>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::session::Instance, &mut PendingTurnClear) -> (T, Option<Undo>),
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
            let mut pending_turn_clear = PendingTurnClear::None;
            let (r, undo) = mutate(inst, &mut pending_turn_clear);
            self.invalidate_disk_snapshots();
            (
                inst.source_profile.clone(),
                r,
                undo,
                MirroredFields {
                    pending_turn_clear,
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
                    scheduled_prompts: inst.scheduled_prompts.clone(),
                    queued_prompt_next_seq: inst.queued_prompt_next_seq,
                    prompt_receipts: inst.prompt_receipts.clone(),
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
            let require_row = undo.is_some();
            let written = match crate::session::Storage::new(&profile, service.file_watch.clone()) {
                Ok(storage) => storage
                    .update(|instances, _groups| {
                        if let Some(inst) = instances.iter_mut().find(|i| i.id == id_persist) {
                            let clear_pending = match &mirrored.pending_turn_clear {
                                PendingTurnClear::None => false,
                                PendingTurnClear::Any => true,
                                PendingTurnClear::Turn(id) => inst.pending_initial_turn.as_ref()
                                    .is_some_and(|turn| &turn.id == id),
                            };
                            if clear_pending {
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
                            inst.scheduled_prompts = mirrored.scheduled_prompts;
                            inst.queued_prompt_next_seq = mirrored.queued_prompt_next_seq;
                            inst.prompt_receipts = mirrored.prompt_receipts;
                            inst.idle_dormant_since = mirrored.idle_dormant_since;
                            inst.default_instructions_sent |= mirrored.default_instructions_sent;
                            // Monotone max, never `touch_last_accessed()`.
                            inst.last_accessed_at =
                                inst.last_accessed_at.max(mirrored.last_accessed_at);
                            Ok(true)
                        } else {
                            Ok(!require_row)
                        }
                    })
                    .unwrap_or(false),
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
            written.then_some(()).ok_or(QueuePersistFailed::RolledBack)
        })
        .await
        .unwrap_or(Err(QueuePersistFailed::Unconfirmed));
        Some((result, persisted))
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

    /// Test enqueue that ignores a failed write; callers use [`Self::enqueue_prompt_durably`].
    #[cfg(test)]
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

    /// [`Self::enqueue_prompt_durably`] for a fresh prompt that supersedes a queued rate-limit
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
        self.enqueue_prompt_durably(
            id,
            prompt_id,
            text,
            attachments,
            origin_device,
            sender,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    /// Commit the queue row before acknowledging it to the caller.
    pub(crate) async fn enqueue_prompt_durably(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin_device: Option<String>,
        sender: QueueSender,
        supersede_pending_turn: bool,
    ) -> Result<Option<QueuedPromptEntry>, QueuePersistFailed> {
        let outcome = self
            .mutate_instance_persisted_with(id, move |inst, clear| {
                let previous_row = inst
                    .queued_prompts
                    .iter()
                    .find(|q| q.id == prompt_id)
                    .cloned();
                let previous_seq = inst.queued_prompt_next_seq;
                let entry = enqueue_row(inst, prompt_id, text, attachments, origin_device, sender);
                let continuation = if supersede_pending_turn {
                    *clear = PendingTurnClear::Any;
                    inst.pending_initial_turn.take()
                } else if previous_row.is_none() {
                    let superseded = inst
                        .pending_initial_turn
                        .as_ref()
                        .and_then(|turn| turn.acp_restart_limit_at_ms().map(|limit| (turn, limit)))
                        .filter(|(_, limit)| {
                            crate::time::Timestamp::parse_rfc3339(&entry.created_at)
                                .is_ok_and(|at| at.as_millis() > *limit)
                        });
                    if let Some((turn, _)) = superseded {
                        *clear = PendingTurnClear::Turn(turn.id.clone());
                        inst.pending_initial_turn.take()
                    } else {
                        None
                    }
                } else {
                    None
                };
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
            Some((entry, Ok(()))) => Ok(Some(entry)),
            Some((_, Err(error))) => Err(error),
        }
    }

    /// Replace a queued prompt's text in place.
    ///
    /// The row becomes the user's: once a human rewrites the text, the sender no
    /// longer authored the message.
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
        if self.flush_prompt_outcome(id).await.is_err() {
            return EditQueuedOutcome::PersistFailed;
        }
        let outcome = self
            .mutate_instance_persisted_with(id, move |inst, _| {
                if prompt_receipt(inst, &prompt_id) == Some(PromptReceipt::DeliveryUnknown)
                    && inst.queued_prompts.iter().any(|row| row.id == prompt_id)
                {
                    return (EditQueuedOutcome::DeliveryUnknown, None);
                }
                match inst.queued_prompts.iter_mut().find(|q| q.id == prompt_id) {
                    Some(q) if text.trim().is_empty() && q.attachments.is_empty() => {
                        (EditQueuedOutcome::WouldEmpty, None)
                    }
                    Some(q) if q.text == text => (EditQueuedOutcome::Updated, None),
                    Some(q) => {
                        let previous = q.clone();
                        q.text = text;
                        q.owner = SessionCaller::User;
                        tracing::debug!(
                            target: "acp.queue",
                            session = %inst.id,
                            prompt_id = %q.id,
                            text_len = q.text.len(),
                            "queued prompt edited"
                        );
                        let undo: Undo = Box::new(move |inst| {
                            if let Some(row) =
                                inst.queued_prompts.iter_mut().find(|q| q.id == previous.id)
                            {
                                *row = previous;
                            }
                        });
                        (EditQueuedOutcome::Updated, Some(undo))
                    }
                    None => (EditQueuedOutcome::NotFound, None),
                }
            })
            .await;
        match outcome {
            Some((EditQueuedOutcome::Updated, Err(_))) => EditQueuedOutcome::PersistFailed,
            Some((outcome, _)) => outcome,
            None => EditQueuedOutcome::NotFound,
        }
    }

    /// Remove a queued prompt by id under the same guard as the drain, unless the Client
    /// withdrew `removal` first.
    pub(crate) async fn remove_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        removal: Option<&str>,
    ) -> Result<QueuedRemoval, QueuePersistFailed> {
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return Ok(QueuedRemoval::NotQueued);
        };
        let seen = removal.and_then(|token| {
            self.withdrawn_removals
                .lock()
                .expect("withdrawn removals mutex poisoned")
                .get(id, token)
        });
        match seen {
            Some(RemovalToken::Withdrawn) => return Ok(QueuedRemoval::Withdrawn),
            Some(RemovalToken::Removed) => return Ok(QueuedRemoval::Removed),
            None => {}
        }
        self.flush_prompt_outcome(id).await?;
        let present = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|inst| inst.id == id) else {
                return Ok(QueuedRemoval::NotQueued);
            };
            let present = inst.queued_prompts.iter().any(|row| row.id == prompt_id);
            if !present && prompt_receipt(inst, &prompt_id).is_some() {
                return Ok(QueuedRemoval::NotQueued);
            }
            present
        };
        // A single removal can reach the Daemon before the pending enqueue.
        self.clear_prompt_ids(id, &[prompt_id]).await?;
        if let (true, Some(token)) = (present, removal) {
            // A held row keeps its DeliveryUnknown receipt, so keep learns of the removal here.
            self.withdrawn_removals
                .lock()
                .expect("withdrawn removals mutex poisoned")
                .record(id, token.to_owned(), RemovalToken::Removed);
        }
        Ok(if present {
            QueuedRemoval::Removed
        } else {
            QueuedRemoval::NotQueued
        })
    }

    /// Withdraw a Client's unanswered removals and report what became of the row. It takes the
    /// removal's guard, so once it returns none of `removals` can change the row while it is
    /// queued. A prompt with neither row nor receipt may still be on its way: the removal is
    /// carried out for it.
    pub(crate) async fn keep_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        removals: Vec<String>,
    ) -> Result<KeptRow, QueuePersistFailed> {
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return Ok(KeptRow::default());
        };
        let (queued, receipt) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|inst| inst.id == id) else {
                return Ok(KeptRow::default());
            };
            (
                inst.queued_prompts.iter().any(|row| row.id == prompt_id),
                prompt_receipt(inst, &prompt_id),
            )
        };
        if !queued && receipt.is_none() {
            self.clear_prompt_ids(id, std::slice::from_ref(&prompt_id))
                .await?;
        }
        // Held while tokens are let go: no Session can appear, and be kept in, meanwhile.
        let instances = self.instances.read().await;
        let mut withdrawn = self
            .withdrawn_removals
            .lock()
            .expect("withdrawn removals mutex poisoned");
        withdrawn.release(id, &instances);
        if queued {
            return if withdrawn.withdraw_queued(id, &prompt_id, removals) {
                Ok(KeptRow {
                    queued: true,
                    cleared: false,
                })
            } else {
                Err(QueuePersistFailed::Unconfirmed)
            };
        }
        let removed = removals
            .iter()
            .any(|token| withdrawn.get(id, token) == Some(RemovalToken::Removed));
        for token in removals {
            withdrawn.record(id, token, RemovalToken::Withdrawn);
        }
        Ok(KeptRow {
            queued: false,
            cleared: removed || matches!(receipt, None | Some(PromptReceipt::Cleared)),
        })
    }

    /// A selected enqueue from another tab may still be in transit.
    pub(crate) async fn clear_queued_prompts(
        self: &Arc<Self>,
        id: &str,
        ids: Vec<String>,
    ) -> Result<(), QueuePersistFailed> {
        if ids.is_empty() {
            return Ok(());
        }
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return Ok(());
        };
        self.flush_prompt_outcome(id).await?;
        self.clear_prompt_ids(id, &ids).await
    }

    async fn clear_prompt_ids(
        self: &Arc<Self>,
        id: &str,
        ids: &[String],
    ) -> Result<(), QueuePersistFailed> {
        let removed = self
            .persist_prompt_receipts(id, ids, Some(PromptReceipt::Cleared))
            .await?;
        self.delete_queued_attachments(id, removed);
        Ok(())
    }

    fn delete_queued_attachments(&self, id: &str, rows: Vec<QueuedPromptEntry>) {
        for row in rows {
            self.acp_event_store
                .delete_pending_attachments_for_ref(id, &row.id);
        }
    }

    /// The queue is proof of acceptance until its rows are retired with receipts.
    /// Callers hold the submission guard across this lookup and their mutation.
    pub(crate) async fn prompt_admission(
        &self,
        id: &str,
        prompt_id: &str,
    ) -> Option<PromptAdmission> {
        let instances = self.instances.read().await;
        let row = instances.iter().find(|row| row.id == id)?;
        if let Some(receipt) = prompt_receipt(row, prompt_id) {
            return Some(PromptAdmission::Recorded(receipt));
        }
        row.queued_prompts
            .iter()
            .find(|q| q.id == prompt_id)
            .cloned()
            .map(|row| PromptAdmission::Queued(Box::new(row)))
    }

    pub(crate) async fn queue_has_unconfirmed_prompt(&self, id: &str) -> bool {
        self.instances
            .read()
            .await
            .iter()
            .find(|inst| inst.id == id)
            .is_some_and(has_unconfirmed_queued_prompt)
    }

    /// A lost reply can be retried while the confirmed handoff still awaits its write.
    /// Keep new submissions behind that write under the submission guard.
    pub(crate) async fn check_prompt_retry(
        self: &Arc<Self>,
        id: &str,
        prompt_id: Option<&str>,
    ) -> Result<Option<PromptAdmission>, QueuePersistFailed> {
        let flush = self.flush_prompt_outcome(id).await;
        let Some(prompt_id) = prompt_id else {
            return flush.map(|()| None);
        };
        if let Err(error) = flush {
            let pending = self.pending_prompt_outcome(id);
            return match pending {
                Some(PendingPromptOutcome::Ordinary {
                    ids,
                    receipt: Some(PromptReceipt::Delivered),
                }) if ids.iter().any(|pid| pid == prompt_id) => {
                    Ok(Some(PromptAdmission::Recorded(PromptReceipt::Delivered)))
                }
                Some(PendingPromptOutcome::Ordinary { ids, .. })
                    if ids.iter().any(|pid| pid == prompt_id) =>
                {
                    Err(error)
                }
                _ => {
                    let instances = self.instances.read().await;
                    instances
                        .iter()
                        .find(|inst| inst.id == id)
                        .and_then(|inst| prompt_receipt(inst, prompt_id))
                        .map(|receipt| Some(PromptAdmission::Recorded(receipt)))
                        .ok_or(error)
                }
            };
        }
        Ok(self.prompt_admission(id, prompt_id).await)
    }

    fn pending_prompt_outcome(&self, id: &str) -> Option<PendingPromptOutcome> {
        self.pending_prompt_outcomes
            .lock()
            .expect("pending prompt outcomes mutex poisoned")
            .get(id)
            .cloned()
    }

    /// Waits while a finished handoff's receipt is being saved, not while one is still sending.
    pub(crate) async fn wait_for_receipt_save(&self, id: &str) {
        loop {
            let ended = self.prompt_handoff_ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            let handing_off = self.active_prompt_handoffs.lock().contains_key(id);
            if !handing_off || self.pending_prompt_outcome(id).is_none() {
                return;
            }
            ended.await;
        }
    }

    /// Retry a known outcome under the caller's submission guard.
    async fn flush_prompt_outcome(self: &Arc<Self>, id: &str) -> Result<(), QueuePersistFailed> {
        if let Some(outcome) = self.pending_prompt_outcome(id) {
            match outcome {
                PendingPromptOutcome::Ordinary { ids, receipt } => {
                    let retired = self.persist_prompt_receipts(id, &ids, receipt).await?;
                    self.delete_queued_attachments(id, retired);
                }
                PendingPromptOutcome::Scheduled { prompt_id } => {
                    self.settle_scheduled_prompt(id, &prompt_id).await?;
                }
            }
            self.pending_prompt_outcomes
                .lock()
                .expect("pending prompt outcomes mutex poisoned")
                .remove(id);
        }
        Ok(())
    }

    /// Store the failure, or keep it for [`Self::retry_prompt_outcomes`].
    fn record_failed_handoff(&self, id: &str, row_id: String, failure: PromptHandoffFailure) {
        let supervisor = &self.acp_supervisor;
        if !supervisor.publish_prompt_handoff_failed(id, row_id.clone(), failure.clone()) {
            let unstored = (id.to_string(), row_id, failure);
            self.unstored_handoffs.lock().push(unstored);
        }
    }

    async fn retry_failed_handoffs(&self) {
        if self.unstored_handoffs.lock().is_empty() {
            return;
        }
        let instances = self.instances.read().await;
        let live: Vec<_> = instances.iter().map(|i| i.id.clone()).collect();
        drop(instances);
        // Locked through the writes, so none lands after `forget_failed_handoffs`.
        self.unstored_handoffs
            .lock()
            .retain(|(id, row_id, failure)| {
                let supervisor = &self.acp_supervisor;
                live.contains(id)
                    && !supervisor.publish_prompt_handoff_failed(
                        id,
                        row_id.clone(),
                        failure.clone(),
                    )
            });
    }

    /// Drop the failures kept for a topic about to be deleted: a later write would recreate it.
    pub(crate) fn forget_failed_handoffs(&self, id: &str) {
        self.unstored_handoffs
            .lock()
            .retain(|(kept, ..)| kept != id);
    }

    /// Persist known outcomes even if their workers are now busy or stopped.
    pub(super) async fn retry_prompt_outcomes(self: &Arc<Self>) {
        self.retry_failed_handoffs().await;
        let ids: Vec<_> = self
            .pending_prompt_outcomes
            .lock()
            .expect("pending prompt outcomes mutex poisoned")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            if let Some(_submission) = self.try_prompt_submission(&id).await {
                let _ = self.flush_prompt_outcome(&id).await;
            } else if self.admits_turn(&SessionCaller::User, &id).await.is_err() {
                self.pending_prompt_outcomes
                    .lock()
                    .expect("pending prompt outcomes mutex poisoned")
                    .remove(&id);
            }
        }
    }

    /// Keep rows through reservation and retire them together with their final receipts.
    async fn persist_prompt_receipts(
        self: &Arc<Self>,
        id: &str,
        ids: &[String],
        receipt: Option<PromptReceipt>,
    ) -> Result<Vec<QueuedPromptEntry>, QueuePersistFailed> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let outcome = self
            .mutate_instance_persisted_with(id, |inst, _| {
                let prior_queue = inst.queued_prompts.clone();
                let prior_receipts = inst.prompt_receipts.clone();
                let receipts = inst.prompt_receipts.get_or_insert_with(IndexMap::new);
                for id in ids {
                    let key = prompt_receipt_key(id);
                    match receipt {
                        // Clear may retire a held row, but cannot change an earlier outcome.
                        Some(PromptReceipt::Cleared) if receipts.contains_key(&key) => continue,
                        Some(receipt) => {
                            receipts.shift_remove(&key);
                            receipts.insert(key, receipt);
                        }
                        None => {
                            receipts.shift_remove(&key);
                        }
                    }
                }
                evict_oldest_settled(receipts, PromptReceiptScope::Ordinary);
                if receipts.is_empty() {
                    inst.prompt_receipts = None;
                }
                let mut removed = Vec::new();
                if matches!(
                    receipt,
                    Some(PromptReceipt::Delivered | PromptReceipt::Cleared)
                ) {
                    inst.queued_prompts.retain(|row| {
                        if ids.contains(&row.id) {
                            removed.push(row.clone());
                            false
                        } else {
                            true
                        }
                    });
                }
                let undo: Undo = Box::new(move |inst| {
                    inst.prompt_receipts = prior_receipts;
                    inst.queued_prompts = prior_queue;
                });
                (removed, Some(undo))
            })
            .await;
        match outcome {
            Some((removed, persisted)) => persisted.map(|()| removed),
            None => Err(QueuePersistFailed::RolledBack),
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

    pub(crate) async fn queued_prompt_views(
        &self,
        id: &str,
    ) -> Vec<crate::daemon::QueuedPromptView> {
        let instances = self.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return Vec::new();
        };
        let active = self.active_prompt_handoffs.lock().get(id).cloned();
        let mut rows: Vec<_> = inst
            .queued_prompts
            .iter()
            .filter_map(|entry| {
                let held = prompt_receipt(inst, &entry.id) == Some(PromptReceipt::DeliveryUnknown);
                if held && active.as_ref().is_some_and(|ids| ids.contains(&entry.id)) {
                    return None;
                }
                Some(crate::daemon::QueuedPromptView {
                    held,
                    entry: entry.clone(),
                })
            })
            .collect();
        rows.sort_by_key(|row| row.entry.seq);
        rows
    }

    /// The daemon's live control state for a session, folded once at the
    /// publish choke point and hydrated from the event log on a cache miss.
    ///
    /// This is the daemon's only non-lagging answer to "is a turn in flight":
    /// `ChannelSink::publish_persisted` folds each event in as it records it,
    /// whereas `Instance.status` is a mirror the broadcast listener applies
    /// afterwards, one serial task behind every session's event stream.
    ///
    /// The fold is cached because rebuilding it means reading and decoding the
    /// session's log (68ms at 20k events, 342ms at 100k). A miss starts from the
    /// persisted checkpoint and replays only the events after it.
    pub(crate) async fn fold_control_state(&self, id: &str) -> crate::acp::state::AcpState {
        self.try_fold_control_state(id).await.unwrap_or_else(|| {
            use crate::acp::state::{AcpSessionId, AcpState, AgentName};
            // The read failed or the blocking pool panicked or shut down. Assume
            // a turn is in flight so a caller never mistakes this for idle.
            let mut fallback =
                AcpState::new(AcpSessionId(id.to_string()), AgentName(String::new()), None);
            fallback.turn_active = true;
            fallback
        })
    }

    /// [`Self::fold_control_state`], but `None` when the fold could not be read.
    /// A failed read answers with an empty fold, which a caller checking for a
    /// pending request must not mistake for an answered one.
    pub(crate) async fn try_fold_control_state(
        &self,
        id: &str,
    ) -> Option<crate::acp::state::AcpState> {
        use crate::acp::state::AgentName;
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
        // The hydrate closure runs under the cache's per-session lock and does a locking
        // SQLite scan, so the whole thing goes off the runtime rather than just the scan.
        let hydrated = tokio::task::spawn_blocking(move || {
            let mark = cache.unresolved_mark(&sid);
            let (fold, replay_boundary, read_ok) = cache.get_or_hydrate_checked(&sid, |gate| {
                let (fold, at_mark) =
                    crate::acp::control_cache::hydrate(&store, &sid, agent, model, mark, gate);
                if let (Some(seq), Some(status)) = (mark, at_mark) {
                    cache.resolve_mark(&sid, seq, status);
                }
                fold
            });
            // Keep the fold off the async stack while checking the worker.
            (Box::new(fold), replay_boundary, read_ok)
        })
        .await;
        // A failed read, or a blocking pool that panicked or shut down, has no verdict.
        let Ok((mut fold, replay_boundary, read_ok)) = hydrated else {
            return None;
        };
        if !read_ok {
            return None;
        }
        self.confirm_replayed_turn(id, &mut fold.state, replay_boundary)
            .await;
        let crate::acp::control_cache::ControlFold { state, .. } = *fold;
        Some(state)
    }

    pub(super) async fn confirm_replayed_turn(
        &self,
        id: &str,
        fold: &mut crate::acp::state::AcpState,
        replay_boundary: Option<u64>,
    ) {
        let (Some(seq), Some(identity), Some(boundary)) =
            (fold.turn_seq, fold.turn_identity, replay_boundary)
        else {
            return;
        };
        if seq < boundary && self.acp_supervisor.live_turn_identity(id).await != Some(identity) {
            fold.clear_turn_token();
        }
    }

    /// Whether an event that bears a status (`status_policy`, as the live listener filters) has
    /// a seq in `(after, upto]`, where `upto` is the `last_seq` of the fold being judged: a later
    /// event isn't in that fold's projection. A read that fails answers false, so a Retry's
    /// Starting holds until a status-bearing frame, its rollback, or the next recovery moves it.
    pub(crate) async fn reports_status_after(&self, id: &str, after: u64, upto: u64) -> bool {
        const PAGE: usize = 256;
        let store = Arc::clone(&self.acp_event_store);
        let sid = id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut since = after;
            while since < upto {
                let page = store.replay_page(&sid, since, Some(PAGE));
                if page
                    .events
                    .iter()
                    .take_while(|(seq, _)| *seq <= upto)
                    .any(|(_, event)| crate::server::acp_events::status_policy(event).is_some())
                {
                    return true;
                }
                match page.last_scanned_seq {
                    Some(last) if page.has_more && last > since => since = last,
                    _ => return false,
                }
            }
            false
        })
        .await
        .unwrap_or(false)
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
        let cached = self.try_fold_control_state(id).await;
        if let Some(fold) = cached.as_ref().filter(|fold| fold.last_seq == seq) {
            tracing::debug!(
                target: "acp.sidebar_projection",
                session = %id,
                since = seq,
                seq,
                folded = 0,
                "projected sidebar status from the cached fold"
            );
            return Some(fold.sidebar_status());
        }
        // After a failed hydrate the bounded replay can still succeed.
        let fold = cached.unwrap_or_else(|| {
            let id = AcpSessionId(id.to_string());
            AcpState::new(id, AgentName(String::new()), None)
        });
        let store = Arc::clone(&self.acp_event_store);
        let sid = id.to_string();
        let since = fold.last_seq;
        let behind = fold.last_seq > seq;
        tokio::task::spawn_blocking(move || {
            if behind {
                let (mut state, since, tail) =
                    match crate::acp::control_cache::checkpoint_through(&store, &sid, seq) {
                        Some(resumed) => resumed,
                        None => {
                            let fresh = AcpSessionId(sid.clone());
                            let fresh = AcpState::new(fresh, AgentName(String::new()), None);
                            (fresh, 0, store.try_replay_through(&sid, 0, seq).ok()?)
                        }
                    };
                let mut folded = 0usize;
                let mut found_event = since > 0;
                for (at, event) in tail {
                    found_event = true;
                    if state.apply_event(at, event).is_ok() {
                        folded += 1;
                    }
                }
                tracing::debug!(
                    target: "acp.sidebar_projection",
                    session = %sid,
                    since,
                    seq,
                    folded,
                    "projected sidebar status from the event log"
                );
                return found_event.then(|| state.sidebar_status());
            }
            let mut state = fold;
            let mut folded = 0usize;
            for (at, event) in store.try_replay_through(&sid, since, seq).ok()? {
                if state.apply_event(at, event).is_ok() {
                    folded += 1;
                }
            }
            tracing::debug!(
                target: "acp.sidebar_projection",
                session = %sid,
                since,
                seq,
                folded,
                "projected sidebar status from the cached fold"
            );
            Some(state.sidebar_status())
        })
        .await
        .ok()
        .flatten()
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
        {
            let mut drains = self
                .pending_drains
                .lock()
                .expect("pending_drains mutex poisoned");
            if !drains.insert(id.to_string()) {
                return;
            }
        }
        let _claim = PendingDrainGuard {
            service: Arc::clone(self),
            id: id.to_string(),
        };
        // Non-vivifying, for the same reason as the pending-initial drain.
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        // A maintenance tick may schedule a drain after shutdown has closed admissions.
        if self.work.shutdown.is_cancelled() {
            return;
        }
        if self.flush_prompt_outcome(id).await.is_err() {
            return;
        }

        let queue = {
            let instances = self.instances.read().await;
            let Some(inst) = instances.iter().find(|i| i.id == id) else {
                return;
            };
            if inst.terminal_handoff.is_some()
                || !inst.is_structured()
                || inst.is_archived()
                || inst.is_snoozed()
                || inst.is_trashed()
                || !matches!(
                    inst.status,
                    crate::session::Status::Idle
                        | crate::session::Status::Running
                        | crate::session::Status::Error
                )
            {
                return;
            }
            if has_unconfirmed_queued_prompt(inst) {
                return;
            }
            let mut queue = inst.queued_prompts.clone();
            queue.sort_by_key(|e| e.seq);
            if queue.is_empty() {
                return;
            }
            queue
        };

        let control = self.fold_control_state(id).await;
        if !control.accepts_queue_drain() {
            return;
        }

        // Leading batch up to a clear or compact boundary. Publication reuses this profile, so a
        // settings change during delivery cannot reclassify a row the batch already cut.
        let Some(classified) = self.agent_profile(id, None).await else {
            return;
        };
        let (sub, combined) = queue_drain_batch(&queue, &classified.execution);
        if classified.execution.is_clear_command(&combined) && control.has_active_background_agent()
        {
            return;
        }
        let (caller, origin) = (sub[0].owner.clone(), sub[0].origin);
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
            let _ = self.clear_prompt_ids(id, &sent_ids).await;
            return;
        }

        // Deliver as a fresh turn on the live worker.
        if let Err(e) = self
            .send_classified_turn(
                &caller,
                id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text: &combined,
                    attachments: &attachments,
                    woke_idle_dormant: false,
                    prompt_ids: sent_ids.clone(),
                    synthesized: false,
                    origin,
                    no_revive: false,
                },
                Some(classified),
            )
            .await
        {
            if let Some(reason) = e.mode_refusal() {
                // A retry cannot succeed. Retire the rows only once the rejection is stored, so
                // the prompt text survives a failed write and the next drain retries.
                tracing::warn!(target: "acp.queue", session = %id, "queued prompts refused: {reason}");
                if self.acp_supervisor.publish_prompt_rejected(
                    id,
                    MODE_NOT_APPLIED,
                    combined,
                    &attachments,
                ) {
                    if let Err(error) = self.clear_prompt_ids(id, &sent_ids).await {
                        tracing::warn!(target: "acp.queue", session = %id, "refused queue rows not retired: {error:?}");
                        self.pending_prompt_outcomes
                            .lock()
                            .expect("pending prompt outcomes mutex poisoned")
                            .insert(
                                id.to_string(),
                                PendingPromptOutcome::Ordinary {
                                    ids: sent_ids.into(),
                                    receipt: Some(PromptReceipt::Cleared),
                                },
                            );
                    }
                }
                return;
            }
            if !matches!(e, SendTurnError::AgentChanged) {
                tracing::warn!(target: "acp.queue", session = %id, "queue drain delivery failed: {e}");
            }
            return;
        }
        tracing::info!(
            target: "acp.queue",
            session = %id,
            rows = sent_ids.len(),
            "queued prompts delivered"
        );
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
        self.mutate_instance_persisted(id, |inst| {
            if inst.is_idle_dormant() {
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
    /// 1. **Decide and dispatch under one hold.** Dispatch reads
    ///    [`Self::fold_control_state`], and the fold flips to `turn_active` at
    ///    the publish choke point inside `send_turn`. Deciding under this lock
    ///    means the loser of a race reads the winner's publish and parks,
    ///    rather than pushing a second `ClientCmd::Prompt` at a busy agent that
    ///    answers `PromptRejected(agent_busy)` after the queue row is retired.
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
    ) -> crate::acp::dispatch::PromptDispatch {
        let running = self.acp_supervisor.is_running(id).await;
        if no_revive && !running {
            return crate::acp::dispatch::PromptDispatch::Queued {
                reason: crate::acp::dispatch::QueueReason::WorkerDown,
            };
        }
        // Settled here, under the guard, rather than probed by each handler before it
        // claims one.
        let rate_limit_parked = !running && !idle_dormant && self.is_rate_limit_parked(id).await;
        let liveness = crate::acp::dispatch::WorkerLiveness {
            running,
            idle_dormant,
            rate_limit_parked,
        };
        let dispatch = crate::acp::dispatch::decide(&self.fold_control_state(id).await, liveness);
        crate::acp::dispatch::hold_solo_command(dispatch, self.is_solo_command(id, text).await)
    }

    async fn is_solo_command(&self, id: &str, text: &str) -> bool {
        self.agent_profile(id, Some(text))
            .await
            .is_some_and(|classified| classified.execution.is_solo_command(text))
    }

    /// The agent and execution that classify the session's prompts: its worker's agent, else the
    /// agent its next spawn picks. Queue boundaries, solo-command holds, publication and the advertised
    /// aliases share this identity. Given `text` that is not a slash command, a worker's execution
    /// skips the configuration read. `None` for an unknown session.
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
        if let Some(pinned) = self.acp_supervisor.pinned(id).await {
            if text.is_some_and(|t| !crate::acp::agent_profiles::could_be_declared_alias(t)) {
                return Some(pinned);
            }
            return Some(pinned.live(&source_profile, &project_path).await);
        }
        let agent = match self.acp_supervisor.worker_agent_key(id).await {
            Some(key)
                if text
                    .is_some_and(|t| !crate::acp::agent_profiles::could_be_declared_alias(t)) =>
            {
                let execution = crate::acp::agent_profiles::resolve(&key).execution.clone();
                return Some(Classified {
                    agent: key,
                    execution,
                });
            }
            Some(key) => SessionAgent::Worker(key),
            None => next,
        };
        Some(agent.classify(&source_profile, &project_path).await)
    }

    /// `pinned` under the session's configuration, as [`Self::agent_profile`] reads a pin.
    /// A plugin's message resets only with an alias core itself drives for the agent; a
    /// declared alias reaches the agent as text.
    async fn plugin_message_execution(
        &self,
        id: &str,
        classified: crate::acp::supervisor::Classified,
    ) -> crate::acp::agent_profiles::Execution {
        let config = {
            let instances = self.instances.read().await;
            instances.iter().find(|i| i.id == id).map(|inst| {
                (
                    inst.source_profile.clone(),
                    std::path::PathBuf::from(&inst.project_path),
                )
            })
        };
        let Some((profile, project_path)) = config else {
            let core = &crate::acp::agent_profiles::resolve(&classified.agent).execution;
            return classified.execution.resets_only_as(core);
        };
        classified.for_plugin_message(&profile, &project_path).await
    }

    async fn live_pin(
        &self,
        id: &str,
        pinned: crate::acp::supervisor::Classified,
    ) -> crate::acp::supervisor::Classified {
        let config = {
            let instances = self.instances.read().await;
            instances.iter().find(|i| i.id == id).map(|inst| {
                (
                    inst.source_profile.clone(),
                    std::path::PathBuf::from(&inst.project_path),
                )
            })
        };
        match config {
            Some((profile, project_path)) => pinned.live(&profile, &project_path).await,
            None => pinned,
        }
    }

    /// The session's container is gone, so it waits for an explicit start or for the container
    /// to exist again (#6971). `None` when the log can't be read.
    pub(crate) async fn waits_on_missing_container(&self, id: &str) -> Option<bool> {
        let container = self
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| crate::acp::supervisor::enabled_container(i.sandbox_info.as_ref()));
        let Some(container) = container else {
            return Some(false);
        };
        let logged = crate::server::acp_reconciler::query_flushed(
            &self.acp_supervisor,
            &self.acp_event_store,
            id,
            "missing container",
            |store, id| store.logged_missing_container(id),
        )
        .await??;
        if !logged {
            return Some(false);
        }
        Some(crate::acp::supervisor::container_remains(&container).await != Some(true))
    }

    /// See [`crate::acp::dispatch::WorkerLiveness::rate_limit_parked`].
    async fn is_rate_limit_parked(&self, id: &str) -> bool {
        let store = Arc::clone(&self.acp_event_store);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.rate_limit_park(&id).is_some())
            .await
            .unwrap_or(false)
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
    /// The trust dialog although pre-trust was in effect: AoE's trust write was
    /// refused or missed, so a new Session would ask again.
    FolderTrustRefused,
    BypassNotAccepted,
    /// A status rule shows the agent on a dialog or question for a person.
    AgentWaiting,
    /// A bundled fallback without a pane detector could not read its screen, so AoE
    /// could not rule out a dialog: the Oh My Pi install text applies.
    OmpUnreadable,
    /// A person's unsent text is in the input box.
    InputLineBusy,
    /// The agent drew a dialog of its own over the input box; the declaration's
    /// `blocked_markers` name it.
    DeclaredBlock,
    /// An owned Session's visible rows could not be read, so no dialog check ran.
    PaneUnreadable,
}

impl TerminalPromptBlocker {
    /// Recognizes the dialogs from the plain-text screen of a Claude Code pane.
    /// `pre_trusted` is asked only when the trust dialog shows.
    pub(crate) fn detect(
        tool: &str,
        screen: &str,
        pre_trusted: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if tool != "claude" {
            return None;
        }
        let screen = screen.to_lowercase();
        if screen.contains("yes, i trust this folder") {
            Some(if pre_trusted() {
                Self::FolderTrustRefused
            } else {
                Self::FolderNotTrusted
            })
        } else if screen.contains("yes, i accept") && screen.contains("bypass permissions mode") {
            Some(Self::BypassNotAccepted)
        } else {
            None
        }
    }

    /// A blocked marker the tool's own declaration supplies. Ready markers can
    /// only say the input box exists, so the plugin that knows the agent's
    /// chrome also names the screens where that box is not the thing taking
    /// input.
    pub(crate) fn declared(markers: &[String], screen: &str) -> Option<Self> {
        let screen = screen.to_lowercase();
        markers
            .iter()
            .any(|marker| screen.contains(marker))
            .then_some(Self::DeclaredBlock)
    }

    pub(crate) fn code(self) -> crate::daemon::ApiErrorCode {
        use crate::daemon::ApiErrorCode;
        match self {
            Self::FolderNotTrusted => ApiErrorCode::AgentFolderNotTrusted,
            Self::FolderTrustRefused => ApiErrorCode::AgentFolderTrustRefused,
            Self::BypassNotAccepted => ApiErrorCode::AgentBypassNotAccepted,
            Self::AgentWaiting => ApiErrorCode::AgentWaiting,
            Self::OmpUnreadable => ApiErrorCode::AgentWaiting,
            Self::InputLineBusy => ApiErrorCode::InputLineBusy,
            Self::DeclaredBlock => ApiErrorCode::AgentBlocked,
            Self::PaneUnreadable => ApiErrorCode::AgentBlocked,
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
            Self::FolderTrustRefused => f.write_str(
                "Claude Code is asking whether to trust this folder although pre-trust is on, so \
                 the prompt was not typed. AoE could not mark the folder trusted; the Daemon log \
                 may say why (often an invalid ~/.claude.json, or a before_session hook that moves \
                 CLAUDE_CONFIG_DIR or HOME). Trust the folder in the session, then send the prompt.",
            ),
            Self::BypassNotAccepted => f.write_str(
                "Claude Code is asking you to accept Bypass Permissions mode, so the prompt was not \
                 typed. Open the session once and accept it.",
            ),
            Self::AgentWaiting => f.write_str(
                "The agent is waiting on a dialog or question in its terminal, so the prompt was not \
                 typed. Answer it in the session, then send the prompt.",
            ),
            Self::OmpUnreadable => f.write_str(
                "AoE could not read Oh My Pi's screen, so the prompt was not typed. Install the Oh My Pi plugin with `aoe plugin install gh:agent-of-empires/plugin-omp`, or update it to 0.9.1 or later. You can also type the prompt in the session's terminal.",
            ),
            Self::InputLineBusy => f.write_str(
                "The agent's input box holds text someone typed and has not sent, so the prompt \
                 was not typed. Send it yourself once the box is clear.",
            ),
            Self::DeclaredBlock => f.write_str(
                "The agent is showing a dialog of its own, so the prompt was not typed. Answer it \
                 in the terminal and send the task yourself once the input box is back.",
            ),
            Self::PaneUnreadable => f.write_str(
                "The agent's terminal rows could not be read, so the prompt was not typed in case a \
                 dialog is open. Send the task yourself once the session is readable.",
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
    if let Some(blocker) =
        TerminalPromptBlocker::detect(&instance.tool, &screen, || instance.pre_trust_in_effect())
    {
        return Err(blocker.into());
    }
    if let Some(blocker) = TerminalPromptBlocker::declared(&instance.blocked_markers(), &screen) {
        return Err(blocker.into());
    }
    if instance.input_line_of(&capture) == crate::tmux::InputLine::Draft {
        return Err(TerminalPromptBlocker::InputLineBusy.into());
    }
    let markers = instance.ready_markers();
    if markers.is_empty() {
        // No marker says the box is drawn, but a status rule can still show the
        // agent parked on a question for a person: never type into that. A bundled
        // fallback without a pane detector cannot rule out a dialog either, so hold
        // its prompt when no matching rule decides; a launch-only plugin agent keeps
        // the documented allowance. A detected busy or error screen is affirmative
        // evidence that the composer is not accepting input, whatever the agent.
        match instance.detect_pane_for_input(&instance.source_profile, tmux, (&capture, 0), pane) {
            Some((Some(crate::session::Status::Waiting), _)) => {
                return Err(TerminalPromptBlocker::AgentWaiting.into());
            }
            Some((Some(crate::session::Status::Running | crate::session::Status::Error), _)) => {
                return Ok(false);
            }
            None if {
                let rules_tool = crate::tmux::status_rules::detection_tool(
                    &instance.source_profile,
                    &instance.tool,
                    &instance.detect_as,
                );
                crate::tmux::status_rules::matched_rule(
                    &instance.source_profile,
                    &rules_tool,
                    &screen,
                ) == Some(crate::session::Status::Waiting)
            } =>
            {
                return Err(TerminalPromptBlocker::AgentWaiting.into());
            }
            None if crate::tmux::no_detector_verdict(
                &instance.source_profile,
                &instance.tool,
                &instance.detect_as,
                Some(&screen),
            ) == crate::tmux::NoDetectorVerdict::Waiting =>
            {
                return Err(TerminalPromptBlocker::OmpUnreadable.into());
            }
            None if crate::tmux::no_detector_verdict(
                &instance.source_profile,
                &instance.tool,
                &instance.detect_as,
                Some(&screen),
            ) == crate::tmux::NoDetectorVerdict::NotYet =>
            {
                return Ok(false);
            }
            Some((None, crate::session::PANE_UNREADABLE_RULE)) => {
                return Err(TerminalPromptBlocker::PaneUnreadable.into());
            }
            _ => {}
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
    let blocked = instance.blocked_markers();
    let deadline = std::time::Instant::now() + budget;
    if markers.is_empty() {
        let grace = budget.min(MARKERLESS_READY_WAIT);
        let started = std::time::Instant::now();
        wait_for_running_agent(instance, grace)?;
        // A live process is not a drawn input box: hold the rest of the
        // allowance so keys are not dropped while the agent is still starting.
        std::thread::sleep(grace.saturating_sub(started.elapsed()));
        wait_out_markerless_busy(instance, deadline, budget)?;
    } else {
        // A probe error is "not ready yet" while the pane is still starting; the
        // last one is reported only when the budget runs out.
        loop {
            let probe =
                crate::server::api::sessions::ready_agent_session_for_automatic_input(instance);
            if matches!(probe, Ok(Some(_))) {
                break;
            }
            if std::time::Instant::now() >= deadline {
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
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let tmux = instance.tmux_session()?;
        let ready = tmux
            .wait_until_ready_unless(remaining, &markers, |screen| {
                TerminalPromptBlocker::detect(&instance.tool, screen, || {
                    instance.pre_trust_in_effect()
                })
                .or_else(|| TerminalPromptBlocker::declared(&blocked, screen))
            })
            .map_err(anyhow::Error::from)?;
        anyhow::ensure!(
            ready,
            "the agent was not ready within {}s",
            budget.as_secs()
        );
    }
    let tmux = instance.tmux_session()?;
    // A person's draft is "not yet" too, until the budget runs out.
    if let Some(pane) =
        crate::server::api::sessions::ready_agent_pane_for_automatic_input(instance)?
    {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        // The wait reads the pane until the box clears, so a declared dialog that appears
        // during it is refused on that same read instead of after the box is already clear.
        let declarations = (!blocked.is_empty())
            .then_some(|screen: &str| TerminalPromptBlocker::declared(&blocked, screen));
        match instance.wait_for_input_line_unless(&tmux, &pane, remaining, declarations) {
            crate::tmux::InputLineWait::Cleared => {}
            crate::tmux::InputLineWait::Busy => {
                return Err(TerminalPromptBlocker::InputLineBusy.into())
            }
            crate::tmux::InputLineWait::Blocked(blocker) => return Err(blocker.into()),
            crate::tmux::InputLineWait::Unreadable => {
                anyhow::bail!("the agent's pane could not be read, so the prompt was not typed")
            }
        }
    }
    Ok(())
}

/// Holds a markerless prompt while the pane shows a busy or error status, up to
/// the delivery's deadline.
fn wait_out_markerless_busy(
    instance: &Instance,
    deadline: std::time::Instant,
    budget: std::time::Duration,
) -> anyhow::Result<()> {
    while markerless_pane_is_busy(instance) == Some(true) {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("the agent was not ready within {}s", budget.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(())
}

/// Whether the markerless agent's pane reads Running or Error, by its detector
/// or configured rules. `None` when the pane could not be examined.
fn markerless_pane_is_busy(instance: &Instance) -> Option<bool> {
    let tmux = instance.tmux_session().ok()?;
    let pane =
        crate::server::api::sessions::ready_agent_pane_for_automatic_input(instance).ok()??;
    let capture = tmux.try_capture_pane_in(&pane, 0).ok()?;
    let screen = crate::tmux::utils::strip_ansi(&capture);
    match instance.detect_pane_for_input(&instance.source_profile, &tmux, (&capture, 0), &pane) {
        Some((Some(crate::session::Status::Running | crate::session::Status::Error), _)) => {
            Some(true)
        }
        None => Some(
            crate::tmux::no_detector_verdict(
                &instance.source_profile,
                &instance.tool,
                &instance.detect_as,
                Some(&screen),
            ) == crate::tmux::NoDetectorVerdict::NotYet,
        ),
        _ => Some(false),
    }
}

/// Waits `budget` for a markerless agent to be running. Nothing here proves the
/// box is drawn, so the caller holds its own grace after this returns.
fn wait_for_running_agent(instance: &Instance, budget: std::time::Duration) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        // A probe error is "not ready yet" while the pane is still starting.
        let probe = crate::server::api::sessions::ready_agent_session_for_automatic_input(instance);
        if matches!(probe, Ok(Some(_))) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(match probe {
                Err(error) => error.context(format!(
                    "the agent was not running within {}s",
                    budget.as_secs()
                )),
                Ok(_) => anyhow::anyhow!("the agent was not running within {}s", budget.as_secs()),
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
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
            .map_or("", |turn| turn.text.as_str()),
    );
    field(
        "acp_mode_id",
        spec.requested_mode_id.as_deref().unwrap_or_default(),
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
    use aoe_core::session::SessionStore;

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
        let prompts = service
            .acp_supervisor
            .test_insert_worker_prompt_recording(id)
            .await;
        let live = save_agent_record(id, "claude", true);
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

    /// Makes `sessions.json` a directory so store writes fail; dropping it
    /// restores the file.
    struct FailingStore {
        path: std::path::PathBuf,
        aside: std::path::PathBuf,
    }

    impl Drop for FailingStore {
        fn drop(&mut self) {
            std::fs::remove_dir(&self.path).unwrap();
            std::fs::rename(&self.aside, &self.path).unwrap();
        }
    }

    fn fail_store_writes(storage: &crate::session::Storage) -> FailingStore {
        let path = storage.sessions_path().to_path_buf();
        let aside = path.with_extension("json.aside");
        std::fs::rename(&path, &aside).unwrap();
        std::fs::create_dir(&path).unwrap();
        FailingStore { path, aside }
    }

    /// Delivers `text`; the prompt's journal seq, `None` when the append failed.
    async fn send_text(service: &Arc<SessionService>, id: &str, text: &str) -> Option<u64> {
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
                },
                None,
            )
            .await
            .ok()
            .expect("the turn is delivered")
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

        send(first).await;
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

    /// An ordinary disk reload after a failed claim write restores the old
    /// flag in memory; the pending claim still keeps the next prompt raw.
    #[tokio::test]
    #[serial_test::serial]
    async fn default_instructions_stay_consumed_across_a_reload_after_a_failed_write() {
        let id = "claim-reload";
        let fx = instructions_fixture(id, false).await;
        let failing = fail_store_writes(&fx.storage);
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
            created_from: Default::default(),
            plugin_create_idempotency: None,
            suggestion: None,
            pending_initial_turn: None,
            parent_session_id: None,
            mcp_access: None,
            acp_mode_id: None,
            plugin_admitted_mode: None,
            requested_mode_id: None,
            view: crate::session::View::Structured,
            agent_name: Some("claude".to_string()),
            agent_model: None,
            agent_effort: None,
            account_pinned: false,
            import_acp_session_id: None,
            import_binding: None,
            fork_seed: None,
            mcp_toggles: Default::default(),
            fork_workspace: None,
            session_id: None,
            progress: None,
            requested: None,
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
                .create_structured_session(spec, Some("cron"), None)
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
            .create_structured_session(spec, Some("cron"), None)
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
    #[serial_test::serial]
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
        // The key is the request's, so a requirement that arrived since does not conflict.
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        let (replayed, created) = service
            .create_structured_session(test_spec(), Some("cron"), Some("job-1"))
            .await
            .unwrap();
        assert_eq!((replayed.instance.id, created), (id, false));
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
        with_turn.pending_initial_turn = Some(crate::server::session_spawn::InitialTurn::new(
            "run the nightly task".to_string(),
            crate::daemon::PromptOrigin::Unknown,
        ));
        assert_ne!(
            a,
            spec_payload_hash(&with_turn),
            "the initial turn is part of the request identity"
        );

        let mut moded = test_spec();
        moded.requested_mode_id = Some("plan".into());
        assert_ne!(
            a,
            spec_payload_hash(&moded),
            "the requested mode is part of the request identity"
        );
        moded.acp_mode_id = Some("derived".into());
        let mut moded_other = test_spec();
        moded_other.requested_mode_id = Some("plan".into());
        assert_eq!(
            spec_payload_hash(&moded),
            spec_payload_hash(&moded_other),
            "the derived mode is not part of the request identity"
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
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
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
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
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
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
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
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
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
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await,
            Ok(_) | Err(SendTurnError::NotOwner)
        ));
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

    /// A custom agent's configured reset alias reaches a worker launched through its own command:
    /// the daemon drives that reset itself. A worker a plugin row launched keeps its pin.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_custom_agent_alias_configured_while_it_runs_resets() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "bridge-runs";
        let service = crate::server::test_support::build_test_app_state(vec![structured_idle_row(
            id, "bridge",
        )])
        .session_service
        .clone();
        service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = save_agent_record(id, "bridge", true);
        let mut pin = crate::acp::agent_profiles::resolve("bridge")
            .execution
            .clone();
        pin.compact_aliases = vec!["/squash".into()];
        declare_custom_reset("/new");
        let pin_with = |own_command| crate::acp::agent_profiles::Execution {
            own_command,
            ..pin.clone()
        };
        service
            .acp_supervisor
            .test_pin(id, "bridge", pin_with(false))
            .await;
        assert!(!service.is_solo_command(id, "/new").await);
        service
            .acp_supervisor
            .test_pin(id, "bridge", pin_with(true))
            .await;
        assert!(service.is_solo_command(id, "/new").await);
        let classified = service.agent_profile(id, Some("/new")).await.unwrap();
        assert!(classified.execution.drives_reset("/new"));
        // The pinned compact alias survives the overlay.
        assert!(classified.execution.is_compact_command("/squash"));
        let executed = service
            .acp_supervisor
            .execution_for_session(id, "/new")
            .await;
        assert!(executed.drives_reset("/new"));
        crate::process::worker_registry::delete(id).ok();
    }

    fn persisted_queue_service(row: Instance) -> Arc<SessionService> {
        crate::server::test_support::seed_instances_on_disk_for_test(
            &row.source_profile,
            vec![row.clone()],
        );
        crate::server::test_support::build_test_app_state(vec![row])
            .session_service
            .clone()
    }

    fn structured_idle_row(id: &str, tool: &str) -> Instance {
        let mut row = Instance::new(id, &format!("/tmp/aoe-{id}"));
        row.id = id.into();
        row.tool = tool.into();
        row.view = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        row
    }

    /// What the stored log says about handing over the prompt of transcript row `row_id`.
    fn handoff_outcome(
        service: &SessionService,
        id: &str,
        row_id: &str,
    ) -> Option<crate::acp::state::PromptHandoffOutcome> {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        for (seq, event) in service.acp_event_store.replay_from(id, 0) {
            model.apply_event(seq, &event);
        }
        let row = model.rows().iter().find(|row| row.id == row_id);
        row.expect("the prompt is stored")
            .handoff_failure
            .as_ref()
            .map(|failure| failure.outcome)
    }

    #[tokio::test]
    async fn a_failed_handoff_kept_for_a_purged_topic_is_not_written() {
        let _home = crate::session::test_support::isolate_app_dir();
        let rows = ["switched", "kept"].map(|id| structured_idle_row(id, "claude"));
        let state = crate::server::test_support::build_test_app_state(rows.into());
        let (service, store) = (&state.session_service, &state.acp_event_store);
        store.test_set_writes_failing(true);
        for id in ["switched", "kept"] {
            let failure = PromptHandoffFailure {
                outcome: crate::acp::state::PromptHandoffOutcome::Refused,
                reason: "worker gone".into(),
                attempt: 1,
            };
            service.record_failed_handoff(id, "first".into(), failure);
        }
        store.test_set_writes_failing(false);

        crate::server::api::sessions::forget_structured_topic(&state, "switched", true).unwrap();
        service.retry_prompt_outcomes().await;
        assert!(store.replay_from("switched", 0).is_empty());
        assert_eq!(store.replay_from("kept", 0).len(), 1);
    }

    #[tokio::test]
    async fn queue_handoffs_recover_when_the_outcome_write_fails() {
        use std::time::Duration;

        for (confirmed_reset, events_fail) in [(true, false), (false, false), (false, true)] {
            let _home = crate::session::test_support::isolate_app_dir();
            let id = "queue-outcome-write";
            let mut row = structured_idle_row(id, "claude");
            row.source_profile = "default".into();
            let stored = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
            let service = persisted_queue_service(row);
            let _live = save_agent_record(id, "claude", true);
            let commands = service
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            service.acp_supervisor.test_publish_worker_attached(id);
            let text = if confirmed_reset {
                "/clear"
            } else {
                "ordinary prompt"
            };
            service
                .enqueue_prompt(
                    id,
                    "first".into(),
                    text.into(),
                    vec![],
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
            if confirmed_reset {
                service
                    .enqueue_prompt(
                        id,
                        "after".into(),
                        "after the reset".into(),
                        vec![],
                        None,
                        QueueSender::default(),
                    )
                    .await
                    .unwrap();
            }

            let gate = Arc::new(tokio::sync::Barrier::new(2));
            service
                .acp_supervisor
                .test_gate_prompt_publish(gate.clone());
            let drain = tokio::spawn({
                let service = service.clone();
                async move { service.drain_queued_prompts_once(id).await }
            });
            tokio::time::timeout(Duration::from_secs(5), gate.wait())
                .await
                .unwrap();
            let listed =
                tokio::time::timeout(Duration::from_secs(5), service.queued_prompt_views(id))
                    .await
                    .expect("a queue read must not wait for the worker");
            if confirmed_reset {
                assert!(matches!(listed.as_slice(), [row] if row.entry.id == "after" && !row.held));
            } else {
                assert!(listed.is_empty());
                service.acp_supervisor.test_remove_worker(id).await;
            }
            let failure = stored.fail_writes_for_test();
            if events_fail {
                service.acp_event_store.test_set_writes_failing(true);
            }
            tokio::time::timeout(Duration::from_secs(5), gate.wait())
                .await
                .unwrap();
            drain.await.unwrap();
            assert_eq!(stored.load().unwrap()[0].queued_prompts[0].text, text);
            assert!(matches!(
                service.prompt_admission(id, "first").await,
                Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
            ));

            let refused =
                (!confirmed_reset).then_some(crate::acp::state::PromptHandoffOutcome::Refused);
            if events_fail {
                service.retry_prompt_outcomes().await;
                assert_eq!(handoff_outcome(&service, id, "first"), None, "not stored");
                service.acp_event_store.test_set_writes_failing(false);
                // The turn's stop was refused too, and would keep holding the queue.
                service
                    .acp_supervisor
                    .synthesize_stopped_for_orphan(id, "delivery_failed");
            } else {
                assert_eq!(handoff_outcome(&service, id, "first"), refused);
            }

            drop(failure);
            service.retry_prompt_outcomes().await;
            assert_eq!(handoff_outcome(&service, id, "first"), refused);
            let commands = if confirmed_reset {
                assert!(matches!(
                    service.prompt_admission(id, "first").await,
                    Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
                ));
                assert_eq!(stored.load().unwrap()[0].queued_prompts[0].id, "after");
                let seq = service.fold_control_state(id).await.last_seq;
                service
                    .acp_supervisor
                    .publish_stopped_if_seq(id, "session_reset", seq);
                commands
            } else {
                assert!(commands.lock().unwrap().is_empty());
                assert!(matches!(
                    service.prompt_admission(id, "first").await,
                    Some(PromptAdmission::Queued(row)) if row.text == text
                ));
                service
                    .acp_supervisor
                    .test_insert_worker_cmd_recording(id)
                    .await
            };
            service.drain_queued_prompts_once(id).await;
            service.acp_supervisor.test_flush_worker_commands(id).await;
            let expected: &[_] = if confirmed_reset {
                &["reset_session", "prompt"]
            } else {
                &["prompt"]
            };
            assert_eq!(*commands.lock().unwrap(), expected);
            assert!(stored.load().unwrap()[0].queued_prompts.is_empty());
            assert_eq!(
                handoff_outcome(&service, id, "first"),
                None,
                "delivered since"
            );
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_queued_reset_blocks_its_follow_up_after_reopening() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "unconfirmed-reset";
        let mut row = structured_idle_row(id, "claude");
        row.source_profile = "default".into();
        let service = persisted_queue_service(row);
        let _live = save_agent_record(id, "claude", true);
        service
            .acp_supervisor
            .test_insert_worker_reset_error(
                id,
                crate::acp::acp_client::ResetSessionOutcome::Unknown {
                    message: "reply lost".into(),
                },
            )
            .await;
        service.acp_supervisor.test_publish_worker_attached(id);
        for (key, text) in [("reset", "/clear"), ("after", "after the reset")] {
            service
                .enqueue_prompt(
                    id,
                    key.into(),
                    text.into(),
                    vec![],
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
        }
        service.drain_queued_prompts_once(id).await;
        assert!(matches!(
            service.prompt_admission(id, "reset").await,
            Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
        ));
        assert_eq!(
            handoff_outcome(&service, id, "reset"),
            Some(crate::acp::state::PromptHandoffOutcome::Unknown)
        );
        let listed = service.queued_prompt_views(id).await;
        assert!(matches!(listed.as_slice(), [reset, after]
            if reset.entry.id == "reset" && reset.held && !after.held));
        let stored = crate::session::Storage::new_unwatched("default")
            .unwrap()
            .load()
            .unwrap();
        let reopened = crate::server::test_support::build_test_app_state(stored)
            .session_service
            .clone();
        let commands = reopened
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        reopened.acp_supervisor.test_publish_worker_attached(id);
        let queued_ids = || async {
            reopened
                .queued_prompts_snapshot(id)
                .await
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(queued_ids().await, ["reset", "after"]);
        reopened.drain_queued_prompts_once(id).await;
        reopened.acp_supervisor.test_flush_worker_commands(id).await;
        assert!(commands.lock().unwrap().is_empty());

        assert_eq!(
            reopened
                .remove_queued_prompt(id, "reset".into(), Some("r1"))
                .await
                .unwrap(),
            QueuedRemoval::Removed
        );
        assert!(matches!(
            reopened.prompt_admission(id, "reset").await,
            Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
        ));
        // The receipt says nothing of the removal; its token does.
        assert_eq!(
            reopened
                .keep_queued_prompt(id, "reset".into(), vec!["r1".into()])
                .await
                .unwrap(),
            KeptRow {
                queued: false,
                cleared: true
            }
        );
        reopened.drain_queued_prompts_once(id).await;
        reopened.acp_supervisor.test_flush_worker_commands(id).await;
        assert_eq!(*commands.lock().unwrap(), ["prompt"]);
        assert!(queued_ids().await.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_queue_drain_keeps_a_custom_reset_as_its_own_turn() {
        let _home = crate::session::test_support::isolate_app_dir();
        declare_custom_reset("/new");
        // (session, queued rows, sending plugin, worker commands, rows left queued)
        let cases: [(&str, &[&str], Option<&str>, &[&str], &[&str]); 4] = [
            (
                "text-first",
                &["first", "/new", "after"],
                None,
                &["prompt"],
                &["/new", "after"],
            ),
            (
                "reset-first",
                &["/new", "after"],
                None,
                &["reset_session"],
                &["after"],
            ),
            // A plugin's message resets with core's `/clear` but not with a declared `/reset`.
            (
                "plugin-core",
                &["/clear"],
                Some("cron"),
                &["reset_session"],
                &[],
            ),
            (
                "plugin-declared",
                &["/reset"],
                Some("cron"),
                &["prompt"],
                &[],
            ),
        ];
        for (id, queued, plugin, commands, left) in cases {
            let service = persisted_queue_service(structured_idle_row(id, "claude"));
            let recorded = service
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            let agent = if plugin.is_some() { "claude" } else { "bridge" };
            let _live = save_agent_record(id, agent, true);
            if plugin.is_some() {
                let mut declared = crate::acp::agent_profiles::resolve("claude")
                    .execution
                    .clone();
                declared.clear_aliases.push("/reset".into());
                service
                    .acp_supervisor
                    .test_pin(id, "claude", declared)
                    .await;
            }
            for (n, text) in queued.iter().enumerate() {
                service
                    .enqueue_prompt(
                        id,
                        format!("q{n}"),
                        text.to_string(),
                        Vec::new(),
                        None,
                        QueueSender {
                            owner: plugin.map_or_else(Default::default, |id| {
                                SessionCaller::PluginMessage {
                                    plugin_id: id.into(),
                                }
                            }),
                            ..QueueSender::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            service.drain_queued_prompts_once(id).await;
            service.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*recorded.lock().unwrap(), commands, "{id}");
            let retained: Vec<String> = service
                .queued_prompts_snapshot(id)
                .await
                .into_iter()
                .map(|row| row.text)
                .collect();
            assert_eq!(retained, left, "{id}");
            crate::process::worker_registry::delete(id).ok();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lost_ready_receiver_preserves_the_batch_for_a_replacement() {
        use crate::acp::supervisor::test_support::AgentKeyGate;
        use std::time::Duration;
        for replacement_point in 0..3 {
            let after_publication = replacement_point == 2;
            let _home = crate::session::test_support::isolate_app_dir();
            declare_custom_reset("/new");
            let id = "lost-ready-receiver";
            let service = persisted_queue_service(structured_idle_row(id, "bridge"));
            for (n, text) in ["/clear", "after"].iter().enumerate() {
                service
                    .enqueue_prompt(
                        id,
                        format!("q{n}"),
                        text.to_string(),
                        Vec::new(),
                        None,
                        QueueSender::default(),
                    )
                    .await
                    .unwrap();
            }
            let starting = service.acp_supervisor.test_hold_starting(id);
            let mut waits = service.acp_supervisor.watch_worker_waits();
            let drain = tokio::spawn({
                let service = Arc::clone(&service);
                async move { service.drain_queued_prompts_once(id).await }
            });
            tokio::time::timeout(Duration::from_secs(10), waits.recv())
                .await
                .unwrap()
                .unwrap();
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
            let live = save_agent_record(id, "bridge", true);
            service
                .acp_supervisor
                .test_land_worker_cmd_recording(id, &starting)
                .await;
            tokio::time::timeout(Duration::from_secs(10), before_read.wait())
                .await
                .unwrap();
            // Remove the ready receiver before identity validation.
            if replacement_point == 0 {
                service.acp_supervisor.test_remove_worker(id).await;
                drop(live);
                crate::process::worker_registry::delete(id).unwrap();
            }
            if !after_publication {
                tokio::time::timeout(Duration::from_secs(10), before_read.wait())
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), after_read.wait())
                    .await
                    .unwrap();
            }

            // Replace after the identity read, without taking the submission lock.
            service.acp_supervisor.test_remove_worker(id).await;
            crate::process::worker_registry::delete(id).ok();
            let recorded = service
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            let socket = crate::process::worker_registry::socket_path_for(id).unwrap();
            std::fs::remove_file(crate::process::worker::control_socket_sibling(&socket)).ok();
            let _replacement = save_agent_record(id, "claude", true);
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
            service.acp_supervisor.test_flush_worker_commands(id).await;
            assert!(recorded.lock().unwrap().is_empty());
            assert!(!service.fold_control_state(id).await.turn_active);
            assert_eq!(service.queued_prompts_snapshot(id).await.len(), 2);
            service.drain_queued_prompts_once(id).await;
            service.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*recorded.lock().unwrap(), ["reset_session"]);
            let rows = service.queued_prompts_snapshot(id).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].text, "after");
            crate::process::worker_registry::delete(id).unwrap();
        }
    }

    /// A batch cut with one execution is withheld from a worker pinned with another, so the
    /// drain leaves its rows queued and cuts them again against the pin.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_turn_cut_with_one_execution_is_withheld_from_a_worker_pinned_with_another() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "pinned-reset";
        let service = crate::server::test_support::build_test_app_state(vec![structured_idle_row(
            id, "claude",
        )])
        .session_service
        .clone();
        let recorded = service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = save_agent_record(id, "claude", true);
        let core = crate::acp::agent_profiles::resolve("claude")
            .execution
            .clone();
        let mut pin = core.clone();
        pin.clear_aliases = vec!["/reset".into()];
        service.acp_supervisor.test_pin(id, "claude", pin).await;
        let cut = crate::acp::supervisor::Classified {
            agent: "claude".into(),
            execution: core,
        };
        let request = SendTurnRequest {
            resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
            text: "/reset",
            attachments: &[],
            woke_idle_dormant: false,
            prompt_ids: Vec::new(),
            synthesized: false,
            no_revive: false,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let outcome = service
            .send_classified_turn(&SessionCaller::User, id, request, Some(cut))
            .await;
        assert!(matches!(outcome, Err(SendTurnError::AgentChanged)));
        service.acp_supervisor.test_flush_worker_commands(id).await;
        assert!(recorded.lock().unwrap().is_empty());
        crate::process::worker_registry::delete(id).ok();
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
                    owner: origin.map_or_else(Default::default, |id| {
                        SessionCaller::PluginMessage {
                            plugin_id: id.into(),
                        }
                    }),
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
        assert_eq!(replaced.owner, SessionCaller::User);
        assert_eq!(replaced.origin, crate::daemon::PromptOrigin::Dashboard);
        let queue = service.queued_prompts_snapshot("sess-requeue").await;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].owner, SessionCaller::User);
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
        let service = persisted_queue_service(inst);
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
            async move {
                service
                    .clear_queued_prompts("sess-mut", vec!["q1".into()])
                    .await
                    .unwrap()
            }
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
            owner: Default::default(),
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

    /// Either dialog stops the wait within seconds, types nothing, and records a
    /// machine-readable code beside the message. The trust dialog with pre-trust on
    /// (#7299) has its own code, so no client starts the Session over.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_stops_at_once_on_a_claude_dialog() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let fixtures = tempfile::tempdir().unwrap();
        for (case, capture, pre_trust, code, hint) in [
            (
                "trust",
                TRUST_DIALOG_CAPTURE,
                false,
                "agent_folder_not_trusted",
                "pre_trust_agent_folders",
            ),
            (
                "trust-refused",
                TRUST_DIALOG_CAPTURE,
                true,
                "agent_folder_trust_refused",
                "could not mark",
            ),
            (
                "bypass",
                BYPASS_DIALOG_CAPTURE,
                false,
                "agent_bypass_not_accepted",
                "accept it",
            ),
        ] {
            crate::session::config::update_config(|config| {
                config.session.pre_trust_agent_folders = pre_trust;
            })
            .unwrap();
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
        // (case, whether the draft is in the pinned pane rather than pane 0)
        for (case, draft_in_pinned) in [("draft-in-pane-0", false), ("draft-in-pinned", true)] {
            let id = format!("sess-pinned-{case}");
            let mut inst =
                terminal_turn_instance(&id, &format!("term-pinned-{case}"), "initial-turn");
            inst.tool = "claude".into();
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
                false,
                false,
                crate::server::api::sessions::SendPane::LIVE,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.error);

            if draft_in_pinned {
                assert!(
                    matches!(
                        sent,
                        Err(crate::server::api::sessions::SendKeysError::InputLineBusy)
                    ),
                    "{case}: {sent:?}: {}",
                    screen(&pinned)
                );
                assert!(
                    !screen(&pinned).contains("hello"),
                    "{case}: {}",
                    screen(&pinned)
                );
            } else {
                assert!(sent.is_ok(), "{case}: {}", screen(&pinned));
                wait_for(&pinned, "❯ hello");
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
        // Each case kills its only session; without this one the server exits mid-case and the
        // next `new-session` can reach it while it is dying.
        let _keepalive = start_terminal_pane(
            &terminal_turn_instance("sess-wait-keepalive", "keepalive", "unused"),
            "exec cat",
            false,
        );
        enum Then {
            KillFirst,
            KillOnDraft,
            ClearFirst,
            ClearOnDraft,
            ClearOnDraftHeldPastDeadline,
            Leave,
            StopServerOnDraft,
        }
        struct ResumeOnDrop(nix::unistd::Pid);
        impl Drop for ResumeOnDrop {
            fn drop(&mut self) {
                let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
            }
        }
        use crate::tmux::InputLineWait::{Busy, Cleared, Unreadable};
        for (name, tool, budget_ms, then, dialog_checks, want) in [
            (
                "capture-fails-after-draft",
                "claude",
                3_000,
                Then::KillOnDraft,
                false,
                Busy,
            ),
            (
                "capture-fails-after-draft-with-checks",
                "claude",
                3_000,
                Then::KillOnDraft,
                true,
                Unreadable,
            ),
            (
                "cleared-after-deadline",
                "claude",
                150,
                Then::ClearOnDraft,
                false,
                Busy,
            ),
            (
                "cleared-in-budget",
                "claude",
                3_000,
                Then::ClearOnDraft,
                false,
                Cleared,
            ),
            (
                "empty-after-deadline",
                "claude",
                1_000,
                Then::ClearOnDraftHeldPastDeadline,
                false,
                Busy,
            ),
            ("no-rule", "opencode", 3_000, Then::Leave, false, Cleared),
            (
                "unknown-first",
                "claude",
                3_000,
                Then::KillFirst,
                false,
                Cleared,
            ),
            (
                "initial-empty",
                "claude",
                0,
                Then::ClearFirst,
                false,
                Cleared,
            ),
            (
                "initial-unknown",
                "claude",
                0,
                Then::KillFirst,
                false,
                Cleared,
            ),
            (
                "initial-unknown-with-checks",
                "claude",
                0,
                Then::KillFirst,
                true,
                Unreadable,
            ),
            // A zero budget still reads once, so a draft refuses rather than reading as unknown.
            ("zero-budget-draft", "claude", 0, Then::Leave, false, Busy),
            (
                "capture-cut-off-after-draft",
                "claude",
                1_000,
                Then::StopServerOnDraft,
                true,
                Busy,
            ),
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
            let mut stopped = None;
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
                Then::StopServerOnDraft => {
                    let out = crate::tmux::tmux_command()
                        .args(["display-message", "-p", "#{pid}"])
                        .output()
                        .unwrap();
                    let pid = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
                    let server = nix::unistd::Pid::from_raw(pid);
                    stopped = Some(ResumeOnDrop(server));
                    crate::tmux::test_helpers::on_draft_seen(&pane_id, move || {
                        nix::sys::signal::kill(server, nix::sys::signal::Signal::SIGSTOP).unwrap();
                    });
                }
            }
            // A first read loads the detection manifest; the budget measures only the wait.
            let _ =
                inst.input_line_in(&session, &pane_id, &crate::tmux::TmuxCommandDeadline::new());
            let blocked = dialog_checks.then_some(|_: &str| None::<()>);
            let got = inst.wait_for_input_line_unless(
                &session,
                &pane_id,
                std::time::Duration::from_millis(budget_ms),
                blocked,
            );
            drop(stopped);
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
            "{refused:?}: {}",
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
        let tmux = crate::tmux::Session::from_name(pane.name());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pane_id = loop {
            if let Some(pane_id) =
                crate::server::api::sessions::ready_agent_pane_for_automatic_input(&inst).unwrap()
            {
                break pane_id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "agent pane did not become ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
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

        assert!(
            service.instances.read().await[0]
                .first_turn_handoff
                .is_none(),
            "cancelling a queued turn must not claim a delivery"
        );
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

    /// A markerless fallback with no pane detector cannot rule out a dialog, so
    /// the prompt is held instead of typed into whatever the pane shows.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_refused_without_a_pane_detector() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst =
            terminal_turn_instance("sess-no-detector", "term-no-detector", "must-not-type");
        inst.tool = "omp".into();
        assert!(crate::agents::ready_markers("omp").is_empty());
        let pane = start_terminal_pane(&inst, "printf 'Confirm?\\n'; exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-no-detector",
                std::time::Duration::from_millis(500),
            )
            .await;

        assert!(!pane_text(&pane).contains("must-not-type"));
        let turn = pending_turn(&service, "sess-no-detector")
            .await
            .expect("turn is kept");
        assert_eq!(turn.error_code.as_deref(), Some("agent_waiting"));
    }

    /// A wrapper aliased to OMP through `agent_detect_as` gets the same refusal
    /// as a direct OMP session when no pane detector can read the dialog.
    #[test]
    #[serial_test::serial]
    fn terminal_initial_turn_is_refused_for_an_omp_alias_without_a_pane_detector() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        const PROFILE: &str = "omp-alias-no-detector-test";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let mut config = crate::session::Config::default();
        config
            .session
            .agent_detect_as
            .insert("my-omp".to_string(), "omp".to_string());
        crate::tmux::status_rules::install_from_config(PROFILE, &config);
        let mut inst = terminal_turn_instance(
            "sess-no-detector-alias",
            "term-no-detector-alias",
            "must-not-type",
        );
        inst.tool = "my-omp".into();
        inst.source_profile = PROFILE.to_string();
        assert!(inst.ready_markers().is_empty());
        let pane = start_terminal_pane(&inst, "printf 'Confirm?\\n'; exec cat", false);
        wait_for_pane(&pane, |screen| screen.contains("Confirm?"));
        let tmux = crate::tmux::Session::from_name(pane.name());
        let pane_id = tmux
            .live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())
            .unwrap();
        let error = pane_accepts_automatic_input(&inst, &tmux, &pane_id)
            .expect_err("the aliased wrapper cannot rule out a dialog");
        assert_eq!(
            error.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::OmpUnreadable)
        );
    }

    /// A markerless agent with a pane detector is not typed into while its
    /// detected status is busy: the wait ends at its budget and fails the turn.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_markerless_turn_waits_out_a_detected_running_status() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        const PROFILE: &str = "gemini-running-no-marker-test";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let rule = crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Running,
            contains: Some("working".to_string()),
            regex: None,
        };
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("gemini".to_string())
            .or_default()
            .status_rules = vec![rule];
        crate::tmux::status_rules::install_from_config(PROFILE, &config);

        let mut inst =
            terminal_turn_instance("sess-gemini-busy", "term-gemini-busy", "must-not-type");
        inst.tool = "gemini".into();
        inst.source_profile = PROFILE.to_string();
        assert!(inst.ready_markers().is_empty());
        let pane = start_terminal_pane(&inst, "printf 'working\\n'; exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-gemini-busy",
                std::time::Duration::from_millis(700),
            )
            .await;

        assert!(!pane_text(&pane).contains("must-not-type"));
        let turn = pending_turn(&service, "sess-gemini-busy")
            .await
            .expect("the turn is kept");
        assert!(
            turn.error
                .as_deref()
                .is_some_and(|error| error.contains("not ready")),
            "{:?}",
            turn.error
        );
    }

    /// A configured `idle` rule that matches the screen lets a markerless OMP
    /// pane receive its first prompt even though OMP has no pane detector.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_honors_a_configured_idle_rule_without_a_pane_detector() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        const PROFILE: &str = "omp-idle-rule-no-detector-test";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let rule = crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Idle,
            contains: Some("composer ready".to_string()),
            regex: None,
        };
        crate::session::config::update_config(|config| {
            config
                .agents
                .entry("omp".to_string())
                .or_default()
                .status_rules = vec![rule.clone()];
        })
        .unwrap();
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("omp".to_string())
            .or_default()
            .status_rules = vec![rule];
        crate::tmux::status_rules::install_from_config(PROFILE, &config);

        let mut inst = terminal_turn_instance(
            "sess-omp-idle-rule",
            "term-omp-idle-rule",
            "typed-with-rule",
        );
        inst.tool = "omp".into();
        inst.source_profile = PROFILE.to_string();
        let pane = start_terminal_pane(&inst, "printf 'composer ready\\n'; exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-omp-idle-rule",
                std::time::Duration::from_secs(10),
            )
            .await;

        assert!(pane_text(&pane).contains("typed-with-rule"));
        assert!(pending_turn(&service, "sess-omp-idle-rule").await.is_none());
    }

    /// A configured `waiting` rule that matches the screen still holds the
    /// prompt back for a markerless OMP pane.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_refuses_a_configured_waiting_rule_without_a_pane_detector() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        const PROFILE: &str = "omp-waiting-rule-no-detector-test";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let rule = crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Waiting,
            contains: Some("confirm?".to_string()),
            regex: None,
        };
        crate::session::config::update_config(|config| {
            config
                .agents
                .entry("omp".to_string())
                .or_default()
                .status_rules = vec![rule.clone()];
        })
        .unwrap();
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("omp".to_string())
            .or_default()
            .status_rules = vec![rule];
        crate::tmux::status_rules::install_from_config(PROFILE, &config);

        let mut inst = terminal_turn_instance(
            "sess-omp-waiting-rule",
            "term-omp-waiting-rule",
            "must-not-type",
        );
        inst.tool = "omp".into();
        inst.source_profile = PROFILE.to_string();
        let pane = start_terminal_pane(&inst, "printf 'Confirm?\\n'; exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-omp-waiting-rule",
                std::time::Duration::from_secs(10),
            )
            .await;

        assert!(!pane_text(&pane).contains("must-not-type"));
        let turn = pending_turn(&service, "sess-omp-waiting-rule")
            .await
            .expect("turn is kept");
        assert_eq!(turn.error_code.as_deref(), Some("agent_waiting"));
    }

    /// A launch-only plugin agent without a pane detector keeps its startup
    /// allowance instead of taking the bundled OMP fallback's refusal.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_initial_turn_is_typed_for_a_launch_only_plugin_agent() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.launch-only"
name = "Launch Only"
version = "1.0.0"
api_version = 36
[[agent_integrations]]
tool = "launch-helper"
command = "launch-helper"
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
            terminal_turn_instance("sess-launch-only", "term-launch-only", "typed-launch-only");
        inst.project_path = temp.path().to_string_lossy().to_string();
        inst.tool = "launch-helper".into();
        inst.command = "launch-helper".into();
        let pane = start_terminal_pane(&inst, "exec cat", false);
        let service = crate::server::test_support::build_test_app_state(vec![inst])
            .session_service
            .clone();

        service
            .drain_terminal_initial_turn_within(
                "sess-launch-only",
                std::time::Duration::from_secs(10),
            )
            .await;

        assert!(pane_text(&pane).contains("typed-launch-only"));
        assert!(pending_turn(&service, "sess-launch-only").await.is_none());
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
        // Both conditions, because the fixture's own `sh -c` reports as a shell before it
        // prints the marker or execs the shell the pane settles on.
        let pane_id = crate::tmux::test_helpers::only_pane_id(pane.name());
        let shell = crate::tmux::test_helpers::wait_for_pane_shell(&pane_id);
        wait_for_pane(&pane, |screen| screen.contains("ask anything"));
        assert!(
            crate::server::api::sessions::ready_agent_session_for_automatic_input(&inst)
                .unwrap()
                .is_none(),
            "a shell ({shell}) is not the agent, even with its marker on screen"
        );
    }

    /// The same declaration refuses a live send, not only a first prompt: the
    /// message route waits on the ready marker, which the dialog does not hide.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_declared_blocked_marker_refuses_a_live_send() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _registry = crate::server::test_support::install_blocked_marker_plugin();

        let mut inst = terminal_turn_instance("sess-blocked-send", "term-blocked-send", "unused");
        inst.project_path = temp.path().to_string_lossy().to_string();
        inst.tool = "blocked-helper".into();
        inst.command = "blocked-helper".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        // Both captions are on screen before the send reads the pane, so only the
        // blocked marker can refuse it.
        let pane = start_terminal_pane(
            &inst,
            "echo 'ask anything'; \
             echo 'You have reached the concurrent session limit.'; exec cat",
            false,
        );
        wait_for_pane(&pane, |screen| {
            screen.contains("ask anything")
                && screen.contains("reached the concurrent session limit")
        });
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let refused = crate::server::api::sessions::send_terminal_message(
            &service,
            "sess-blocked-send",
            "hello".to_string(),
            false,
            false,
            crate::server::api::sessions::SendPane::LIVE,
        )
        .await
        .err()
        .map(|error| error.error);
        assert!(
            matches!(
                refused,
                Some(crate::server::api::sessions::SendKeysError::AgentBlocked)
            ),
            "{}",
            pane_text(&pane)
        );
        assert!(!crate::tmux::utils::strip_ansi(&pane_text(&pane)).contains("hello"));
    }

    /// A later message is not typed into Claude's trust question, where Enter exits it. A screen
    /// that only quotes the question, or one still loading, gets the message.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_live_send_is_refused_only_in_front_of_the_trust_question() {
        use crate::server::api::sessions::{send_terminal_message, SendKeysError, SendPane};
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let rule = "────────";
        let quoted = format!("{TRUST_DIALOG_CAPTURE}{rule}\n❯ \n{rule}\n");
        for (case, screen, shown, refused) in [
            (
                "asked",
                TRUST_DIALOG_CAPTURE,
                "Yes, I trust this folder",
                true,
            ),
            ("quoted", quoted.as_str(), rule, false),
            ("slow", "loading\n", "loading", false),
        ] {
            let id = format!("sess-trust-{case}");
            let mut inst = terminal_turn_instance(&id, &format!("term-trust-{case}"), "unused");
            inst.tool = "claude".into();
            crate::server::test_support::seed_instances_on_disk_for_test(
                &inst.source_profile,
                vec![inst.clone()],
            );
            let file = dir.path().join(case);
            std::fs::write(&file, screen).unwrap();
            let script = format!("cat '{}'; exec cat", file.display());
            let pane = start_terminal_pane(&inst, &script, false);
            wait_for_pane(&pane, |screen| screen.contains(shown));
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let service = &state.session_service;
            let message = "hello".to_string();
            let sent =
                send_terminal_message(service, &id, message, false, false, SendPane::LIVE).await;

            if refused {
                assert!(matches!(
                    sent.map_err(|e| e.error),
                    Err(SendKeysError::FirstRunDialog(
                        TerminalPromptBlocker::FolderNotTrusted
                    ))
                ));
                assert!(!pane_text(&pane).contains("hello"), "{case}");
            } else {
                assert!(sent.is_ok(), "{case}: {}", pane_text(&pane));
                wait_for_pane(&pane, |screen| screen.contains("hello"));
            }
        }
    }

    /// The question can come after the readiness wait too, while the send waits for the box.
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_trust_question_during_the_input_line_wait_refuses_the_send() {
        use crate::server::api::sessions::{send_terminal_message, SendKeysError, SendPane};
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-late-trust", "term-late-trust", "unused");
        inst.tool = "claude".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
        let pane_id = type_draft(&pane, "half typed");
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let tty = crate::tmux::test_helpers::pane_field(pane.name(), "#{pane_tty}");
        let session = crate::tmux::Session::from_name(pane.name());
        crate::tmux::test_helpers::on_draft_seen(&pane_id, move || {
            std::fs::write(tty, format!("\x1b[2J\x1b[H{TRUST_DIALOG_CAPTURE}")).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !session.capture_pane(20).unwrap().contains("Yes, I trust") {
                assert!(std::time::Instant::now() < deadline, "the question shows");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let service = &state.session_service;
        let message = "hello".to_string();
        let id = "sess-late-trust";
        let sent = send_terminal_message(service, id, message, false, false, SendPane::LIVE).await;
        assert!(matches!(
            sent.map_err(|e| e.error),
            Err(SendKeysError::FirstRunDialog(_))
        ));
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
        let inst = terminal_turn_instance("sess-term-super", "term-super", "initial-turn-A");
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
        let inst = terminal_turn_instance("sess-cancel-ns", "cancel-ns", "initial-turn-A");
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
        let _ = sender.await;

        assert!(
            state.profile_namespace.try_write().is_err(),
            "the detached send released the profile namespace"
        );
        drop(gate);
        while state.profile_namespace.try_write().is_err() {
            assert!(std::time::Instant::now() < deadline, "send never finished");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(pending_turn(&service, "sess-cancel-ns").await.is_none());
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
        let inst = terminal_turn_instance("sess-disk-arch", "disk-arch", "after-unarchive");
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
        service
            .drain_terminal_initial_turn_within("sess-disk-arch", std::time::Duration::from_secs(3))
            .await;
        assert!(pane_text(&pane).contains("after-unarchive"));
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
        service
            .drain_terminal_initial_turn_within("sess-trash", std::time::Duration::from_secs(3))
            .await;
        assert!(pane_text(&pane).contains("after-restore"));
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
            owner: Default::default(),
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
                            None,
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

        // A peer commits the ignore; this daemon's snapshot still shows the row live.
        let mut ignored = managed;
        ignored.ignore();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![ignored]);
        assert!(!state.instances.read().await[0].is_ignored());

        for same_pane in [false, true] {
            let mut first = true;
            service
                .touch_after_direct_input_if(
                    "peer-typed",
                    |_| true,
                    move || {
                        if std::mem::take(&mut first) {
                            anyhow::bail!("pane probe inconclusive");
                        }
                        Ok(same_pane)
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                service.is_ignored_on_disk("peer-typed").await.unwrap(),
                !same_pane,
                "only the original pane's input may clear the canonical marker"
            );
        }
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
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            state
                .session_service
                .touch_after_direct_input_if(id, |_| true, || Ok(true))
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
            "sandbox_required",
            "sandbox_required_idle",
            "sandbox_required_socketless_idle",
            "sandbox_unreadable",
            "sandbox_unreadable_idle",
        ] {
            let config = match reason {
                r if r.starts_with("sandbox_required") => "[sandbox]\nrequired = true\n",
                r if r.starts_with("sandbox_unreadable") => "not toml",
                _ => "",
            };
            let mut visible = Instance::new("prompt-wake", "/tmp/aoe-prompt-wake");
            visible.source_profile = "default".into();
            visible.view = crate::session::View::Structured;
            visible.idle_dormant_since = Some(crate::time::Timestamp::now());
            if reason.ends_with("_idle") {
                // Not stopped, but no worker runs, so a prompt would start one.
                visible.idle_dormant_since = None;
                visible.status = crate::session::Status::Idle;
            }
            if reason == "sandbox_required_socketless_idle" {
                // Its process runs on, but without a socket nothing can take the prompt.
                crate::acp::supervisor::test_support::save_agent_record(
                    &visible.id,
                    "claude",
                    false,
                );
            }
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
            let config_path = crate::session::config::config_path().unwrap();
            std::fs::write(&config_path, config).unwrap();
            if config == "not toml" {
                // As in the Daemon, whose reload fails on that config.
                *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec!["default".into()],
                };
            }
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
            std::fs::write(&config_path, "").unwrap();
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
                r if r.starts_with("sandbox_required") => {
                    assert!(
                        matches!(outcome, PromptTouch::Sandbox(SandboxRefusal::Required)),
                        "{reason}"
                    )
                }
                "sandbox_unreadable" | "sandbox_unreadable_idle" => {
                    assert!(
                        matches!(
                            outcome,
                            PromptTouch::Sandbox(SandboxRefusal::ConfigUnreadable)
                        ),
                        "{reason}"
                    )
                }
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
        let mut status_rx = state.status_tx.subscribe();
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = state
            .session_service
            .touch_and_wake_on_prompt(&instance.id, false)
            .await;
        std::fs::set_permissions(directory, permissions).unwrap();
        assert!(matches!(outcome, PromptTouch::WorkerNotReady));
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
            owner: Default::default(),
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
            owner: Default::default(),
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

    #[test]
    fn withdrawn_removals_keep_only_the_newest() {
        let mut withdrawn = WithdrawnRemovals::default();
        for i in 0..=REMOVAL_TOKENS_KEPT {
            withdrawn.record("s", i.to_string(), RemovalToken::Withdrawn);
        }
        withdrawn.record("s", "1".into(), RemovalToken::Removed);
        assert_eq!(withdrawn.get("s", "0"), None);
        assert_eq!(withdrawn.get("s", "1"), Some(RemovalToken::Withdrawn));
        assert_eq!(withdrawn.get("t", "1"), None);
        assert_eq!(withdrawn.order.len(), REMOVAL_TOKENS_KEPT);
        assert_eq!(withdrawn.tokens.len(), REMOVAL_TOKENS_KEPT);

        // A queued row's are bounded per row and join the others once it leaves the queue.
        let session = |id: &str, rows: &[&str]| {
            let mut inst = crate::session::Instance::new(id, "/tmp/test");
            inst.id = id.to_string();
            inst.queued_prompts = rows
                .iter()
                .map(|row| crate::daemon::QueuedPromptEntry {
                    id: row.to_string(),
                    seq: 0,
                    text: String::new(),
                    attachments: Vec::new(),
                    created_at: String::new(),
                    origin_device: None,
                    owner: Default::default(),
                    origin: crate::daemon::PromptOrigin::Unknown,
                })
                .collect();
            inst
        };
        let many = |n: usize| (0..n).map(|i| format!("q{i}")).collect::<Vec<_>>();
        assert!(withdrawn.withdraw_queued("s", "row", many(MAX_WITHDRAWN_PER_ROW)));
        assert!(withdrawn.withdraw_queued("s", "row", many(2)));
        assert!(!withdrawn.withdraw_queued("s", "row", vec!["more".into()]));
        assert_eq!(withdrawn.get("s", "more"), None);
        withdrawn.release("s", &[session("s", &["row"])]);
        assert_eq!(withdrawn.get("s", "0"), None);
        assert_eq!(withdrawn.get("s", "2000"), Some(RemovalToken::Withdrawn));
        withdrawn.release("s", &[session("s", &[])]);
        assert!(withdrawn.queued.is_empty());
        assert_eq!(withdrawn.get("s", "q0"), Some(RemovalToken::Withdrawn));
        assert!(withdrawn.withdraw_queued("t", "row", vec!["gone".into()]));
        withdrawn.release("s", &[session("s", &[])]);
        assert_eq!(withdrawn.get("t", "gone"), None);
    }

    #[tokio::test]
    async fn an_edit_after_keep_survives_the_turnover_of_removal_tokens() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("keep-turnover", "/tmp/aoe-queue-project");
        inst.id = "sess-turnover".to_string();
        inst.view = crate::session::View::Structured;
        let service = persisted_queue_service(inst);
        let enqueue = |id: &'static str| {
            service.enqueue_prompt(
                "sess-turnover",
                id.into(),
                "first".into(),
                vec![],
                None,
                QueueSender::default(),
            )
        };
        enqueue("kept").await.unwrap();
        let kept = service
            .keep_queued_prompt("sess-turnover", "kept".into(), vec!["late".into()])
            .await
            .unwrap();
        assert!(kept.queued);
        assert_eq!(
            service
                .edit_queued_prompt("sess-turnover", "kept".into(), "edited".into())
                .await,
            EditQueuedOutcome::Updated
        );
        // One real removal, then as many as it takes to forget every token before them.
        enqueue("other").await.unwrap();
        assert_eq!(
            service
                .remove_queued_prompt("sess-turnover", "other".into(), Some("r"))
                .await
                .unwrap(),
            QueuedRemoval::Removed
        );
        {
            let mut tokens = service.withdrawn_removals.lock().unwrap();
            for i in 0..=REMOVAL_TOKENS_KEPT {
                tokens.record("elsewhere", i.to_string(), RemovalToken::Removed);
            }
            assert_eq!(tokens.get("sess-turnover", "r"), None);
        }

        assert_eq!(
            service
                .remove_queued_prompt("sess-turnover", "kept".into(), Some("late"))
                .await
                .unwrap(),
            QueuedRemoval::Withdrawn
        );
        let rows = service.queued_prompts_snapshot("sess-turnover").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "edited");
    }

    #[tokio::test]
    async fn queue_store_enqueue_edit_remove_clear() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-q".to_string();
        inst.view = crate::session::View::Structured;
        let service = persisted_queue_service(inst);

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
        assert_eq!(
            service
                .remove_queued_prompt("sess-q", "a".into(), Some("used"))
                .await
                .unwrap(),
            QueuedRemoval::Removed
        );
        // Sent again, it repeats its answer and removes nothing, whatever row it names.
        assert_eq!(
            service
                .remove_queued_prompt("sess-q", "b".into(), Some("used"))
                .await
                .unwrap(),
            QueuedRemoval::Removed
        );
        assert_eq!(
            service
                .remove_queued_prompt("sess-q", "a".into(), None)
                .await
                .unwrap(),
            QueuedRemoval::NotQueued
        );
        let snap = service.queued_prompts_snapshot("sess-q").await;
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].text, "second edited");
        // A withdrawn token is refused whatever row it names.
        assert_eq!(
            service
                .keep_queued_prompt("sess-q", "a".into(), vec!["t".into()])
                .await
                .unwrap(),
            KeptRow {
                queued: false,
                cleared: true
            }
        );
        assert_eq!(
            service
                .remove_queued_prompt("sess-q", "b".into(), Some("t"))
                .await
                .unwrap(),
            QueuedRemoval::Withdrawn
        );
        service
            .clear_queued_prompts("sess-q", vec!["b".into()])
            .await
            .unwrap();
        assert!(service.queued_prompts_snapshot("sess-q").await.is_empty());

        // Neither queued nor known: its enqueue may be on its way, and must find it removed.
        assert_eq!(
            service
                .keep_queued_prompt("sess-q", "late".into(), vec!["v".into()])
                .await
                .unwrap(),
            KeptRow {
                queued: false,
                cleared: true
            }
        );
        assert!(matches!(
            service.prompt_admission("sess-q", "late").await,
            Some(PromptAdmission::Recorded(PromptReceipt::Cleared))
        ));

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

    #[tokio::test]
    async fn clear_queued_prompts_keeps_rows_and_blobs_if_persistence_fails() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("clear", "/tmp/aoe-clear");
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let profile = inst.source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = &state.session_service;
        let blob = |id: &str| crate::acp::event_store::AttachmentBlob {
            id: id.into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "text/plain".into(),
            name: None,
            data: b"keep until persisted".to_vec(),
        };
        for prompt in ["a", "b"] {
            let blob = blob(prompt);
            service
                .enqueue_prompt(
                    &id,
                    prompt.into(),
                    prompt.into(),
                    vec![blob.to_ref()],
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
            assert!(state
                .acp_event_store
                .record_pending_attachment(&id, prompt, &blob));
        }
        let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
        let disk_ids = || {
            storage.load().unwrap()[0]
                .queued_prompts
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>()
        };
        let fail_writes = storage.fail_writes_for_test();
        let failed = service.clear_queued_prompts(&id, vec!["a".into()]).await;
        drop(fail_writes);

        assert!(matches!(failed, Err(QueuePersistFailed::RolledBack)));
        assert!(matches!(
            service.prompt_admission(&id, "a").await,
            Some(PromptAdmission::Queued(_))
        ));
        assert_eq!(disk_ids(), ["a", "b"]);
        let memory = service.queued_prompts_snapshot(&id).await;
        assert_eq!(
            memory.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            state
                .acp_event_store
                .load_pending_attachments_for_ref(&id, "a")[0]
                .data,
            blob("a").data
        );

        service
            .clear_queued_prompts(&id, vec!["a".into()])
            .await
            .unwrap();
        assert_eq!(disk_ids(), ["b"]);
        assert!(state
            .acp_event_store
            .load_pending_attachments_for_ref(&id, "a")
            .is_empty());
        assert_eq!(
            state
                .acp_event_store
                .load_pending_attachments_for_ref(&id, "b")[0]
                .data,
            blob("b").data
        );
    }

    /// A plugin's turn on its admitted mode follows the classes the worker launched with, on
    /// every route that delivers it. A row the user edited, and a continuation of the user's
    /// prompt, are not the plugin's turn.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_plugin_turn_is_held_to_the_classes_its_worker_launched_with() {
        use crate::daemon::PromptOrigin;
        let _home = crate::session::test_support::isolate_app_dir();
        #[derive(Debug, Clone, Copy)]
        enum Route {
            Direct,
            Held,
            Edited,
            UnchangedEdit,
            LegacyUnchangedEdit,
            UnrecordedContinuation,
            UserContinuation,
            UserContinuationNoMode,
            PluginContinuation,
        }
        use Route::*;
        let id = "plugin-launch-class";
        // route, launched mode asks for approval, unattended grant, delivered
        for (route, prompting, grant, delivered) in [
            (Direct, true, false, true),
            (Direct, false, false, false),
            (Direct, false, true, true),
            (Held, true, false, true),
            (Held, false, false, false),
            (Held, false, true, true),
            (Edited, false, false, true),
            (UnchangedEdit, false, false, false),
            (LegacyUnchangedEdit, false, false, true),
            (UserContinuation, false, false, true),
            (UserContinuationNoMode, false, false, true),
            (PluginContinuation, true, false, true),
            (PluginContinuation, false, false, false),
            (PluginContinuation, false, true, true),
            // A daemon-written turn that recorded no owner is the creating plugin's.
            (UnrecordedContinuation, true, false, true),
            (UnrecordedContinuation, false, false, false),
        ] {
            let mut plugin = crate::plugin::LoadedPlugin {
                manifest: toml::from_str(
                    "id = \"cron\"\nname = \"Cron\"\nversion = \"1.0.0\"\napi_version = 9\n\
                     capabilities = [\"session.unattended\"]\n",
                )
                .unwrap(),
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            };
            if !grant {
                plugin.manifest.capabilities.clear();
            }
            let _registry = crate::plugin::install_test_registry(vec![plugin]);
            let mut row = structured_idle_row(id, "claude");
            row.created_by_plugin = Some("cron".into());
            if !matches!(route, UserContinuationNoMode) {
                row.acp_mode_id = Some("review".into());
                row.plugin_admitted_mode = Some("review".into());
            }
            let service = persisted_queue_service(row);
            let commands = service
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            let _live = save_agent_record(id, "claude", true);
            let mut execution = crate::acp::agent_profiles::resolve("claude")
                .execution
                .clone();
            let approval = crate::acp::agent_profiles::LaunchApproval {
                prompting_modes: prompting.then(|| "review".into()).into_iter().collect(),
                ..Default::default()
            };
            execution.approval = Some(Arc::new(approval));
            service
                .acp_supervisor
                .test_pin(id, "claude", execution)
                .await;
            let plugin = SessionCaller::Plugin {
                plugin_id: "cron".into(),
            };
            let turn = |origin| SendTurnRequest {
                resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                text: "run",
                attachments: &[],
                woke_idle_dormant: false,
                prompt_ids: vec![],
                synthesized: false,
                origin,
                no_revive: false,
            };
            match route {
                Direct => {
                    let _ = service
                        .send_turn(&plugin, id, turn(PromptOrigin::Plugin))
                        .await;
                }
                UserContinuation
                | UserContinuationNoMode
                | PluginContinuation
                | UnrecordedContinuation => {
                    let origin = if matches!(route, PluginContinuation) {
                        PromptOrigin::Plugin
                    } else {
                        PromptOrigin::Aoe
                    };
                    let owner = match route {
                        PluginContinuation => Some(plugin.clone()),
                        UnrecordedContinuation => None,
                        _ => Some(SessionCaller::User),
                    };
                    service
                        .set_pending_initial_turn(id, "run".into(), vec![], origin, owner)
                        .await;
                    service.drain_pending_initial_turn(id).await;
                }
                Held | Edited | UnchangedEdit | LegacyUnchangedEdit => {
                    let sender = QueueSender::for_caller(
                        if matches!(route, LegacyUnchangedEdit) {
                            &SessionCaller::User
                        } else {
                            &plugin
                        },
                        PromptOrigin::Plugin,
                    );
                    service
                        .enqueue_prompt(id, "held".into(), "run".into(), vec![], None, sender)
                        .await
                        .unwrap();
                    if matches!(route, Edited | UnchangedEdit | LegacyUnchangedEdit) {
                        let text = if matches!(route, Edited) {
                            "mine"
                        } else {
                            "run"
                        };
                        service
                            .edit_queued_prompt(id, "held".into(), text.into())
                            .await;
                    }
                    service.drain_queued_prompts_once(id).await;
                }
            }
            service.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(
                commands.lock().unwrap().contains(&"prompt"),
                delivered,
                "{route:?} {prompting}"
            );
            if matches!(route, LegacyUnchangedEdit) {
                assert!(service.acp_supervisor.publish_stopped_if_seq(
                    id,
                    "rate_limited",
                    service.acp_event_store.highest_seq(id),
                ));
                let interrupted = service
                    .acp_event_store
                    .rate_limited_turn_prompt(id)
                    .unwrap();
                assert_eq!(interrupted.owner, Some(SessionCaller::User));
            }
            crate::process::worker_registry::delete(id).unwrap();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mode_confirmed_plugin_message_cannot_move_to_a_replacement_client() {
        use crate::acp::Event;
        use crate::daemon::PromptOrigin;
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "plugin-message-replacement";
        let mut row = structured_idle_row(id, "claude");
        row.created_by_plugin = Some("other".into());
        row.acp_mode_id = Some("review".into());
        row.plugin_admitted_mode = row.acp_mode_id.clone();
        let service = persisted_queue_service(row);
        let supervisor = &service.acp_supervisor;
        let original_commands = supervisor.test_insert_worker_cmd_recording(id).await;
        let _live = save_agent_record(id, "claude", true);
        let (_, _, original_epoch, _) = supervisor.classified_receiver(id).await.unwrap();
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        supervisor.test_gate_prompt_publish(Arc::clone(&gate));
        let caller = SessionCaller::PluginMessage {
            plugin_id: "sender".into(),
        };
        let send = Box::pin(service.send_turn(
            &caller,
            id,
            SendTurnRequest {
                resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                text: "message",
                attachments: &[],
                woke_idle_dormant: false,
                prompt_ids: vec![],
                synthesized: false,
                origin: PromptOrigin::Plugin,
                no_revive: false,
            },
        ));
        let replace = async {
            // Publication happens after confirmation and before delivery; replace only then.
            gate.wait().await;
            supervisor.test_flush_worker_commands(id).await;
            assert_eq!(&*original_commands.lock().unwrap(), &["set_mode"]);
            let replacement = supervisor.test_respawn_worker_cmd_recording(id).await;
            let (_, _, epoch, _) = supervisor.classified_receiver(id).await.unwrap();
            assert_eq!(epoch, original_epoch);
            gate.wait().await;
            replacement
        };
        let (outcome, replacement) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(send, replace)
            })
            .await
            .expect("confirmation must reach the publication gate");
        supervisor.test_flush_worker_commands(id).await;
        assert!(replacement.lock().unwrap().is_empty());
        assert!(outcome.is_err(), "the rotated receiver must be fenced");
        assert!(service.acp_event_store.replay_from(id, 0).into_iter().any(|(_, event)| {
            matches!(event, Event::UserPromptSent { origin_plugin: Some(sender), .. } if sender == "sender")
        }));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn direct_plugin_turn_waits_for_native_assignment_or_times_out() {
        use crate::acp::supervisor::{test_support::AgentKeyGate, WORKER_READY_TIMEOUT};
        use crate::daemon::PromptOrigin;
        use std::time::Duration;

        let _home = crate::session::test_support::isolate_app_dir();
        for assigned in [true, false] {
            let id = if assigned {
                "cold-plugin-assigned"
            } else {
                "cold-plugin-timeout"
            };
            let mut row = structured_idle_row(id, "claude");
            row.created_by_plugin = Some("cron".into());
            row.acp_mode_id = Some("review".into());
            row.plugin_admitted_mode = row.acp_mode_id.clone();
            let service = persisted_queue_service(row);
            let supervisor = &service.acp_supervisor;
            let commands = supervisor
                .test_insert_unassigned_worker_cmd_recording(id)
                .await;
            let _live = save_agent_record(id, "claude", true);
            let mut execution = crate::acp::agent_profiles::resolve("claude")
                .execution
                .clone();
            execution.approval = Some(Arc::new(crate::acp::agent_profiles::LaunchApproval {
                prompting_modes: ["review".into()].into_iter().collect(),
                ..Default::default()
            }));
            supervisor.test_pin(id, "claude", execution).await;
            let before_read = Arc::new(tokio::sync::Barrier::new(2));
            let after_read = Arc::new(tokio::sync::Barrier::new(2));
            supervisor.test_gate_agent_key(AgentKeyGate {
                before_read: Arc::clone(&before_read),
                after_read: Arc::clone(&after_read),
            });
            let mut send = tokio::spawn({
                let service = Arc::clone(&service);
                async move {
                    let caller = SessionCaller::Plugin {
                        plugin_id: "cron".into(),
                    };
                    Box::pin(service.send_turn(
                        &caller,
                        id,
                        SendTurnRequest {
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Explicit,
                            text: "run",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: vec![],
                            synthesized: false,
                            origin: PromptOrigin::Plugin,
                            no_revive: false,
                        },
                    ))
                    .await
                }
            });
            // Reach the client snapshot and finish its registry lookup before pausing time.
            tokio::time::timeout(Duration::from_secs(5), async {
                before_read.wait().await;
                before_read.wait().await;
                after_read.wait().await;
            })
            .await
            .expect("direct send must capture the installed client");
            tokio::time::pause();
            let start = tokio::time::Instant::now();
            after_read.wait().await;
            assert!(tokio::time::timeout(Duration::from_secs(1), &mut send)
                .await
                .is_err());
            assert!(commands.lock().unwrap().is_empty());
            assert!(service
                .acp_event_store
                .replay_from(id, 0)
                .into_iter()
                .all(|(_, event)| { !matches!(event, crate::acp::Event::UserPromptSent { .. }) }));
            if assigned {
                supervisor.test_mark_worker_assigned(id).await;
                tokio::time::resume();
                let outcome = tokio::time::timeout(Duration::from_secs(5), send)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(outcome.is_ok());
                supervisor.test_flush_worker_commands(id).await;
                assert_eq!(&*commands.lock().unwrap(), &["set_mode", "prompt"]);
            } else {
                let outcome = tokio::time::timeout(WORKER_READY_TIMEOUT, send)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(outcome, Err(SendTurnError::WorkerNotReady)));
                assert!(start.elapsed() >= WORKER_READY_TIMEOUT);
                tokio::time::resume();
                // A late assignment must not resurrect the timed-out prompt.
                supervisor.test_mark_worker_assigned(id).await;
                supervisor.test_flush_worker_commands(id).await;
                assert!(commands.lock().unwrap().is_empty());
            }
        }
    }

    /// Rate-limit replay retains the message sender, including across persisted restart
    /// handoff. A rejecting adapter must still withhold it, irrespective of who owns the
    /// destination; genuine user continuations must not acquire plugin authority.
    #[tokio::test]
    #[serial_test::serial]
    async fn rate_limit_replay_preserves_message_authority_and_mode_refusal() {
        use crate::acp::Event;
        use crate::daemon::PromptOrigin;
        use crate::server::acp_reconciler::{
            install_rate_limit_continuation, prepare_restart_continuation, ContinuationOutcome,
        };

        let _home = crate::session::test_support::isolate_app_dir();
        // origin, message sender, recorded creator turn, creator, mode, confirmation, delivery
        for restart in [false, true] {
            for (origin, sender, authored, creator, mode, confirms, delivers) in [
                (
                    PromptOrigin::Plugin,
                    Some("sender"),
                    false,
                    None,
                    "plan",
                    true,
                    true,
                ),
                (
                    PromptOrigin::Mcp,
                    Some("sender"),
                    false,
                    None,
                    "plan",
                    true,
                    true,
                ),
                (
                    PromptOrigin::Plugin,
                    Some("sender"),
                    false,
                    Some("other"),
                    "plan",
                    true,
                    true,
                ),
                (
                    PromptOrigin::Plugin,
                    Some("sender"),
                    false,
                    None,
                    "refused",
                    true,
                    false,
                ),
                (
                    PromptOrigin::Plugin,
                    Some("sender"),
                    false,
                    Some("other"),
                    "refused",
                    true,
                    false,
                ),
                (
                    PromptOrigin::Dashboard,
                    None,
                    false,
                    Some("other"),
                    "refused",
                    false,
                    true,
                ),
                (
                    PromptOrigin::Unknown,
                    None,
                    false,
                    Some("other"),
                    "refused",
                    false,
                    true,
                ),
                (
                    PromptOrigin::Plugin,
                    None,
                    true,
                    Some("creator"),
                    "plan",
                    true,
                    true,
                ),
                // An older event's plugin origin does not say who wrote its text.
                (
                    PromptOrigin::Plugin,
                    None,
                    false,
                    Some("creator"),
                    "refused",
                    false,
                    true,
                ),
            ] {
                let id = "rate-limit-sender";
                let mut row = structured_idle_row(id, "claude");
                row.created_by_plugin = creator.map(str::to_string);
                row.acp_mode_id = Some(mode.into());
                row.plugin_admitted_mode = Some(mode.into());
                let state =
                    crate::server::test_support::build_native_test_app_state(vec![row]).await;
                let service = &state.session_service;
                let event_store = &state.acp_event_store;
                event_store
                    .record(
                        id,
                        1,
                        &Event::UserPromptSent {
                            text: "interrupted".into(),
                            attachments: vec![],
                            merged_prompt_ids: vec![],
                            prompt_id: None,
                            synthesized: false,
                            origin,
                            origin_plugin: sender.map(str::to_string),
                            origin_session: None,
                            owner: authored.then(|| SessionCaller::Plugin {
                                plugin_id: creator.unwrap().into(),
                            }),
                        },
                    )
                    .unwrap();
                event_store
                    .record(
                        id,
                        2,
                        &Event::Stopped {
                            reason: "rate_limited".into(),
                            initiator: None,
                        },
                    )
                    .unwrap();
                state.acp_supervisor.hydrate_seqs([(id.into(), 2)]);
                let _submission = service.prompt_submission_for_session(id).await.unwrap();
                if restart {
                    let native = {
                        let state = state.clone();
                        tokio::task::spawn_blocking(move || {
                            Arc::new(
                                crate::server::session_store::NativeSessionStore::open(
                                    state, "default", None,
                                )
                                .unwrap(),
                            )
                        })
                        .await
                        .unwrap()
                    };
                    let mut installed = None;
                    prepare_restart_continuation(
                        &state,
                        id,
                        native.clone(),
                        tokio_util::sync::CancellationToken::new(),
                        Some(1),
                        &mut installed,
                    )
                    .await
                    .unwrap();
                    // Reattach drains the record read from disk, not a reconstruction from
                    // the session creator or the original event still in memory.
                    let mut rows =
                        tokio::task::spawn_blocking(move || native.storage().load().unwrap())
                            .await
                            .unwrap();
                    let pending = rows[0].pending_initial_turn.take().unwrap();
                    assert_eq!(Some(&pending.id), installed.as_ref());
                    assert!(pending.is_acp_restart_continuation());
                    assert_eq!(pending.owner.message_origin(), sender);
                    state.instances.write().await[0].pending_initial_turn = Some(pending);
                    drop(_submission);
                } else {
                    assert!(matches!(
                        install_rate_limit_continuation(&state, id, _submission).await,
                        ContinuationOutcome::Installed
                    ));
                }
                assert_eq!(
                    state.instances.read().await[0]
                        .pending_initial_turn
                        .as_ref()
                        .unwrap()
                        .owner
                        .message_origin(),
                    sender
                );
                let commands = service
                    .acp_supervisor
                    .test_insert_worker_cmd_recording(id)
                    .await;
                let _live = save_agent_record(id, "claude", true);
                let mut execution = crate::acp::agent_profiles::resolve("claude")
                    .execution
                    .clone();
                execution.approval = Some(Arc::new(crate::acp::agent_profiles::LaunchApproval {
                    prompting_modes: ["plan".into()].into(),
                    ..Default::default()
                }));
                service
                    .acp_supervisor
                    .test_pin(id, "claude", execution)
                    .await;
                service.drain_pending_initial_turn(id).await;
                service.acp_supervisor.test_flush_worker_commands(id).await;
                {
                    let commands = commands.lock().unwrap();
                    assert_eq!(
                        commands.contains(&"set_mode"),
                        confirms,
                        "restart={restart} sender={sender:?} creator={creator:?} mode={mode}"
                    );
                    assert_eq!(
                        commands.contains(&"prompt"),
                        delivers,
                        "restart={restart} sender={sender:?} creator={creator:?} mode={mode}"
                    );
                }
                let replay = event_store.replay_from(id, 2);
                let published = replay.iter().find_map(|(_, event)| match event {
                    Event::UserPromptSent {
                        origin_plugin,
                        synthesized: true,
                        ..
                    } => Some(origin_plugin.as_deref()),
                    _ => None,
                });
                assert_eq!(published, delivers.then_some(sender));
                let rows = state.instances.read().await;
                if delivers {
                    assert!(rows[0].pending_initial_turn.is_none());
                } else {
                    let pending = rows[0].pending_initial_turn.as_ref().unwrap();
                    assert_eq!(pending.error_code.as_deref(), Some(MODE_NOT_APPLIED));
                    assert_eq!(pending.owner.message_origin(), sender);
                }
                crate::process::worker_registry::delete(id).unwrap();
            }
        }
    }

    /// A message reasserts the stored mode. User and session queue rows remain ordinary
    /// prompts even when the session has plugin admission provenance.
    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_plugin_queued_row_reasserts_the_stored_mode() {
        let _home = crate::session::test_support::isolate_app_dir();
        for (n, (plugin, reasserts)) in [(None, false), (Some("cron"), true)]
            .into_iter()
            .enumerate()
        {
            let id = &format!("session-sender-plugin-drain-{n}");
            let mut row = structured_idle_row(id, "claude");
            row.created_by_plugin = Some("cron".into());
            row.acp_mode_id = Some("plan".into());
            row.plugin_admitted_mode = Some("plan".into());
            let service = persisted_queue_service(row);
            let cmds = service
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            let _live = save_agent_record(id, "claude", true);
            let owner = match plugin {
                Some(id) => SessionCaller::PluginMessage {
                    plugin_id: id.into(),
                },
                None => SessionCaller::Session {
                    session_id: "peer-1".into(),
                },
            };
            let sender = QueueSender {
                owner: owner.clone(),
                origin: crate::daemon::PromptOrigin::Mcp,
            };
            let queued =
                service.enqueue_prompt(id, "a".into(), "queued".into(), vec![], None, sender);
            queued.await.unwrap();
            service.drain_queued_prompts_once(id).await;
            assert_eq!(
                cmds.lock().unwrap().contains(&"set_mode"),
                reasserts,
                "{plugin:?}"
            );
            let delivered = service.acp_event_store.replay_from(id, 0).into_iter().any(|(_, e)| {
                matches!(e, crate::acp::Event::UserPromptSent { owner: Some(delivered), .. } if delivered == owner)
            });
            assert!(delivered, "{plugin:?}");
            crate::process::worker_registry::delete(id).ok();
        }
    }

    /// A refused mode keeps the queued attachment with the rejection, for Retry to reload. A
    /// clear that fails is retried on the next drain without a second rejection.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_mode_refused_queued_prompt_keeps_its_attachment() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "session-mode-refused-attachment";
        let mut row = structured_idle_row(id, "claude");
        row.created_by_plugin = Some("cron".into());
        row.acp_mode_id = Some("refused".into());
        let profile = row.source_profile.clone();
        let service = persisted_queue_service(row);
        service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = save_agent_record(id, "claude", true);
        let blob = crate::acp::event_store::AttachmentBlob {
            id: "att-1".into(),
            kind: crate::daemon::PromptAttachmentKind::Resource,
            mime_type: "text/plain".into(),
            name: None,
            data: b"notes".to_vec(),
        };
        let sender = QueueSender {
            owner: SessionCaller::PluginMessage {
                plugin_id: "cron".into(),
            },
            ..QueueSender::default()
        };
        let queued =
            service.enqueue_prompt(id, "a".into(), "".into(), vec![blob.to_ref()], None, sender);
        queued.await.unwrap();
        assert!(service
            .acp_event_store
            .record_pending_attachment(id, "a", &blob));
        let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
        let fail_writes = storage.fail_writes_for_test();
        service.drain_queued_prompts_once(id).await;
        drop(fail_writes);
        service.drain_queued_prompts_once(id).await;

        let refs: Vec<_> = service
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                crate::acp::Event::PromptRejected {
                    mut attachments, ..
                } => attachments.pop(),
                _ => None,
            })
            .collect();
        assert!(service.queued_prompts_snapshot(id).await.is_empty());
        assert_eq!(refs.len(), 1, "{refs:?}");
        for r in refs {
            let stored = service.acp_event_store.load_attachment(id, &r.id);
            assert_eq!(stored.map(|(_, data)| data), Some(blob.data.clone()));
        }
        crate::process::worker_registry::delete(id).ok();
    }

    /// Retirement of a cleared row keeps failing: neither API may report it cleared, but a
    /// receipt that is already durable stays readable. After recovery the clear is final.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pending_clear_is_not_replayed_while_its_retirement_fails() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "session-pending-clear-replay";
        let mut row = structured_idle_row(id, "claude");
        row.source_profile = "default".into();
        for prompt_id in ["a", "b"] {
            enqueue_row(
                &mut row,
                prompt_id.into(),
                "text".into(),
                vec![],
                None,
                QueueSender::default(),
            );
        }
        let service = persisted_queue_service(row);
        service
            .persist_prompt_receipts(id, &["settled".into()], Some(PromptReceipt::Delivered))
            .await
            .unwrap();
        service.pending_prompt_outcomes.lock().unwrap().insert(
            id.into(),
            PendingPromptOutcome::Ordinary {
                ids: vec!["a".to_string()].into(),
                receipt: Some(PromptReceipt::Cleared),
            },
        );

        let failed = crate::server::test_support::fail_session_writes_for_test("default");
        for gated in [Some("a"), Some("b"), None] {
            assert!(
                service.check_prompt_retry(id, gated).await.is_err(),
                "{gated:?}"
            );
        }
        assert!(matches!(
            service.check_prompt_retry(id, Some("settled")).await,
            Ok(Some(PromptAdmission::Recorded(PromptReceipt::Delivered)))
        ));
        drop(failed);

        assert!(matches!(
            service.check_prompt_retry(id, Some("a")).await,
            Ok(Some(PromptAdmission::Recorded(PromptReceipt::Cleared)))
        ));
        let left: Vec<_> = service
            .queued_prompts_snapshot(id)
            .await
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(left, ["b"]);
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
            owner: Default::default(),
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        // claude's profile clears with "/clear".
        let claude = &crate::acp::agent_profiles::resolve("claude").execution;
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
    fn queue_drain_batch_carries_no_more_files_than_a_retry_may_send() {
        use crate::daemon::{PromptAttachmentKind, PromptAttachmentRef, QueuedPromptEntry};
        const MIB: u64 = 1024 * 1024;
        let claude = &crate::acp::agent_profiles::resolve("claude").execution;
        // (files per row, size of each, rows in the first batch)
        for (rows, size, taken) in [
            (vec![4, 4, 1], 1, 2),
            (vec![5, 5], 1, 1),
            (vec![9, 0], 1, 1),
            (vec![2, 1], 10 * MIB, 1),
        ] {
            let queue: Vec<_> = (0u64..)
                .zip(&rows)
                .map(|(seq, files)| QueuedPromptEntry {
                    id: seq.to_string(),
                    seq,
                    text: "look".into(),
                    attachments: vec![
                        PromptAttachmentRef {
                            id: "file".into(),
                            kind: PromptAttachmentKind::Image,
                            mime_type: "image/png".into(),
                            name: None,
                            size,
                        };
                        *files
                    ],
                    created_at: "t".into(),
                    origin_device: None,
                    owner: Default::default(),
                    origin: crate::daemon::PromptOrigin::Unknown,
                })
                .collect();
            assert_eq!(queue_drain_batch(&queue, claude).0.len(), taken, "{rows:?}");
        }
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
            owner: origin.map_or_else(Default::default, |id| SessionCaller::PluginMessage {
                plugin_id: id.into(),
            }),
            origin: PromptOrigin::Unknown,
        };
        let surface = |mut e: QueuedPromptEntry, origin| {
            e.origin = origin;
            e
        };
        let profile = &crate::acp::agent_profiles::resolve("claude").execution;
        let ids = |sub: &[QueuedPromptEntry]| sub.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        let from = |mut e: QueuedPromptEntry, session: Option<&str>| {
            e.owner = session.map_or_else(Default::default, |id| SessionCaller::Session {
                session_id: id.into(),
            });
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

        let authored = |id, seq, actor: Option<&str>| {
            let mut row = surface(entry(id, seq, None), PromptOrigin::Plugin);
            row.owner = actor.map_or_else(Default::default, |id| SessionCaller::Plugin {
                plugin_id: id.into(),
            });
            row
        };
        let q = vec![
            authored("a", 0, None),
            authored("b", 1, Some("cron")),
            authored("c", 2, Some("cron")),
            authored("d", 3, Some("other")),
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
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
            let service = &state.session_service;

            let result = service
                .send_turn(
                    &caller,
                    id,
                    SendTurnRequest {
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        text: "hi",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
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
                .into_iter()
                .map(|(_, e)| match e {
                    crate::acp::Event::AgentStartupError { message, .. } => message,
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

    async fn receipt_service(id: &str) -> Arc<crate::server::AppState> {
        let row = structured_idle_row(id, "claude");
        crate::server::test_support::build_native_test_app_state(vec![row]).await
    }

    fn receipt_keys(inst: &Instance) -> Vec<String> {
        inst.prompt_receipts
            .as_ref()
            .map(|receipts| receipts.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|n| format!("id-{n}")).collect()
    }

    fn keys_of(ids: &[String]) -> Vec<String> {
        ids.iter().map(|id| prompt_receipt_key(id)).collect()
    }

    async fn record(
        service: &Arc<SessionService>,
        id: &str,
        prompt_ids: &[String],
        receipt: Option<PromptReceipt>,
    ) {
        service
            .persist_prompt_receipts(id, prompt_ids, receipt)
            .await
            .unwrap();
    }

    const UNKNOWN: Option<PromptReceipt> = Some(PromptReceipt::DeliveryUnknown);
    const DELIVERED: Option<PromptReceipt> = Some(PromptReceipt::Delivered);

    #[tokio::test]
    async fn a_confirmed_scheduled_retry_settles_only_the_saved_row_after_write_failure() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "scheduled-outcome-write";
        let prompt_id = "same-id";
        let mut row = structured_idle_row(id, "claude");
        row.source_profile = "default".into();
        let ordinary = enqueue_row(
            &mut row,
            prompt_id.into(),
            "ordinary prompt".into(),
            vec![],
            None,
            QueueSender::default(),
        );
        let delivery_attempt = Some(uuid::Uuid::new_v4());
        row.scheduled_prompts.push(ScheduledPrompt {
            id: prompt_id.into(),
            text: "scheduled prompt".into(),
            due_at: None,
            delivery_started: true,
            delivery_attempt,
        });
        let service = persisted_queue_service(row);
        service.pending_prompt_outcomes.lock().unwrap().insert(
            id.into(),
            PendingPromptOutcome::Scheduled {
                prompt_id: prompt_id.into(),
            },
        );
        let retry = || ScheduledPromptAction::RetrySend {
            id: prompt_id.into(),
            delivery_attempt,
        };
        let failed = crate::server::test_support::fail_session_writes_for_test("default");
        assert_eq!(
            service.update_scheduled_prompt(id, retry()).await,
            Err(ScheduledPromptError::NotPersisted)
        );
        assert!(service.scheduled_prompts(id).await.unwrap()[0].delivery_started);
        drop(failed);
        assert_eq!(
            service.update_scheduled_prompt(id, retry()).await,
            Err(ScheduledPromptError::Stale)
        );
        service
            .settle_scheduled_prompt(id, prompt_id)
            .await
            .unwrap();
        let stored = crate::session::Storage::new_unwatched("default")
            .unwrap()
            .load()
            .unwrap();
        assert!(stored[0].scheduled_prompts.is_empty());
        assert_eq!(stored[0].queued_prompts, [ordinary]);
        assert_eq!(prompt_receipt(&stored[0], prompt_id), None);
    }

    #[test]
    fn scheduled_receipts_have_their_own_retention_budget() {
        let mut receipts = IndexMap::new();
        for i in 0..=PROMPT_RECEIPT_CAP {
            let key = i.to_string();
            receipts.insert(key.clone(), PromptReceipt::Delivered);
            receipts.insert(
                format!("{SCHEDULED_PROMPT_RECEIPT_PREFIX}{key}"),
                PromptReceipt::Delivered,
            );
        }
        evict_oldest_settled(&mut receipts, PromptReceiptScope::Scheduled);
        assert!(receipts.contains_key("0"));
        assert!(!receipts.contains_key(&format!("{SCHEDULED_PROMPT_RECEIPT_PREFIX}0")));
        evict_oldest_settled(&mut receipts, PromptReceiptScope::Ordinary);
        assert!(!receipts.contains_key("0"));
        assert_eq!(receipts.len(), 2 * PROMPT_RECEIPT_CAP);
    }

    #[tokio::test]
    async fn receipts_keep_the_newest_thousand_settled_and_never_evict_unconfirmed() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let state = receipt_service("receipt-cap").await;
        let (service, id) = (&state.session_service, "receipt-cap");

        record(service, id, &ids(&["stuck", "held"]), UNKNOWN).await;
        record(service, id, &numbered(0..999), DELIVERED).await;
        record(service, id, &ids(&["held"]), DELIVERED).await;
        record(service, id, &ids(&["new-1", "new-2"]), DELIVERED).await;

        let mut expected = ids(&["stuck"]);
        expected.extend(numbered(2..999));
        expected.extend(ids(&["held", "new-1", "new-2"]));
        let stored = crate::session::Storage::new_unwatched("default")
            .unwrap()
            .load()
            .unwrap();
        assert_eq!(receipt_keys(&stored[0]), keys_of(&expected));
    }

    #[tokio::test]
    async fn a_failed_write_restores_evicted_receipts_in_order_with_the_queue_row() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let state = receipt_service("receipt-rollback").await;
        let (service, id) = (&state.session_service, "receipt-rollback");
        service
            .enqueue_prompt(
                id,
                "held".into(),
                "follow-up".into(),
                vec![],
                None,
                QueueSender::default(),
            )
            .await
            .unwrap();
        record(service, id, &ids(&["held"]), UNKNOWN).await;
        record(service, id, &numbered(0..1_000), DELIVERED).await;

        let _fail = crate::server::test_support::fail_session_writes_for_test("default");
        let settled = service
            .persist_prompt_receipts(id, &ids(&["held"]), DELIVERED)
            .await;

        assert!(settled.is_err());
        let mut expected = ids(&["held"]);
        expected.extend(numbered(0..1_000));
        let keys = receipt_keys(&service.instances.read().await[0]);
        assert_eq!(keys, keys_of(&expected));
        let rows = service.queued_prompts_snapshot(id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "held");
    }
}
