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

#[derive(Clone)]
pub(crate) struct RecoverySnapshot {
    row: Instance,
    pub recovery: Option<crate::session::SessionRecovery>,
    pub context_resume_available: bool,
    pub native_probe_pending: bool,
}

impl RecoverySnapshot {
    pub(crate) fn matches(&self, row: &Instance) -> bool {
        self.row.id == row.id
            && self.row.source_profile == row.source_profile
            && self.row.runtime == row.runtime
            && self.row.created_at == row.created_at
            && self.row.lifecycle_generation == row.lifecycle_generation
            && self.row.conversation_state().matches_checkpoint(row)
            && self.row.acp_session_id == row.acp_session_id
            && self.row.acp_load_session_capable == row.acp_load_session_capable
            && self.row.acp_establishment == row.acp_establishment
            && self.row.status == row.status
            && self.row.archived_at == row.archived_at
            && self.row.trashed_at == row.trashed_at
            && self.row.agent_pane == row.agent_pane
            && self.row.agent_pane_physical == row.agent_pane_physical
            && self.row.pending_initial_turn == row.pending_initial_turn
            && self.row.queued_prompts == row.queued_prompts
            && self.row.command == row.command
            && self.row.extra_args == row.extra_args
            && self.row.resume_probe_failed_sid == row.resume_probe_failed_sid
            && self.row.omp_capture_generation == row.omp_capture_generation
            && self.row.capture_started_at == row.capture_started_at
            && self.row.tool == row.tool
            && self.row.project_path == row.project_path
            && self.row.has_forced_fresh_launch() == row.has_forced_fresh_launch()
            && self.row.lifecycle_reservation == row.lifecycle_reservation
            && self.row.terminal_handoff.is_some() == row.terminal_handoff.is_some()
            && same_recovery_sandbox(self.row.sandbox_info.as_ref(), row.sandbox_info.as_ref())
            && self.row.last_error == row.last_error
            && self.row.last_error_evidence == row.last_error_evidence
    }
}

fn same_recovery_sandbox(
    left: Option<&crate::session::SandboxInfo>,
    right: Option<&crate::session::SandboxInfo>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.enabled == right.enabled
                && left.container_id == right.container_id
                && left.image == right.image
                && left.container_name == right.container_name
                && left.extra_env == right.extra_env
                && left.custom_instruction == right.custom_instruction
                && left.container_workdir == right.container_workdir
                && left.before_start_hook_env == right.before_start_hook_env
                && left.provider == right.provider
                && left.workspace_root_identity == right.workspace_root_identity
        }
        _ => false,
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

pub(crate) struct IdleDormancy {
    pub stamp: crate::time::Timestamp,
    context: crate::acp::state::NativeEventContext,
    storage: crate::session::Storage,
    _transaction: PersistedMutation,
}

#[derive(Debug, thiserror::Error)]
#[error("idle dormancy observation changed")]
struct IdleDormancyDeclined;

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

/// Why this row is being parked. Accepting durable intent never authorizes Native input.
#[derive(Clone, Copy)]
pub(crate) enum QueueAdmission {
    /// The user explicitly added a queue row, without asking for dispatch.
    Explicit,
    /// Dispatch chose to queue; recheck selection and supersede the pending turn atomically.
    Dispatch,
    /// Preflight deferred the send before issuing Native input; keep the pending turn.
    Deferred,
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
    Queued(QueuedPromptEntry),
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
    InitialReset {
        key: String,
        delivered: bool,
    },
}

enum InitialResetReceipt {
    Claim,
    Delivered,
    Refused,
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
const INITIAL_RESET_RECEIPT_PREFIX: &str = "initial-reset:";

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
        write!(key, "{byte:02x}").expect("formatting into a String is infallible");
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

fn initial_reset_receipt_key(turn_key: &str) -> String {
    format!(
        "{INITIAL_RESET_RECEIPT_PREFIX}{}",
        prompt_receipt_key(turn_key)
    )
}

fn initial_reset_is_held(inst: &Instance, turn_key: &str) -> bool {
    inst.prompt_receipts
        .as_ref()
        .is_some_and(|receipts| receipts.contains_key(&initial_reset_receipt_key(turn_key)))
}

/// `error_code` of a plugin turn whose mode is refused: see [`SendTurnError::mode_refusal`].
const MODE_NOT_APPLIED: &str = "mode_not_applied";
const QUEUED_ATTACHMENTS_EXPIRED: &str = "queued_attachments_expired";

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
    (sub, combine_queued_text(sub))
}

fn combine_queued_text(rows: &[QueuedPromptEntry]) -> String {
    rows.iter()
        .map(|e| e.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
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
    #[cfg(test)]
    pub(crate) fn is_contended(&self) -> bool {
        self.wait.is_some()
    }
}

const RECOVERY_PROBE_CONCURRENCY: usize = 4;
const RECOVERY_PUBLICATION_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);
const TERMINAL_RECOVERY_SAMPLE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

struct TerminalRecoverySample {
    snapshot: RecoverySnapshot,
    mutations: bool,
    completed_at: tokio::time::Instant,
}

impl TerminalRecoverySample {
    fn matches_row(&self, row: &Instance, mutations: bool) -> bool {
        self.mutations == mutations && self.snapshot.matches(row)
    }

    fn is_fresh(&self) -> bool {
        self.completed_at.elapsed() < TERMINAL_RECOVERY_SAMPLE_TTL
    }
}

type TerminalRecoveryProbe =
    futures_util::future::BoxFuture<'static, (String, anyhow::Result<TerminalRecoverySample>)>;

/// Terminal launch preflight can outlive a publication. Keep the assigned slots
/// and results so the next pass starts with rows that have not had a slot yet.
#[derive(Default)]
struct TerminalRecoverySweep {
    next: usize,
    in_flight: HashSet<String>,
    probes: futures_util::stream::FuturesUnordered<TerminalRecoveryProbe>,
    samples: HashMap<String, TerminalRecoverySample>,
}

pub struct SessionService {
    pub(crate) work: Arc<super::runtime::RuntimeWork>,
    native_state: std::sync::OnceLock<std::sync::Weak<super::AppState>>,
    recovery_probes: Arc<tokio::sync::Semaphore>,
    terminal_recovery: tokio::sync::Mutex<TerminalRecoverySweep>,
    native_recovery_start: std::sync::atomic::AtomicUsize,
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
    /// Single-use gate for loss between final admission/publication and native delivery.
    #[cfg(test)]
    native_prompt_send_gate: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    receipt_save_gate: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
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
    /// Pre-publish: the turn has no usable host worker and policy forbids launching one.
    Sandbox(SandboxRefusal),
    /// Pre-publish: the worker did not become ready within
    /// `WORKER_READY_TIMEOUT` (slow sandbox / spawn). The worker is still
    /// coming; retryable, and nothing was published, so the transcript is
    /// not left with a prompt no agent ever received. See #1748 and #3172.
    WorkerNotReady,
    ControlStateUnavailable,
    RecoveryRetryRefused,
    /// Pre-publish: current qualified loss/refusal preserves the pending intent.
    Unavailable(crate::acp::state::AcpConnectionUnavailability),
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
    /// Post-publish: qualified channel loss refused the forward without replay.
    UnavailableAfterPublish(crate::acp::state::AcpConnectionUnavailability),
    /// Pre-publish: resuming the worker needs the sandbox login first.
    LoginRequired(crate::session::SandboxLoginRequired),
    /// Pre-publish: the sandbox login admission ran a `host_hooks.before_start` hook and it
    /// failed; the message is the hook's own error. The caller keeps the turn.
    HookFailed(String),
    /// The handoff state could not be saved.
    PromptReceipt {
        published: bool,
    },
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
            Self::WorkerLostAfterPublish
                | Self::UnavailableAfterPublish(_)
                | Self::PromptReceipt { published: true }
                | Self::Send(_)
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
    /// Accepting the prompt would require a prohibited host launch.
    Sandbox(SandboxRefusal),
    WorkerNotReady,
    ControlStateUnavailable,
    AdmissionRefused(axum::response::Response),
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
        tracing::warn!(target: "server.session_service", %error, "cannot read sandbox.required; refusing new host launches");
        Some(Self::ConfigUnreadable)
    }

    fn from_response(response: &axum::response::Response) -> Option<Self> {
        let code = response.headers().get(crate::daemon::ERROR_CODE_HEADER)?;
        [Self::Required, Self::ConfigUnreadable]
            .into_iter()
            .find(|refused| code == refused.code().as_str())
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
            Self::Sandbox(refused) => refused.fmt(f),
            Self::WorkerNotReady | Self::WorkerLostAfterPublish => write!(f, "worker not ready"),
            Self::ControlStateUnavailable => write!(f, "session control state could not be read"),
            Self::Unavailable(unavailable) | Self::UnavailableAfterPublish(unavailable) => write!(
                f,
                "native input unavailable ({:?}, {:?}, {:?})",
                unavailable.source, unavailable.cause, unavailable.phase
            ),
            Self::AgentChanged => write!(f, "the ready worker runs another agent"),
            Self::RecoveryRetryRefused => write!(f, "the current recovery no longer allows Retry"),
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
    pending_initial_key: Option<&'a str>,
    recovery_expected: Option<&'a str>,
    reclassify_plugin_turn: bool,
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
            recovery_probes: Arc::new(tokio::sync::Semaphore::new(RECOVERY_PROBE_CONCURRENCY)),
            terminal_recovery: tokio::sync::Mutex::default(),
            native_recovery_start: std::sync::atomic::AtomicUsize::new(0),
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
            #[cfg(test)]
            native_prompt_send_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            receipt_save_gate: std::sync::Mutex::new(None),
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

    /// A maintenance pass must distinguish contention from a worker that did not refuse.
    pub(crate) async fn native_unblocked_for_maintenance(&self, id: &str) -> bool {
        let (historical, seq) = match self.acp_control_cache.native_metadata(id) {
            Some(metadata) => metadata,
            None => match self.fold_control_history(id).await {
                Ok(reduced) => (reduced.native_availability, reduced.native_control_seq),
                Err(_) => return false,
            },
        };
        self.try_native_control_projection(id, historical, seq)
            .await
            .is_some_and(|projection| projection.unavailable.is_none())
    }

    async fn touch_and_wake_on_prompt_inner(
        &self,
        id: &str,
        no_revive: bool,
        refuse_if_ignored: bool,
        allow_explicit_stop: bool,
    ) -> PromptTouch {
        use crate::acp::establishment::EstablishmentRefusal;
        use crate::acp::state::NativeObservationWait;
        use crate::daemon::AcpWorkerState;
        use crate::session::SessionStore;
        let Ok(state) = self.native_state() else {
            return PromptTouch::WorkerNotReady;
        };
        let mut current_native = self.acp_supervisor.current_native_availability(id).await;
        let worker_state = self.acp_supervisor.worker_state(id).await;
        let worker_running = worker_state == AcpWorkerState::Running;
        let can_attach = matches!(
            worker_state,
            AcpWorkerState::Absent | AcpWorkerState::Resuming
        );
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
                row.runtime,
                row.is_idle_dormant(),
            )
        };
        let observation_deadline =
            tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT;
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
            let probe_service = state.session_service.clone();
            let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let _identity = crate::session::acquire_session_identity_lock()?;
                let _title = crate::session::acquire_session_title_lock(&worker_id)?;
                let native =
                    super::session_store::NativeSessionStore::open(probe_state, &profile, None)?;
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
                let creating = probe_service.creation_queue_start(&row, Some(native.storage()));
                if let Some(outcome) = prompt_touch_rejection(
                    &row,
                    generation,
                    &title,
                    provider.as_deref(),
                    view,
                    no_revive,
                    creating,
                ) {
                    return Ok(Err(outcome));
                }
                if no_revive && !worker_running {
                    return Ok(Err(PromptTouch::RevivalRefused));
                }
                Ok(Ok((native, row, namespace, guard, creating)))
            })
            .await;
            let (native, expected, namespace, guard, creating) = match prepared {
                Ok(Ok(Ok(prepared))) => prepared,
                Ok(Ok(Err(outcome))) => return outcome,
                Ok(Err(error)) => {
                    // A malformed global config can make the native store unavailable too.
                    if let Some(refused) = self.undeliverable_message(id).await {
                        return PromptTouch::Sandbox(refused);
                    }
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
            let needs_resume = prompt_requires_wake(&expected);
            let sandbox_refusal = if needs_resume {
                SandboxRefusal::for_launch(expected.is_sandboxed())
            } else {
                self.undeliverable_message(id).await
            };
            if let Some(refused) = sandbox_refusal {
                return PromptTouch::Sandbox(refused);
            }
            let control_unreadable = match self.prompt_native_unavailability(id).await {
                Ok(Some(unavailable)) => return PromptTouch::Unavailable(unavailable),
                Ok(None) => false,
                Err(_) => true,
            };
            if control_unreadable {
                return match self
                    .prompt_queue_without_control(
                        id,
                        crate::acp::supervisor::enabled_container(expected.sandbox_info.as_ref()),
                    )
                    .await
                {
                    Some(crate::acp::dispatch::PromptDispatch::Unavailable { unavailability }) => {
                        PromptTouch::Unavailable(unavailability)
                    }
                    Some(crate::acp::dispatch::PromptDispatch::Queued { .. }) if !no_revive => {
                        PromptTouch::Touched {
                            idle_dormant: false,
                            resume_reservation: None,
                        }
                    }
                    _ => PromptTouch::ControlStateUnavailable,
                };
            }
            if creating
                && (!expected.queued_prompts.is_empty()
                    || expected.pending_initial_turn.is_some()
                    || !current_native.as_ref().is_some_and(|actor| {
                        actor.client.initial_prompt_intent_available()
                            && actor.client.initial_prompt_identity().is_none()
                    }))
            {
                return PromptTouch::Touched {
                    idle_dormant: false,
                    resume_reservation: None,
                };
            }
            // Only a foreground prompt may take a stopped, unissued creation into
            // fenced resume. The original attempt must be admitted before dispatch.
            let initial_prompt = if let Some(refusal) = Self::require_prompt_selection(&expected)
                .err()
                .filter(|_| !(allow_explicit_stop && needs_resume && expected.ready_acp_creation()))
            {
                if !needs_resume && self.admitted_queue_start(&expected, Some(native.storage())) {
                    return PromptTouch::Touched {
                        idle_dormant: false,
                        resume_reservation: None,
                    };
                }
                if needs_resume || !creating {
                    return PromptTouch::Establishment(refusal);
                }
                let Some(current) = current_native.as_mut() else {
                    return PromptTouch::Establishment(refusal);
                };
                loop {
                    match current.initial_prompt_attempt(&expected, native.storage()) {
                        Ok(Some(attempt)) => break Some(attempt),
                        Ok(None) => return PromptTouch::Establishment(refusal),
                        Err(error) => match error.downcast::<NativeObservationWait>() {
                            Ok(wait) => {
                                if !wait.settle_before(observation_deadline).await {
                                    return PromptTouch::Establishment(
                                        EstablishmentRefusal::Unconfirmed,
                                    );
                                }
                            }
                            Err(error) => {
                                return PromptTouch::Establishment(
                                    *error
                                        .downcast_ref::<EstablishmentRefusal>()
                                        .unwrap_or(&refusal),
                                );
                            }
                        },
                    }
                }
            } else {
                None
            };
            if needs_resume {
                match self.waits_on_missing_container(id).await {
                    Some(true) => {
                        return PromptTouch::Touched {
                            idle_dormant: false,
                            resume_reservation: None,
                        };
                    }
                    Some(false) => {}
                    None => return PromptTouch::ControlStateUnavailable,
                }
            }
            // No lifecycle/title flock crosses late-construction retirement.
            let (expected, reservation) = if needs_resume {
                match crate::server::api::sessions::resume_structured_prompt_wake(
                    &state,
                    expected,
                    allow_explicit_stop,
                )
                .await
                {
                    Ok(prepared) => prepared,
                    Err(response) => {
                        if let Some(refused) = SandboxRefusal::from_response(&response) {
                            return PromptTouch::Sandbox(refused);
                        }
                        if response.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE {
                            if let Some(refused) = self.host_launch_refusal(id).await {
                                return PromptTouch::Sandbox(refused);
                            }
                        }
                        return PromptTouch::AdmissionRefused(response);
                    }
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
                expected.runtime,
                namespace,
                guard,
                reservation,
                initial_prompt,
            )
        };
        // Runtime-owned wake retains exclusion if its HTTP/plugin caller disappears.
        let _exclusion = (namespace, guard);
        let mut resume_reservation = resume_reservation;
        let journal = Arc::clone(&self.acp_event_store);
        let mut commit = move || -> anyhow::Result<PromptTouch> {
            let _identity = crate::session::acquire_session_identity_lock()?;
            let _title = crate::session::acquire_session_title_lock(&worker_id)?;
            let _lifecycle = native
                .storage()
                .acquire_instance_lifecycle_lock(&worker_id)?;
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
                    row,
                    generation,
                    &title,
                    provider.as_deref(),
                    view,
                    no_revive,
                    false,
                ) {
                    refused = Some(outcome);
                    anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                }
                if let Some(policy) = SandboxRefusal::for_launch(row.is_sandboxed()) {
                    let usable = if resume_reservation.is_some() {
                        false
                    } else {
                        match has_deliverable_host_owner(
                            row,
                            native.storage(),
                            current_native.as_mut(),
                            can_attach,
                            &journal,
                        ) {
                            Ok(usable) => usable,
                            Err(error) if error.is::<NativeObservationWait>() => return Err(error),
                            Err(_) => false,
                        }
                    };
                    if !usable {
                        refused = Some(PromptTouch::Sandbox(policy));
                        anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
                    }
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
                    if let Err(refusal) = Self::require_prompt_selection(row) {
                        refused = Some(PromptTouch::Establishment(refusal));
                        return Err(refusal.into());
                    }
                } else {
                    let original = resume_reservation.as_ref()
                        .and_then(|reservation| reservation.establishment.as_ref())
                        .ok_or(crate::acp::establishment::EstablishmentRefusal::Unresolved)?;
                    anyhow::ensure!(
                        matches!(&row.acp_establishment,
                            Some(crate::acp::establishment::AcpEstablishment::Pending { attempt, .. })
                                if attempt.same_source(original)),
                        crate::acp::establishment::EstablishmentRefusal::Superseded
                    );
                }
                let unavailable = if let Some(current) = current_native.as_mut() {
                    let selected = current
                        .scope
                        .choice
                        .as_ref()
                        .is_some_and(|choice| choice.matches(row));
                    let same_context = current.scope.context
                        == crate::acp::state::NativeEventContext::capture(row, native.storage())?;
                    let active = if same_context {
                        match current.refresh(&worker_id, selected) {
                            Ok(active) => active,
                            Err(wait) if initial_prompt.is_some() => return Err(wait.into()),
                            Err(_) => false,
                        }
                    } else {
                        false
                    };
                    if !active {
                        if initial_prompt.is_some() {
                            anyhow::bail!(EstablishmentRefusal::Superseded);
                        }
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
                    Ok(PromptTouch::Touched {
                        idle_dormant,
                        resume_reservation: resume_reservation.take(),
                    })
                }
                Err(error) => match refused {
                    Some(outcome) => Ok(outcome),
                    None => Err(error),
                },
            }
        };
        loop {
            let result = tokio::task::spawn_blocking(move || {
                let outcome = commit();
                (commit, outcome)
            })
            .await;
            match result {
                Ok((_, Ok(outcome))) => return outcome,
                Ok((retry, Err(error))) => match error.downcast::<NativeObservationWait>() {
                    Ok(wait) => {
                        // No row update committed. All storage locks are free, so the
                        // next probe can recheck the same actor and creation attempt.
                        if !wait.settle_before(observation_deadline).await {
                            return match self.host_launch_refusal(id).await {
                                Some(refused) => PromptTouch::Sandbox(refused),
                                None => {
                                    PromptTouch::Establishment(EstablishmentRefusal::Unconfirmed)
                                }
                            };
                        }
                        commit = retry;
                    }
                    Err(error) => {
                        if let Some(refused) = self.undeliverable_message(id).await {
                            return PromptTouch::Sandbox(refused);
                        }
                        if let Some(refusal) = error.downcast_ref::<EstablishmentRefusal>() {
                            return PromptTouch::Establishment(*refusal);
                        }
                        tracing::warn!(target: "server.session_service", session = %id, %error,
                            "canonical prompt touch and wake failed");
                        return PromptTouch::WorkerNotReady;
                    }
                },
                Err(error) => {
                    tracing::warn!(target: "server.session_service", session = %id, %error,
                        "canonical prompt touch worker failed");
                    return PromptTouch::WorkerNotReady;
                }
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
        self.send_turn_inner(
            caller,
            id,
            turn,
            SendTurnContext {
                reclassify_plugin_turn: true,
                ..Default::default()
            },
        )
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
        recovery_expected: Option<&str>,
    ) -> Result<Option<u64>, SendTurnError> {
        self.send_turn_inner(
            caller,
            id,
            turn,
            SendTurnContext {
                observed_stop,
                submission,
                recovery_expected,
                ..Default::default()
            },
        )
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

    /// The refusal for a message that would need a new host worker. A runner with
    /// certified Native custody can be reattached without launching one.
    pub(crate) async fn undeliverable_message(&self, id: &str) -> Option<SandboxRefusal> {
        let refused = self.host_launch_refusal(id).await?;
        let (profile, created_at, generation) = {
            let instances = self.instances.read().await;
            let row = instances
                .iter()
                .find(|row| row.id == id && row.is_structured())?;
            (
                row.source_profile.clone(),
                row.created_at,
                row.lifecycle_generation,
            )
        };
        let current = self.acp_supervisor.current_native_availability(id).await;
        let can_attach = matches!(
            self.acp_supervisor.worker_state(id).await,
            crate::daemon::AcpWorkerState::Absent | crate::daemon::AcpWorkerState::Resuming,
        );
        let journal = Arc::clone(&self.acp_event_store);
        let id = id.to_owned();
        let mut current = current;
        let mut observe = move || -> anyhow::Result<bool> {
            let fence = crate::session::NativeInputFence::capture_route(
                &profile, &id, created_at, generation, false, None,
            )?;
            Ok(fence
                .lock_observation_project(
                    |row, storage| {
                        if row.is_sandboxed() {
                            return Ok(true);
                        }
                        has_deliverable_host_owner(
                            row,
                            storage,
                            current.as_mut(),
                            can_attach,
                            &journal,
                        )
                    },
                    false,
                )?
                .is_some_and(|(_, usable)| usable))
        };
        let deadline = tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT;
        loop {
            let observed = tokio::task::spawn_blocking(move || {
                let usable = observe();
                (observe, usable)
            })
            .await;
            match observed {
                Ok((_, Ok(true))) => return None,
                Ok((retry, Err(error))) => {
                    let Ok(wait) = error.downcast::<crate::acp::state::NativeObservationWait>()
                    else {
                        return Some(refused);
                    };
                    if !wait.settle_before(deadline).await {
                        return Some(refused);
                    }
                    observe = retry;
                }
                _ => return Some(refused),
            }
        }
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

    /// Preflight rejected the launch before Native input. Restore only the unissued
    /// selection this reservation armed, keeping the original creation eligible to start.
    async fn restore_preflight_selection(
        &self,
        preflight: Option<(
            &Arc<crate::acp::establishment::EstablishmentAttempt>,
            &crate::acp::runner_lifecycle::Lease,
        )>,
    ) -> Result<(), SendTurnError> {
        use crate::acp::establishment::{
            AcpEstablishment, AuthorityPhase, CreationStage, EstablishmentDispatch,
            EstablishmentOrigin, EstablishmentRefusal,
        };
        use crate::process::worker_registry;
        use crate::session::SessionStore;

        let Some((attempt, lease)) = preflight.filter(|(attempt, _)| attempt.producer.is_none())
        else {
            return Ok(());
        };
        let creation = match attempt.origin {
            EstablishmentOrigin::Selection => None,
            EstablishmentOrigin::Creation {
                stage: CreationStage::Admitted,
            } => Some((self.acp_supervisor.clone(), lease.clone())),
            _ => return Ok(()),
        };
        let attempt = Arc::clone(attempt);
        let state = self
            .native_state()
            .map_err(|_| SendTurnError::ControlStateUnavailable)?;
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let store = crate::server::session_store::NativeSessionStore::open(
                state,
                &attempt.profile,
                Some(attempt.session_id.clone()),
            )?;
            let storage = store.storage();
            let _lifecycle = storage.acquire_instance_lifecycle_lock(&attempt.session_id)?;
            // No launch was given this reservation. Keep a newer Stop or a
            // different runner from racing the rollback of this creation.
            let _registry = if let Some((supervisor, lease)) = &creation {
                let registry = worker_registry::try_registry_lock(&attempt.session_id)?
                    .ok_or(worker_registry::RegistryBusy)?;
                supervisor.validate_reserved_resume(lease)?;
                anyhow::ensure!(
                    !lease.is_borrowed_attach()
                        && lease.spawned_runner().is_none()
                        && registry.stop()?.is_none()
                        && registry.record()?.is_none(),
                    EstablishmentRefusal::Superseded
                );
                Some(registry)
            } else {
                None
            };
            store.commit_unissued_selection(&mut |rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == attempt.session_id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    matches!(
                        &row.acp_establishment,
                        Some(AcpEstablishment::Pending {
                            dispatch: Some(EstablishmentDispatch::Unissued), ..
                        })
                    ) && row.unissued_acp_switch().is_none()
                        && attempt.matches_pending(row, storage)?,
                    EstablishmentRefusal::Superseded
                );
                if creation.is_some() {
                    row.release_unissued_acp_selection(storage, &attempt)?;
                } else {
                    anyhow::ensure!(
                        attempt.preimage.selection_matches(row),
                        EstablishmentRefusal::Superseded
                    );
                    row.acp_establishment = match attempt.preimage.authority {
                        None => None,
                        Some(key) if key.phase == AuthorityPhase::Applied => {
                            Some(AcpEstablishment::Applied { attempt_id: key.id })
                        }
                        Some(_) => return Err(EstablishmentRefusal::Superseded.into()),
                    };
                }
                row.validate_acp_establishment(storage)
            })
        })
        .await
        .map_err(|_| SendTurnError::ControlStateUnavailable)?
        .map_err(|error| {
            if let Some(refusal) = error.downcast_ref::<EstablishmentRefusal>() {
                SendTurnError::ResumeFailed((*refusal).into())
            } else {
                tracing::warn!(target: "acp.supervisor", %error, "could not restore preflight selection");
                SendTurnError::ControlStateUnavailable
            }
        })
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
            pending_initial_key,
            recovery_expected,
            reclassify_plugin_turn,
        } = context;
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
        let (
            acp_mode_id,
            yolo_mode,
            agent_key,
            profile,
            project_path,
            initial_candidate,
            unresolved,
        ) = {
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
            let mut unresolved = None;
            if let Err(refusal) = Self::require_prompt_selection(inst) {
                let original = resume_reservation
                    .as_ref()
                    .and_then(|reservation| reservation.establishment.as_ref());
                initial_candidate = resume_reservation.is_none()
                    && matches!(
                        &inst.acp_establishment,
                        Some(crate::acp::establishment::AcpEstablishment::Pending {
                            attempt,
                            dispatch: Some(_),
                        }) if matches!(attempt.origin,
                                crate::acp::establishment::EstablishmentOrigin::Creation {
                                    stage: crate::acp::establishment::CreationStage::Admitted
                                })
                    );
                if !initial_candidate
                    && !original.is_some_and(|original| {
                        matches!(&inst.acp_establishment,
                        Some(crate::acp::establishment::AcpEstablishment::Pending { attempt, .. })
                            if attempt.same_source(original))
                    })
                {
                    unresolved = Some(refusal);
                }
            }
            (
                inst.acp_mode_id.clone(),
                inst.yolo_mode,
                inst.agent_name.clone().unwrap_or_else(|| inst.tool.clone()),
                inst.source_profile.clone(),
                inst.project_path.clone(),
                initial_candidate,
                unresolved,
            )
        };
        if recovery_expected.is_some() && (initial_candidate || unresolved.is_some()) {
            return Err(SendTurnError::RecoveryRetryRefused);
        }
        let starts_process = woke_idle_dormant
            || resume_reservation
                .as_ref()
                .is_some_and(|reservation| !reservation.lease().is_borrowed_attach());
        let sandbox_refusal = if starts_process {
            self.host_launch_refusal(id).await
        } else {
            self.undeliverable_message(id).await
        };
        if let Some(refused) = sandbox_refusal {
            return Err(SendTurnError::Sandbox(refused));
        }
        if let Some(refusal) = unresolved {
            return Err(SendTurnError::ResumeFailed(refusal.into()));
        }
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
        let preflight = resume_reservation.as_ref().and_then(|reservation| {
            reservation
                .establishment
                .as_ref()
                .map(|attempt| (attempt, reservation.lease()))
        });
        if needs_resume {
            match self.waits_on_missing_container(id).await {
                Some(true) => {
                    self.restore_preflight_selection(preflight).await?;
                    return Err(SendTurnError::ContainerMissing);
                }
                Some(false) => {}
                None => return Err(SendTurnError::ControlStateUnavailable),
            }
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
                            Ok(hook) => {
                                self.restore_preflight_selection(preflight).await?;
                                return Err(SendTurnError::HookFailed(hook.to_string()));
                            }
                            // A runtime that cannot log in is refused by the launch itself,
                            // and a store that cannot open by the container ensure.
                            Err(_) => Ok(()),
                        },
                    },
                    // A join error falls through to the same gate in the container ensure.
                    Err(_) => Ok(()),
                };
                if let Err(blocked) = gate {
                    self.restore_preflight_selection(preflight).await?;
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
                Err(crate::acp::supervisor::SupervisorError::SandboxRequired(_)) => {
                    return Err(SendTurnError::Sandbox(SandboxRefusal::Required));
                }
                Err(e) => {
                    if !matches!(
                        e,
                        crate::acp::supervisor::SupervisorError::StopSuperseded(_)
                    ) {
                        if let Some(refused) = self.undeliverable_message(id).await {
                            return Err(SendTurnError::Sandbox(refused));
                        }
                    }
                    return Err(SendTurnError::ResumeFailed(e));
                }
            }
        }
        // Gate the publish below on the worker actually being there.
        let deadline = tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT;
        if initial.is_none() {
            if let Err(e) = self.acp_supervisor.wait_until_ready(id).await {
                if let Some(result) = stop_refusal {
                    if let Ok(Ok(error)) = tokio::time::timeout_at(deadline, result).await {
                        if matches!(
                            error,
                            crate::acp::supervisor::SupervisorError::SandboxRequired(_)
                        ) {
                            return Err(SendTurnError::Sandbox(SandboxRefusal::Required));
                        }
                        if !matches!(
                            error,
                            crate::acp::supervisor::SupervisorError::StopSuperseded(_)
                        ) {
                            if let Some(refused) = self.undeliverable_message(id).await {
                                return Err(SendTurnError::Sandbox(refused));
                            }
                        }
                        return Err(SendTurnError::ResumeFailed(error));
                    }
                }
                let refused = if matches!(
                    e,
                    crate::acp::supervisor::SupervisorError::SandboxRequired(_)
                ) {
                    Some(SandboxRefusal::Required)
                } else {
                    self.undeliverable_message(id).await
                };
                if let Some(refused) = refused {
                    return Err(SendTurnError::Sandbox(refused));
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
        // Classified last, so every other refusal keeps its precedence. Only a turn the plugin
        // sent (the initial turn, `sessions.turn.send`) without a stored mode, as after an agent
        // switch, is admitted on the current agent's initial mode as `sessions.create` admits an
        // omitted mode. A queued row is delivered as a direct prompt is, and a message's admission
        // is the `session.message` grant, not a mode.
        let acp_mode_id = match (caller, acp_mode_id) {
            (SessionCaller::Plugin { plugin_id }, None) if reclassify_plugin_turn => {
                let plugin_id = plugin_id.clone();
                let admitted = tokio::task::spawn_blocking(move || {
                    let config =
                        crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                            &profile,
                            std::path::Path::new(&project_path),
                        );
                    let unattended = crate::plugin::registry().get(&plugin_id).is_some_and(|p| {
                        p.active()
                            && p.manifest.capabilities.iter().any(|c| {
                                c.as_str()
                                    == crate::server::plugin_session_api::CAP_SESSION_UNATTENDED
                            })
                    });
                    crate::plugin::automation_policy::plugin_turn_mode(
                        &agent_key,
                        unattended,
                        &crate::acp::AgentRegistry::with_defaults(),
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
                })?
            }
            (_, mode) => mode,
        };
        // A plugin-delivered turn must run under the session's persisted explicit mode. A queued
        // row the plugin did not send (`Plugin` without `reclassify_plugin_turn`) is the user's.
        if initial.is_none()
            && (matches!(caller, SessionCaller::PluginMessage { .. })
                || (matches!(caller, SessionCaller::Plugin { .. }) && reclassify_plugin_turn))
        {
            if let Some(mode_id) = &acp_mode_id {
                if let Err(e) = self.acp_supervisor.set_mode_confirmed(id, mode_id).await {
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
        let mut receiver = None;
        let classified = match classified_as {
            // A turn cut for one agent must not reach a worker a resume started as another.
            Some(cut) => {
                let (client, receiving, epoch, pinned) = self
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
                if pinned.is_some_and(|pinned| pinned != cut.execution) {
                    tracing::info!(
                        target: "acp.queue",
                        session = %id,
                        "the ready worker runs another execution; withholding the turn"
                    );
                    return Err(SendTurnError::AgentChanged);
                }
                // The carried prompt's original transcript entry can precede this launch's
                // idle fold. Keep durable rows queued while the actor still owns that prompt.
                if (!prompt_ids.is_empty() || scheduled_prompt_id.is_some())
                    && client.has_carried_work()
                {
                    return Err(SendTurnError::WorkerNotReady);
                }
                receiver = Some((client, receiving, epoch));
                Some(cut)
            }
            None => self.agent_profile(id, Some(text)).await,
        };
        if let Some(expected) = recovery_expected {
            let (client, agent, epoch, _) = self
                .acp_supervisor
                .classified_receiver(id)
                .await
                .ok_or(SendTurnError::RecoveryRetryRefused)?;
            let owner = client
                .connected_runner()
                .ok_or(SendTurnError::RecoveryRetryRefused)?;
            if client.has_carried_work()
                || !self.structured_retry_allowed(id, expected, owner).await
                || !self
                    .acp_supervisor
                    .classified_receiver_is_ready(id, epoch)
                    .await
            {
                return Err(SendTurnError::RecoveryRetryRefused);
            }
            receiver = Some((client, agent, epoch));
        }
        let execution = match (classified, caller.message_origin()) {
            (Some(classified), Some(_)) => self.plugin_message_execution(id, classified).await,
            (Some(classified), None) => classified.execution,
            (None, _) => self.acp_supervisor.execution_for_session(id, text).await,
        };
        if recovery_expected.is_some() && execution.drives_reset(text) {
            return Err(SendTurnError::RecoveryRetryRefused);
        }
        let reset_yolo_mode_id = execution.yolo_mode_id.clone();
        let receipt_ids: Arc<[String]> = Arc::from(prompt_ids.as_slice());
        let initial_reset_key =
            pending_initial_key.filter(|_| initial.is_none() && execution.drives_reset(text));
        if !prompt_ids.is_empty() || scheduled_prompt_id.is_some() || initial_reset_key.is_some() {
            self.flush_prompt_outcome(id)
                .await
                .map_err(|_| SendTurnError::PromptReceipt { published: false })?;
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
        if let Some(key) = initial_reset_key {
            self.persist_initial_reset_receipt(id, key, InitialResetReceipt::Claim)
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
                    origin_plugin: caller.message_origin().map(str::to_string),
                    origin_session: origin_session
                        .or_else(|| caller.origin_session().map(str::to_string)),
                    classified_as: Some(execution),
                },
            )
            .await;
        if let Some(initial) = initial {
            let seq = published.seq.ok_or(SendTurnError::WorkerLostAfterPublish)?;
            // The journal contains the user's original input. Claim instructions
            // only after publication, and finish the handoff even if the caller drops.
            let commit = tokio::spawn({
                let service = Arc::clone(self);
                let (id, text) = (id.to_owned(), text.to_owned());
                let submission = submission.clone();
                async move {
                    let _submission = submission;
                    let forwarded = service
                        .with_default_instructions(
                            &id,
                            &text,
                            takes_default_instructions(&text, synthesized, origin),
                        )
                        .await;
                    initial.commit(seq, (forwarded != text).then_some(forwarded))
                }
            });
            if let Err(error) = commit
                .await
                .map_err(|_| SendTurnError::WorkerLostAfterPublish)?
            {
                self.record_failed_handoff(
                    id,
                    crate::acp::transcript::prompt_row_id(
                        receipt_ids.first().map(String::as_str),
                        seq,
                    ),
                    PromptHandoffFailure {
                        outcome: crate::acp::state::PromptHandoffOutcome::Refused,
                        reason: error.to_string(),
                        attempt: seq,
                    },
                );
                return Err(SendTurnError::Send(error.into()));
            }
            if !receipt_ids.is_empty() {
                self.pending_prompt_outcomes
                    .lock()
                    .expect("pending prompt outcomes mutex poisoned")
                    .insert(
                        id.to_owned(),
                        PendingPromptOutcome::Ordinary {
                            ids: receipt_ids,
                            receipt: Some(PromptReceipt::Delivered),
                        },
                    );
                _ = self.flush_prompt_outcome(id).await;
            }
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
                        _ = arrived.send(());
                        _ = released.await;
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
                    Some((client, _, _)) => {
                        self.acp_supervisor
                            .reset_client_context(
                                client,
                                id,
                                reset_yolo_mode_id.as_deref(),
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
        // A reset can have reached Native without a confirmed outcome. Its receipt
        // must continue to hold the original queue boundary.
        let unknown = matches!(
            outcome,
            Err(SupervisorError::Acp(
                crate::acp::acp_client::AcpError::ResetOutcomeUnknown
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
                    reason: match error {
                        SupervisorError::Acp(
                            error @ crate::acp::acp_client::AcpError::ResetOutcomeUnknown,
                        ) => error.to_string(),
                        error => error.to_string(),
                    },
                    attempt: seq,
                },
            );
        }
        let pending = if let Some(prompt_id) = scheduled_prompt_id {
            outcome.is_ok().then(|| PendingPromptOutcome::Scheduled {
                prompt_id: prompt_id.to_owned(),
            })
        } else if let Some(key) = initial_reset_key {
            (!unknown).then(|| PendingPromptOutcome::InitialReset {
                key: key.to_owned(),
                delivered: outcome.is_ok(),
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
                        #[cfg(test)]
                        {
                            let gate = service.receipt_save_gate.lock().unwrap().take();
                            if let Some(gate) = gate {
                                _ = gate.await;
                            }
                        }
                        _ = service.flush_prompt_outcome(&id).await;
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
            Err(crate::acp::supervisor::SupervisorError::Acp(
                crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailable),
            )) => Err(SendTurnError::UnavailableAfterPublish(unavailable)),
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
        if let Err(error) = consumed.await {
            tracing::error!(target: "task.panic", %error, "default instructions claim task failed");
        }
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
    ///
    /// A ready agent that reads as busy or failed holds the prompt. One drain keeps rechecking it
    /// under one claim, so the time it has been held survives every attempt, and the turn fails
    /// once that passes the budget.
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

    /// One drain, until the turn is typed, failed or let go; `true` when the
    /// launch was replaced during a failed wait and the new launch's turn needs
    /// its own drain, now the claim is free. A launch replaced during a
    /// successful wait returns `false` when nothing held the turn: the
    /// reconciler's next pass picks up the new launch.
    async fn drain_terminal_initial_turn_once(
        self: &Arc<Self>,
        id: &str,
        ready_budget: std::time::Duration,
    ) -> bool {
        let Some(_claim) = self.claim_pending_drain(id) else {
            return false;
        };
        let mut hold = None;
        loop {
            match self
                .attempt_terminal_initial_turn(id, ready_budget, &mut hold)
                .await
            {
                TurnAttempt::Finished => return false,
                TurnAttempt::Replaced => return true,
                // Without a hold there is no time to keep, so the reconciler retries.
                TurnAttempt::Deferred if hold.is_none() => return false,
                TurnAttempt::Deferred | TurnAttempt::Held => {}
            }
            tokio::select! {
                _ = self.work.shutdown.cancelled() => return false,
                _ = tokio::time::sleep(HELD_TURN_RECHECK.min(ready_budget)) => {}
            }
        }
    }

    /// One wait and one read of the pane. `hold` is when a prompt that a ready agent held must be
    /// typed by, for the launch and turn it was read on.
    async fn attempt_terminal_initial_turn(
        self: &Arc<Self>,
        id: &str,
        ready_budget: std::time::Duration,
        hold: &mut Option<HeldTerminalTurn>,
    ) -> TurnAttempt {
        let Some((instance, turn)) = self.undelivered_terminal_turn(id).await else {
            return TurnAttempt::Finished;
        };
        let text = turn.text.clone();
        let probe = instance.clone();
        let deadline = held_deadline(hold, &instance, &turn.key());
        let wait = deadline.map_or(ready_budget, |deadline| {
            deadline.saturating_duration_since(std::time::Instant::now())
        });
        let ready = tokio::task::spawn_blocking(move || wait_for_terminal_agent(&probe, wait))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result);
        if let Err(mut error) = ready {
            // A dialog or draft names its own remedy; any other failure is the hold running out.
            if error.downcast_ref::<TerminalPromptBlocker>().is_none() {
                if let Err(expired) = ensure_hold_open(deadline, ready_budget) {
                    error = expired;
                }
            }
            return match self.undelivered_terminal_turn(id).await {
                Some((current, current_turn))
                    if same_terminal_turn(&current, &current_turn.text, &instance, &text) =>
                {
                    // A rename that lands before the write leaves the error unrecorded.
                    if self.report_undelivered_turn(&instance, &text, &error).await {
                        TurnAttempt::Finished
                    } else {
                        TurnAttempt::Deferred
                    }
                }
                // Still the held turn of the same launch: its deadline stands.
                Some((current, current_turn))
                    if held_deadline(hold, &current, &current_turn.key()).is_some() =>
                {
                    TurnAttempt::Deferred
                }
                Some(_) => TurnAttempt::Replaced,
                None => TurnAttempt::Finished,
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
            return TurnAttempt::Finished;
        };
        let lock = self.instance_lock(id).await;
        let _guard = lock.lock().await;
        // The wait released every guard; type only into the same turn of the
        // same launch.
        let Some((current, current_turn)) = self.undelivered_terminal_turn(id).await else {
            return TurnAttempt::Finished;
        };
        if current.lifecycle_reservation.is_some()
            || !same_terminal_turn(&current, &current_turn.text, &instance, &text)
        {
            return TurnAttempt::Deferred;
        }
        let turn_key = current_turn.key();
        let deadline = held_deadline(hold, &current, &turn_key);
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
        let delivered = tokio::task::spawn_blocking(move || -> anyhow::Result<TurnAttempt> {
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
                        return Ok(TurnAttempt::Deferred);
                    }
                }
                if (target.lifecycle_generation, &target.title) != (probed.0, &probed.1)
                    || target.is_snoozed()
                    || !target
                        .pending_initial_turn
                        .as_ref()
                        .is_some_and(|turn| turn.error.is_none() && turn.text == typed)
                {
                    return Ok(TurnAttempt::Deferred);
                }
            }
            let pane = crate::server::api::sessions::ready_agent_pane_for_automatic_input(&target)?
                .ok_or_else(|| anyhow::anyhow!("the agent is no longer running"))?;
            // The waits ran before these guards; what is on screen now decides.
            // Check, capture and type address the pane the process check saw.
            let tmux = target.tmux_session()?;
            let receipt = tmux.observe_input_pane(&pane)?;
            let accepts = pane_accepts_automatic_input(&target, &tmux, &pane)?;
            ensure_hold_open(deadline, ready_budget)?;
            if !accepts {
                return Ok(TurnAttempt::Held);
            }
            crate::tmux::Session::send_keys_to_observed_pane_when(
                &receipt,
                &typed,
                target.send_keys_enter_delay(),
                || ensure_hold_open(deadline, ready_budget),
            )?;
            Ok(TurnAttempt::Finished)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        if matches!(delivered, Ok(TurnAttempt::Held)) && deadline.is_none() {
            *hold = Some(HeldTerminalTurn {
                launch_started_at: current.capture_started_at,
                turn_key: turn_key.clone(),
                deadline: std::time::Instant::now() + ready_budget,
            });
        }
        match delivered {
            Ok(TurnAttempt::Finished) => {
                self.clear_pending_initial_turn(id).await;
                TurnAttempt::Finished
            }
            Ok(attempt) => {
                let mut instances = self.instances.write().await;
                if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                    inst.abandon_first_turn_handoff(&turn_key);
                }
                attempt
            }
            Err(error) => {
                {
                    let mut instances = self.instances.write().await;
                    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                        inst.abandon_first_turn_handoff(&turn_key);
                    }
                }
                self.report_undelivered_turn(&current, &text, &error).await;
                TurnAttempt::Finished
            }
        }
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
                (turn.is_creation_prompt()
                    && self.turn_is_deliverable(id, turn)
                    && !initial_reset_is_held(i, &turn.key()))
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

    /// Whether the error was recorded, as [`Self::fail_pending_initial_turn`].
    async fn report_undelivered_turn(
        self: &Arc<Self>,
        waited: &Instance,
        text: &str,
        error: &anyhow::Error,
    ) -> bool {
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
            .await
    }

    /// Mark the turn undelivered, in memory and on disk, only while the row is
    /// still the launch and turn that was waited on. `false` when it is not.
    async fn fail_pending_initial_turn(
        self: &Arc<Self>,
        waited: &Instance,
        text: &str,
        reason: String,
        code: Option<&'static str>,
    ) -> bool {
        let (waited, text) = (waited.clone(), text.to_string());
        let outcome = self
            .mutate_instance_persisted_with(&waited.id.clone(), move |inst, _| {
                let same = inst.lifecycle_generation == waited.lifecycle_generation
                    && inst.title == waited.title
                    && inst.tool == waited.tool;
                let turn = inst
                    .pending_initial_turn
                    .as_mut()
                    .filter(|turn| same && turn.text == text);
                let recorded = turn.is_some();
                if let Some(turn) = turn {
                    turn.error = Some(reason);
                    turn.error_code = code.map(str::to_string);
                }
                (recorded, None)
            })
            .await;
        if matches!(outcome, Some((_, Err(_)))) {
            tracing::warn!(
                target: "tmux.command",
                "failed to persist initial prompt error; a daemon restart retries the prompt"
            );
        }
        matches!(outcome, Some((true, _)))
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
        let Some(submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        _ = self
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
        let (turn, turn_key, profile, caller) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances
                .iter()
                .find(|i| i.id == id && i.launch_is_finalized() && i.terminal_handoff.is_none())
            else {
                return true;
            };
            let Some(turn) = inst.pending_initial_turn.as_ref() else {
                return true;
            };
            let turn_key = turn.key();
            if initial_reset_is_held(inst, &turn_key) {
                return false;
            }
            if !self.turn_is_deliverable(id, turn) {
                return true;
            }
            let caller = match &inst.created_by_plugin {
                Some(plugin_id) => SessionCaller::Plugin {
                    plugin_id: plugin_id.clone(),
                },
                None => SessionCaller::User,
            };
            (turn.clone(), turn_key, inst.source_profile.clone(), caller)
        };
        let crate::session::PendingInitialTurn {
            text,
            attachments: attachment_refs,
            synthesized,
            origin,
            origin_session,
            ..
        } = turn;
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
        {
            let mut instances = self.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.arm_first_turn_handoff(&turn_key);
            }
        }
        if let Err(e) = self
            .send_turn_inner(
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
                    origin_session,
                    no_revive: false,
                },
                SendTurnContext {
                    pending_initial_key: Some(&turn_key),
                    reclassify_plugin_turn: true,
                    ..Default::default()
                },
            )
            .await
        {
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
                return false;
            }
            tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                "pending initial turn delivery failed; the reconciler will retry: {e}"
            );
            return false;
        }
        {
            let mut instances = self.instances.write().await;
            let Some(inst) = instances.iter_mut().find(|i| i.id == id) else {
                return true;
            };
            // A reset settles the turn and receipt together, or leaves both for retry.
            if initial_reset_is_held(inst, &turn_key)
                || !inst
                    .pending_initial_turn
                    .as_ref()
                    .is_some_and(|turn| turn.key() == turn_key)
            {
                return true;
            }
            inst.pending_initial_turn = None;
            self.invalidate_disk_snapshots();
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
        let turn = crate::session::PendingInitialTurn::continuation(text, attachments, origin);
        let profile = {
            let mut instances = self.instances.write().await;
            match instances.iter_mut().find(|i| i.id == id) {
                Some(inst)
                    if inst.pending_initial_turn.as_ref().is_none_or(|turn| {
                        turn.error_code.as_deref() == Some(DEFERRED_RATE_LIMIT_REPLAY)
                    }) =>
                {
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
        self.clear_pending_turn(id, false).await;
    }

    /// A named queue row does not replace pending intent while selection is unresolved.
    pub(crate) async fn clear_pending_turn_for_queued_dispatch(self: &Arc<Self>, id: &str) {
        self.clear_pending_turn(id, true).await;
    }

    async fn clear_pending_turn(self: &Arc<Self>, id: &str, preserve_unresolved: bool) {
        let Some(turn_key) = self
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id && !(preserve_unresolved && i.has_unresolved_acp_establishment()))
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
        self.mutate_instance_persisted_checked(id, false, mutate)
            .await
    }

    async fn mutate_instance_persisted_checked<T, F>(
        self: &Arc<Self>,
        id: &str,
        check_queue_selection: bool,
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
                            if check_queue_selection
                                && !service.can_queue_for_selection(inst, &storage)
                            {
                                return Ok(false);
                            }
                            let clear_pending = match &mirrored.pending_turn_clear {
                                PendingTurnClear::None => false,
                                PendingTurnClear::Any => true,
                                PendingTurnClear::Turn(key) => inst.pending_initial_turn.as_ref()
                                    .is_some_and(|turn| turn.key() == *key),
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
            QueueAdmission::Dispatch,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the prompt identity, payload, sender, and supersession policy are inputs to one queue commit"
    )]
    /// Commit the queue row before acknowledging it to the caller.
    pub(crate) async fn enqueue_prompt_durably(
        self: &Arc<Self>,
        id: &str,
        prompt_id: String,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin_device: Option<String>,
        sender: QueueSender,
        admission: QueueAdmission,
    ) -> Result<Option<QueuedPromptEntry>, QueuePersistFailed> {
        let check_selection = matches!(admission, QueueAdmission::Dispatch);
        let outcome = self
            .mutate_instance_persisted_checked(id, check_selection, move |inst, clear| {
                let previous_row = inst
                    .queued_prompts
                    .iter()
                    .find(|q| q.id == prompt_id)
                    .cloned();
                let previous_seq = inst.queued_prompt_next_seq;
                let entry = enqueue_row(inst, prompt_id, text, attachments, origin_device, sender);
                let continuation = if matches!(admission, QueueAdmission::Dispatch)
                    && !Self::pending_creation(inst)
                {
                    *clear = PendingTurnClear::Any;
                    inst.pending_initial_turn.take()
                } else if matches!(admission, QueueAdmission::Explicit) && previous_row.is_none() {
                    let superseded = inst
                        .pending_initial_turn
                        .as_ref()
                        .and_then(|turn| turn.acp_restart_limit_at_ms().map(|limit| (turn, limit)))
                        .filter(|(_, limit)| {
                            crate::time::Timestamp::parse_rfc3339(&entry.created_at)
                                .is_ok_and(|at| at.as_millis() > *limit)
                        });
                    if let Some((turn, _)) = superseded {
                        *clear = PendingTurnClear::Turn(turn.key());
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
                    Some(q) => {
                        let previous = q.clone();
                        q.text = text;
                        q.origin_plugin = None;
                        q.origin_session = None;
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
            .map(PromptAdmission::Queued)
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
                PendingPromptOutcome::InitialReset { key, delivered } => {
                    let receipt = if delivered {
                        InitialResetReceipt::Delivered
                    } else {
                        InitialResetReceipt::Refused
                    };
                    self.persist_initial_reset_receipt(id, &key, receipt)
                        .await?;
                }
            }
            self.pending_prompt_outcomes
                .lock()
                .expect("pending prompt outcomes mutex poisoned")
                .remove(id);
        }
        Ok(())
    }

    async fn persist_initial_reset_receipt(
        self: &Arc<Self>,
        id: &str,
        turn_key: &str,
        action: InitialResetReceipt,
    ) -> Result<(), QueuePersistFailed> {
        let turn_key = turn_key.to_owned();
        let receipt_key = initial_reset_receipt_key(&turn_key);
        let outcome = self
            .mutate_instance_persisted_with(id, move |inst, clear| {
                let current = inst
                    .pending_initial_turn
                    .as_ref()
                    .is_some_and(|turn| turn.key() == turn_key);
                let claim = matches!(action, InitialResetReceipt::Claim);
                if claim && (!current || initial_reset_is_held(inst, &turn_key)) {
                    return (false, None);
                }
                let previous_receipts = inst.prompt_receipts.clone();
                let receipts = inst.prompt_receipts.get_or_insert_with(IndexMap::new);
                let previous_turn = if claim {
                    receipts.retain(|key, _| !key.starts_with(INITIAL_RESET_RECEIPT_PREFIX));
                    receipts.insert(receipt_key, PromptReceipt::DeliveryUnknown);
                    None
                } else {
                    receipts.shift_remove(&receipt_key);
                    if current && matches!(action, InitialResetReceipt::Delivered) {
                        *clear = PendingTurnClear::Turn(turn_key);
                        inst.pending_initial_turn.take()
                    } else {
                        None
                    }
                };
                if receipts.is_empty() {
                    inst.prompt_receipts = None;
                }
                let undo: Undo = Box::new(move |inst| {
                    inst.prompt_receipts = previous_receipts;
                    if let Some(turn) = previous_turn {
                        inst.pending_initial_turn = Some(turn);
                    }
                });
                (true, Some(undo))
            })
            .await;
        match outcome {
            Some((true, persisted)) => persisted,
            _ => Err(QueuePersistFailed::RolledBack),
        }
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
                _ = self.flush_prompt_outcome(&id).await;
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
    pub(crate) async fn fold_control_state(
        &self,
        id: &str,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        let reduced = self.fold_control_history(id).await?;
        self.project_control_state(id, reduced).await
    }

    pub(crate) async fn try_fold_maintenance_control_state(
        &self,
        id: &str,
    ) -> Option<crate::acp::state::AcpState> {
        let mut reduced = self.fold_control_history(id).await.ok()?;
        let projection = self
            .try_native_control_projection(
                id,
                reduced.native_availability,
                reduced.native_control_seq,
            )
            .await?;
        reduced.apply_native_availability(projection);
        self.acp_control_cache
            .try_original_decisions(id, reduced.last_seq)
            .await
            .ok()?
            .apply(&mut reduced);
        Some(reduced)
    }

    /// Like the control fold, but queue display never waits indefinitely for Native custody.
    /// The caller shares one settling deadline across all rows in a publication.
    pub(crate) async fn fold_queue_control_state(
        &self,
        id: &str,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<Option<crate::acp::state::AcpState>> {
        let (mut reduced, observation) = self.fold_control_observation(id).await?;
        let Some((projection, _)) = self
            .requalify_native_control_observation(id, observation, Some(deadline))
            .await
        else {
            return Ok(None);
        };
        // Queue reasons do not depend on Original callbacks. Projecting them
        // separately would wait for registry custody again.
        reduced.apply_native_availability(projection);
        Ok(Some(reduced))
    }

    // The submission guard excludes competing user/queued input and managed restart.
    // The caller pins the ready receiving client and checks its epoch again after this fold.
    async fn structured_retry_allowed(
        &self,
        id: &str,
        expected: &str,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> bool {
        let Ok(state) = self.native_state() else {
            return false;
        };
        if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
            return false;
        }
        let Ok((folded, observation)) = self.fold_control_observation(id).await else {
            return false;
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
        let Some((native, _)) = self
            .requalify_native_control_observation(id, observation, Some(deadline))
            .await
        else {
            return false;
        };
        if native.ready_owner() != Some(owner) {
            return false;
        }
        let Ok(folded) = self.complete_control_state(id, folded, native).await else {
            return false;
        };
        let Some(mut row) = self
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .cloned()
        else {
            return false;
        };
        let expected = expected.to_owned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            use crate::session::SessionStore;
            let store = crate::server::session_store::NativeSessionStore::open(
                state,
                &row.source_profile,
                None,
            )?;
            row.reconcile_from_store(&store)?;
            Ok(row.is_structured()
                && crate::session::projection::current_recovery(
                    &row,
                    store.storage(),
                    Some(&folded),
                    native,
                    true,
                )?
                .is_some_and(|recovery| {
                    recovery.actions.retry_operation
                        && recovery.observe_expected.as_deref() == Some(expected.as_str())
                }))
        })
        .await
        .is_ok_and(|allowed| allowed.unwrap_or(false))
    }

    async fn fold_control_observation(
        &self,
        id: &str,
    ) -> anyhow::Result<(crate::acp::state::AcpState, NativeControlObservation)> {
        let reduced = self.fold_control_history(id).await?;
        let observation = self
            .native_control_observation(id, reduced.native_availability, reduced.native_control_seq)
            .await;
        Ok((reduced, observation))
    }

    pub(crate) async fn fold_control_history(
        &self,
        id: &str,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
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
        let (mut fold, replay_boundary, read_ok) = tokio::task::spawn_blocking(move || {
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
        .await?;
        anyhow::ensure!(read_ok, "session control state could not be read");
        self.confirm_replayed_turn(id, &mut fold.state, replay_boundary)
            .await;
        let crate::acp::control_cache::ControlFold { state, .. } = *fold;
        Ok(state)
    }
    async fn project_control_state(
        &self,
        id: &str,
        reduced: crate::acp::state::AcpState,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        let projection = self
            .native_control_projection(id, reduced.native_availability, reduced.native_control_seq)
            .await;
        self.complete_control_state(id, reduced, projection).await
    }

    async fn complete_control_state(
        &self,
        id: &str,
        mut reduced: crate::acp::state::AcpState,
        projection: crate::acp::state::NativeAvailabilityProjection,
    ) -> anyhow::Result<crate::acp::state::AcpState> {
        reduced.apply_native_availability(projection);
        let frontier = reduced.last_seq;
        self.acp_control_cache
            .original_decisions(id, frontier)
            .await?
            .apply(&mut reduced);
        Ok(reduced)
    }

    async fn try_native_control_projection(
        &self,
        id: &str,
        historical: Option<(u64, crate::acp::state::NativeEventSubject)>,
        control_seq: u64,
    ) -> Option<crate::acp::state::NativeAvailabilityProjection> {
        let observation = self
            .native_control_observation(id, historical, control_seq)
            .await;
        (observation.wait.is_none() && observation.projection.context().is_some())
            .then_some(observation.projection)
    }

    /// Sample outside publication/instance exclusion: Native observation may wait on its fence.
    pub(crate) async fn recovery_snapshots(
        &self,
        mutations: bool,
    ) -> anyhow::Result<HashMap<String, RecoverySnapshot>> {
        let (native, terminal): (Vec<_>, Vec<_>) = self
            .instances
            .read()
            .await
            .iter()
            .cloned()
            .partition(Instance::is_structured);
        let deadline = tokio::time::Instant::now() + RECOVERY_PUBLICATION_BUDGET;
        let (native, terminal) = tokio::join!(
            self.native_recovery_snapshots(native, mutations, deadline),
            self.terminal_recovery_snapshots(&terminal, mutations, deadline),
        );
        let mut snapshots = native?;
        snapshots.extend(terminal?);
        Ok(snapshots)
    }

    async fn native_recovery_snapshots(
        &self,
        mut rows: Vec<Instance>,
        mutations: bool,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<HashMap<String, RecoverySnapshot>> {
        use futures_util::StreamExt as _;
        let mut snapshots = HashMap::with_capacity(rows.len());
        if !rows.is_empty() {
            let start = self
                .native_recovery_start
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                % rows.len();
            rows.rotate_left(start);
        }
        // Retain a diagnostic from a completed fold even if live qualification
        // or the blocking probe runs past this publication's budget.
        let diagnostics = std::sync::Mutex::new(HashMap::new());
        let observations = futures_util::stream::iter(rows.into_iter().map(|row| {
            let diagnostics = &diagnostics;
            async move {
                let mut folded = self.fold_control_history(&row.id).await.ok();
                if let Some(state) = folded
                    .as_ref()
                    .filter(|state| state.operation_diagnostic.is_some())
                {
                    let recovery = Self::unqualified_recovery(&row, Some(state));
                    diagnostics
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            row.id.clone(),
                            RecoverySnapshot {
                                row: row.clone(),
                                recovery,
                                context_resume_available: false,
                                native_probe_pending: true,
                            },
                        );
                }
                let native = if let Some(state) = folded.as_mut() {
                    let observation = self
                        .native_control_observation(
                            &row.id,
                            state.native_availability,
                            state.native_control_seq,
                        )
                        .await;
                    let qualified = self
                        .requalify_native_control_observation(&row.id, observation, Some(deadline))
                        .await;
                    match self
                        .acp_control_cache
                        .try_original_decisions(&row.id, state.last_seq)
                        .await
                    {
                        Ok(original) => original.apply(state),
                        Err(_) => state.turn_active = true,
                    }
                    qualified.map(|(native, _)| native)
                } else {
                    None
                };
                let Some(native) = native else {
                    return Ok(RecoverySnapshot {
                        recovery: Self::unqualified_recovery(&row, folded.as_ref()),
                        row,
                        context_resume_available: false,
                        native_probe_pending: true,
                    });
                };
                let context_resume_available = native.ready
                    && row.acp_load_session_capable == Some(true)
                    && row.require_resolved_acp_selection().is_ok()
                    && row.selected_acp_target().is_ok();
                let (mut snapshot, _) = Self::probe_recovery(
                    Arc::clone(&self.recovery_probes),
                    row,
                    folded,
                    native,
                    mutations,
                )
                .await?;
                snapshot.context_resume_available = context_resume_available;
                Ok::<_, anyhow::Error>(snapshot)
            }
        }))
        .buffer_unordered(RECOVERY_PROBE_CONCURRENCY);
        tokio::pin!(observations);
        while let Ok(Some(snapshot)) = tokio::time::timeout_at(deadline, observations.next()).await
        {
            let snapshot = snapshot?;
            snapshots.insert(snapshot.row.id.clone(), snapshot);
        }
        for (id, diagnostic) in diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
        {
            snapshots.entry(id).or_insert(diagnostic);
        }
        Ok(snapshots)
    }

    async fn terminal_recovery_snapshots(
        &self,
        rows: &[Instance],
        mutations: bool,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<HashMap<String, RecoverySnapshot>> {
        use futures_util::StreamExt as _;
        let Ok(mut sweep) = tokio::time::timeout_at(deadline, self.terminal_recovery.lock()).await
        else {
            return Ok(HashMap::new());
        };
        let row_ids: HashSet<_> = rows.iter().map(|row| row.id.as_str()).collect();
        sweep.samples.retain(|id, _| row_ids.contains(id.as_str()));
        // A completion can wake this pass. Continue the sweep without refreshing expired
        // samples for unchanged rows, or a long sweep could keep waking itself indefinitely.
        let continuing = !sweep.probes.is_empty();
        let start = sweep.next;
        let mut pending = rows
            .iter()
            .enumerate()
            .cycle()
            .skip(start % rows.len().max(1))
            .take(rows.len());
        loop {
            // Reserve a shared probe slot for Native observations and direct reads.
            while sweep.probes.len() < RECOVERY_PROBE_CONCURRENCY - 1
                && tokio::time::Instant::now() < deadline
            {
                let Some((index, row)) = pending.next() else {
                    break;
                };
                if sweep.in_flight.contains(&row.id)
                    || sweep.samples.get(&row.id).is_some_and(|sample| {
                        (continuing || sample.is_fresh()) && sample.matches_row(row, mutations)
                    })
                {
                    continue;
                }

                sweep.next = index + 1;
                sweep.in_flight.insert(row.id.clone());
                let id = row.id.clone();
                let row = row.clone();
                let permits = Arc::clone(&self.recovery_probes);
                let state = self.native_state.get().cloned();
                let (ready, result) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let sample =
                        Self::probe_recovery(permits, row, None, Default::default(), mutations)
                            .await
                            .map(|(snapshot, completed_at)| TerminalRecoverySample {
                                snapshot,
                                mutations,
                                completed_at,
                            });
                    let successful = sample.is_ok();
                    // Make the result available before waking a publication. The task runs
                    // independently of the sweep, including after its collector times out.
                    if ready.send(sample).is_ok()
                        && successful
                        && tokio::time::Instant::now() >= deadline
                    {
                        if let Some(state) = state.and_then(|state| state.upgrade()) {
                            state.runtime.request_publish();
                        }
                    }
                });
                sweep.probes.push(Box::pin(async move {
                    let sample = result
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|sample| sample);
                    (id, sample)
                }));
            }

            // Dropping `next()` at the deadline leaves the probe itself in the sweep.
            let Ok(Some((id, sample))) =
                tokio::time::timeout_at(deadline, sweep.probes.next()).await
            else {
                break;
            };
            sweep.in_flight.remove(&id);
            if row_ids.contains(id.as_str()) {
                sweep.samples.insert(id, sample?);
            }
        }
        if continuing
            && sweep.probes.is_empty()
            && rows.iter().any(|row| {
                sweep
                    .samples
                    .get(&row.id)
                    .is_some_and(|sample| sample.matches_row(row, mutations) && !sample.is_fresh())
            })
        {
            if let Some(state) = self.native_state.get().and_then(std::sync::Weak::upgrade) {
                state.runtime.request_publish();
            }
        }
        Ok(rows
            .iter()
            .filter_map(|row| {
                let sample = sweep.samples.get(&row.id)?;
                (sample.is_fresh() && sample.matches_row(row, mutations))
                    .then(|| (row.id.clone(), sample.snapshot.clone()))
            })
            .collect())
    }

    pub(crate) async fn recovery_projection(
        &self,
        row: &Instance,
        folded: Option<crate::acp::state::AcpState>,
        native: crate::acp::state::NativeAvailabilityProjection,
        mutations: bool,
    ) -> anyhow::Result<Option<crate::session::SessionRecovery>> {
        Self::probe_recovery(
            Arc::clone(&self.recovery_probes),
            row.clone(),
            folded,
            native,
            mutations,
        )
        .await
        .map(|(snapshot, _)| snapshot.recovery)
    }

    async fn probe_recovery(
        permits: Arc<tokio::sync::Semaphore>,
        row: Instance,
        folded: Option<crate::acp::state::AcpState>,
        native: crate::acp::state::NativeAvailabilityProjection,
        mutations: bool,
    ) -> anyhow::Result<(RecoverySnapshot, tokio::time::Instant)> {
        let permit = permits.acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            // A timed-out caller must not free a slot while the probe still runs.
            let _permit = permit;
            let observed =
                crate::session::Storage::open_reference(&row.source_profile).and_then(|storage| {
                    crate::session::projection::current_recovery(
                        &row,
                        &storage,
                        folded.as_ref(),
                        native,
                        mutations,
                    )
                });
            let recovery =
                observed.unwrap_or_else(|_| Self::unqualified_recovery(&row, folded.as_ref()));
            Ok((
                RecoverySnapshot {
                    row,
                    recovery,
                    context_resume_available: false,
                    native_probe_pending: false,
                },
                tokio::time::Instant::now(),
            ))
        })
        .await?
    }

    fn unqualified_recovery(
        row: &Instance,
        folded: Option<&crate::acp::state::AcpState>,
    ) -> Option<crate::session::SessionRecovery> {
        crate::session::project_recovery(
            row,
            crate::session::projection::RecoveryObservation {
                managed_resume_cause: None,
                operation_failed: folded.is_some_and(|state| state.operation_diagnostic.is_some()),
                diagnostic: folded.and_then(|state| {
                    state
                        .operation_diagnostic
                        .as_deref()
                        .or(state.startup_diagnostic.as_deref())
                }),
                evidence: folded.and_then(|state| state.operation_error),
                runtime: crate::session::RuntimeEvidence::Unknown,
                work_in_progress: folded.is_none_or(|state| state.turn_active),
                output_uncertain: folded.is_some_and(|state| state.operation_output_uncertain),
                owned_input: false,
                owned_runtime: false,
                same_qualified: false,
                replacement_qualified: false,
                channel_unavailable: false,
            },
            String::new(),
            false,
        )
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
        let prompt_wake_eligible = self
            .known_prompt_wake_eligibility(id, identity.as_ref(), current.is_none())
            .await;
        let cache = Arc::clone(&self.acp_control_cache);
        let sid = id.to_owned();
        let captured_identity = identity.clone();
        let captured_current = current.clone();
        let supervisor = Arc::clone(&self.acp_supervisor);
        let result = tokio::task::spawn_blocking(move || {
            cache.native_projection(
                &sid,
                historical,
                control_seq,
                captured_identity,
                captured_current,
                crate::acp::control_cache::PromptWakeEvidence {
                    known: prompt_wake_eligible,
                    constructing: Some(&|row, attempt| {
                        supervisor.pending_queue_start_phase(row, attempt)
                            == Some(crate::acp::runner_lifecycle::WorkerPhase::Resuming)
                    }),
                },
            )
        })
        .await;
        let (projection, establishment_revision, wait) = match result {
            Ok(Ok((projection, expected))) => (projection, expected, None),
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
        observation: NativeControlObservation,
    ) -> (
        crate::acp::state::NativeAvailabilityProjection,
        Option<crate::acp::establishment::EstablishmentRevision>,
    ) {
        self.requalify_native_control_observation(id, observation, None)
            .await
            .unwrap_or_default()
    }

    async fn requalify_native_control_observation(
        &self,
        id: &str,
        mut observation: NativeControlObservation,
        deadline: Option<tokio::time::Instant>,
    ) -> Option<(
        crate::acp::state::NativeAvailabilityProjection,
        Option<crate::acp::establishment::EstablishmentRevision>,
    )> {
        let mut context = observation.wait.as_ref().map(|wait| wait.context);
        while let Some(wait) = observation.wait.take() {
            let settled = match deadline {
                Some(deadline) => wait.settle_before(deadline).await,
                None => wait.settle().await,
            };
            if !settled {
                return None;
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
                return None;
            }
            observation.projection = next.projection;
            observation.establishment_revision = next.establishment_revision;
            observation.wait = next.wait;
            context = next_context;
        }
        Some((observation.projection, observation.establishment_revision))
    }

    /// Existing WorkerDown/startup prompt-intent admission, not native health.
    /// The qualified projection separately rejects unreadable/refused owners.
    async fn known_prompt_wake_eligibility(
        &self,
        id: &str,
        identity: Option<&(String, crate::time::Timestamp, u64)>,
        no_current_actor: bool,
    ) -> bool {
        let Some((profile, created_at, generation)) = identity else {
            return false;
        };
        let known = {
            let instances = self.instances.read().await;
            let Some(row) = instances.iter().find(|row| {
                row.id == id
                    && row.is_structured()
                    && row.archived_at.is_none()
                    && row.trashed_at.is_none()
                    && row.source_profile == *profile
                    && row.created_at == *created_at
                    && row.lifecycle_generation == *generation
            }) else {
                return false;
            };
            if self.creation_queue_start(row, None) {
                return true;
            }
            no_current_actor
                && (row.require_resolved_acp_selection().is_ok()
                    || self.admitted_queue_start(row, None))
        };
        known
            && matches!(
                self.acp_supervisor.worker_state(id).await,
                crate::daemon::AcpWorkerState::Absent | crate::daemon::AcpWorkerState::Resuming
            )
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

    /// The sidebar status projected at `seq`, for a frame published while the
    /// control cache was cold or behind, so no status rode with it.
    ///
    /// A frame at the fold's last seq answers from the fold. A frame ahead of it
    /// folds only the events through its seq. A cold session hydrates the raw
    /// fold first. A frame behind the fold is projected at its own seq from the
    /// log to preserve transitions such as running to idle.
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
            let (mut state, since, rows) = if behind {
                if let Some(resumed) =
                    crate::acp::control_cache::checkpoint_through(&store, &sid, seq)
                {
                    resumed
                } else {
                    let rows = store.replay_through(&sid, 0, seq)?;
                    if rows.is_empty() {
                        return anyhow::Ok(None);
                    }
                    (
                        AcpState::new(AcpSessionId(sid.clone()), AgentName(String::new()), None),
                        0,
                        rows,
                    )
                }
            } else {
                (fold, since, store.replay_through(&sid, since, seq)?)
            };
            let folded = rows.len();
            for stored in rows {
                state.apply_scoped_event(stored.seq, &stored.event, &stored.metadata)?;
            }
            tracing::debug!(
                target: "acp.sidebar_projection",
                session = %sid,
                since,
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
        _ = self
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
        // A maintenance tick may schedule a drain after shutdown has closed admissions.
        if self.work.shutdown.is_cancelled() {
            return false;
        }
        if self.flush_prompt_outcome(id).await.is_err() {
            return false;
        }

        let (caller, mut queue) = {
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
            if has_unconfirmed_queued_prompt(inst)
                || inst.pending_initial_turn.as_ref().is_some_and(|turn| {
                    initial_reset_is_held(inst, &turn.key())
                        || (turn.is_creation_prompt() && self.turn_is_deliverable(id, turn))
                })
            {
                return false;
            }
            let mut queue = inst.queued_prompts.clone();
            queue.sort_by_key(|e| e.seq);
            if queue.is_empty() {
                return false;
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
        let mut first = 0;
        let (sub, combined, attachments) = loop {
            let (batch, combined) = queue_drain_batch(&queue[first..], &classified.execution);
            let batch_len = batch.len();
            if batch_len == 0 {
                return false;
            }
            let store = Arc::clone(&self.acp_event_store);
            let session_id = id.to_string();
            let Ok((rows, loaded)) = tokio::task::spawn_blocking(move || {
                let loaded = (|| {
                    let mut attachments = Vec::new();
                    let mut ready = 0;
                    for row in &queue[first..first + batch_len] {
                        match store.load_pending_attachments_for_refs(
                            &session_id,
                            &row.id,
                            &row.attachments,
                        ) {
                            Ok(blobs) => attachments.extend(blobs),
                            Err(rusqlite::Error::QueryReturnedNoRows) => break,
                            Err(error) => return Err(error),
                        }
                        ready += 1;
                    }
                    Ok((ready, attachments))
                })();
                (queue, loaded)
            })
            .await
            else {
                return false;
            };
            queue = rows;
            let (ready, attachments) = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::warn!(target: "acp.queue", session = %id, %error, "queued attachments could not be read");
                    return false;
                }
            };
            if ready != 0 {
                let sub = &queue[first..first + ready];
                let combined = if ready == batch_len {
                    combined
                } else {
                    combine_queued_text(sub)
                };
                break (sub, combined, attachments);
            }
            let row = &queue[first];
            if !self
                .reject_queued_rows(
                    id,
                    vec![row.id.clone()],
                    QUEUED_ATTACHMENTS_EXPIRED,
                    row.text.clone(),
                    &[],
                )
                .await
            {
                return false;
            }
            first += 1;
        };
        if classified.execution.is_clear_command(&combined) && control.has_active_background_agent()
        {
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
        // An attachment-only batch has empty combined text but real blobs.
        if combined.trim().is_empty() && attachments.is_empty() {
            tracing::warn!(
                target: "acp.queue",
                session = %id,
                rows = sent_ids.len(),
                "queued prompts have neither text nor attachment bytes (buffered bytes expired?); \
                 retiring them so the queue behind them can drain"
            );
            _ = self.clear_prompt_ids(id, &sent_ids).await;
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
            if let Some(reason) = e.mode_refusal() {
                // A retry cannot succeed. Retire the rows only once the rejection is stored, so
                // the prompt text survives a failed write and the next drain retries.
                tracing::warn!(target: "acp.queue", session = %id, "queued prompts refused: {reason}");
                self.reject_queued_rows(id, sent_ids, MODE_NOT_APPLIED, combined, &attachments)
                    .await;
                return false;
            }
            if !matches!(e, SendTurnError::AgentChanged) {
                tracing::warn!(target: "acp.queue", session = %id, "queue drain delivery failed: {e}");
            }
            return false;
        }
        tracing::info!(
            target: "acp.queue",
            session = %id,
            rows = sent_ids.len(),
            "queued prompts delivered"
        );
        true
    }

    async fn reject_queued_rows(
        self: &Arc<Self>,
        id: &str,
        ids: Vec<String>,
        reason: &str,
        text: String,
        attachments: &[crate::acp::event_store::AttachmentBlob],
    ) -> bool {
        if !self
            .acp_supervisor
            .publish_prompt_rejected(id, reason, text, attachments)
        {
            return false;
        }
        match self.clear_prompt_ids(id, &ids).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(target: "acp.queue", session = %id, "refused queue rows not retired: {error:?}");
                self.pending_prompt_outcomes
                    .lock()
                    .expect("pending prompt outcomes mutex poisoned")
                    .insert(
                        id.to_string(),
                        PendingPromptOutcome::Ordinary {
                            ids: ids.into(),
                            receipt: Some(PromptReceipt::Cleared),
                        },
                    );
                false
            }
        }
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
                && row.is_idle_dormant()
                && row.ensure_startable().is_ok()
                && row.require_resolved_acp_selection().is_ok()
        }) {
            return;
        }
        if self.host_launch_refusal(id).await.is_some() {
            return;
        }
        let Ok((reduced, observation)) = self.fold_control_observation(id).await else {
            return;
        };
        let Some((projection, _)) = self
            .requalify_native_control_observation(id, observation, None)
            .await
        else {
            return;
        };
        // Missing or refused Native custody cannot authorize an automatic wake.
        if !projection.prompt_wake_eligible {
            return;
        }
        let Ok(control) = self.complete_control_state(id, reduced, projection).await else {
            return;
        };
        if !control.accepts_dormant_queue_wake() {
            return;
        }
        self.mutate_instance_persisted(id, |inst| {
            if inst.is_idle_dormant()
                && inst.ensure_startable().is_ok()
                && inst.require_resolved_acp_selection().is_ok()
                && SandboxRefusal::for_launch(inst.is_sandboxed()).is_none()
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
            _ = tap.send(id.to_string());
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

    fn require_prompt_selection(
        row: &Instance,
    ) -> Result<(), crate::acp::establishment::EstablishmentRefusal> {
        // A Ready creation authorizes launch admission, not prompt delivery.
        if row.has_unresolved_acp_establishment() {
            return Err(crate::acp::establishment::EstablishmentRefusal::Unresolved);
        }
        row.require_resolved_acp_selection()
    }

    fn pending_creation(row: &Instance) -> bool {
        use crate::acp::establishment::{AcpEstablishment, EstablishmentOrigin};
        matches!(&row.acp_establishment, Some(AcpEstablishment::Pending { attempt, .. })
            if matches!(attempt.origin, EstablishmentOrigin::Creation { .. }))
    }

    /// A creation may hold prompts before startup owns a producer. Once bound,
    /// only the exact admitted producer may hold prompts for the pending attempt.
    fn creation_queue_start(
        &self,
        row: &Instance,
        storage: Option<&crate::session::Storage>,
    ) -> bool {
        use crate::acp::establishment::{
            AcpEstablishment, CreationStage, EstablishmentDispatch, EstablishmentOrigin,
        };
        let Some(AcpEstablishment::Pending { attempt, dispatch }) = &row.acp_establishment else {
            return false;
        };
        let EstablishmentOrigin::Creation { stage } = attempt.origin else {
            return false;
        };
        if !row.is_structured()
            || row.ensure_startable().is_err()
            || row.terminal_handoff.is_some()
            || prompt_requires_wake(row)
            || attempt.generation != row.lifecycle_generation
            || !storage.is_none_or(|storage| attempt.matches_pending(row, storage).unwrap_or(false))
        {
            return false;
        }
        if attempt.producer.is_some() {
            return dispatch.is_some()
                && stage == CreationStage::Admitted
                && row.launch_is_finalized()
                && self.matches_admitted_queue_start(row, attempt);
        }
        *dispatch == Some(EstablishmentDispatch::Unissued)
            && match stage {
                CreationStage::Preparing | CreationStage::PreparingAdmitted => {
                    !row.launch_is_finalized()
                }
                CreationStage::Ready => {
                    row.launch_is_finalized() && row.status == crate::session::Status::Starting
                }
                CreationStage::Admitted => {
                    row.status == crate::session::Status::Starting
                        && row.launch_is_finalized()
                        && self
                            .acp_supervisor
                            .current_lease(&row.id)
                            .is_some_and(|lease| !lease.cancellation().is_cancelled())
                        && self.acp_supervisor.running_lease(&row.id).is_none()
                }
            }
    }

    /// A matching in-flight non-creation start may take queue entries, not deliver them.
    fn admitted_queue_start(
        &self,
        row: &Instance,
        storage: Option<&crate::session::Storage>,
    ) -> bool {
        use crate::acp::establishment::{AcpEstablishment, EstablishmentOrigin};
        let Some(AcpEstablishment::Pending {
            attempt,
            dispatch: Some(_),
        }) = &row.acp_establishment
        else {
            return false;
        };
        if matches!(attempt.origin, EstablishmentOrigin::Creation { .. }) {
            return false;
        }
        self.matches_admitted_queue_start(row, attempt)
            && storage.is_none_or(|storage| attempt.matches_pending(row, storage).unwrap_or(false))
    }

    pub(crate) fn explain_acp_restart_refusal(
        &self,
        row: &Instance,
        refusal: crate::acp::establishment::EstablishmentRefusal,
    ) -> crate::acp::establishment::EstablishmentRefusal {
        use crate::acp::establishment::EstablishmentRefusal;
        if refusal == EstablishmentRefusal::Unresolved
            && row
                .pending_acp_first_start()
                .is_some_and(|attempt| self.matches_admitted_queue_start(row, attempt))
        {
            return EstablishmentRefusal::FirstStartInProgress;
        }
        refusal
    }

    fn matches_admitted_queue_start(
        &self,
        row: &Instance,
        attempt: &crate::acp::establishment::EstablishmentAttempt,
    ) -> bool {
        self.acp_supervisor
            .pending_queue_start_phase(row, attempt)
            .is_some()
    }

    fn can_queue_for_selection(&self, row: &Instance, storage: &crate::session::Storage) -> bool {
        if row
            .acp_establishment
            .as_ref()
            .is_some_and(crate::acp::establishment::AcpEstablishment::unresolved)
        {
            return self.creation_queue_start(row, Some(storage))
                || self.admitted_queue_start(row, Some(storage));
        }
        row.require_resolved_acp_selection().is_ok()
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
        let control = match self.fold_control_state(id).await {
            Ok(control) => control,
            Err(error) => return self.queue_dispatch_without_control(id, error).await,
        };
        if let Some(unavailability) = control.connection_unavailable {
            return Ok(crate::acp::dispatch::PromptDispatch::Unavailable { unavailability });
        }
        let worker = self.acp_supervisor.worker_state(id).await;
        let running = matches!(
            worker,
            crate::daemon::AcpWorkerState::Resuming | crate::daemon::AcpWorkerState::Running
        );
        if !idle_dormant {
            let creation = self
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id && self.creation_queue_start(row, None))
                .map(|row| row.queued_prompts.is_empty() && row.pending_initial_turn.is_none());
            if let Some(first_prompt) = creation {
                // Keep the existing host-only fast path once the actor can accept it.
                // Before then, or once the first prompt is held, queue in arrival order.
                let can_hold_first = first_prompt
                    && !control.turn_active
                    && self
                        .acp_supervisor
                        .current_native_availability(id)
                        .await
                        .is_some_and(|actor| {
                            actor.client.initial_prompt_intent_available()
                                && actor.client.initial_prompt_identity().is_none()
                        });
                if !can_hold_first {
                    return Ok(crate::acp::dispatch::PromptDispatch::Queued {
                        reason: crate::acp::dispatch::QueueReason::WorkerDown,
                    });
                }
            }
        }
        if running
            && !idle_dormant
            && self
                .instances
                .read()
                .await
                .iter()
                .any(|row| row.id == id && self.admitted_queue_start(row, None))
        {
            return Ok(crate::acp::dispatch::PromptDispatch::Queued {
                reason: crate::acp::dispatch::QueueReason::WorkerDown,
            });
        }
        if no_revive && !running {
            return Ok(crate::acp::dispatch::PromptDispatch::Queued {
                reason: crate::acp::dispatch::QueueReason::WorkerDown,
            });
        }
        // Settled here, under the guard, rather than probed by each handler before it
        // claims one.
        let rate_limit_parked = if running || idle_dormant {
            false
        } else {
            match self.is_rate_limit_parked(id).await {
                Ok(parked) => parked,
                Err(error) => return self.queue_dispatch_without_control(id, error).await,
            }
        };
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

    async fn queue_dispatch_without_control(
        &self,
        id: &str,
        error: anyhow::Error,
    ) -> anyhow::Result<crate::acp::dispatch::PromptDispatch> {
        self.prompt_queue_without_control(id, self.prompt_container(id).await)
            .await
            .ok_or(error)
    }

    /// Missing-container evidence can authorize queueing, not a wake or native input.
    async fn prompt_queue_without_control(
        &self,
        id: &str,
        container: Option<String>,
    ) -> Option<crate::acp::dispatch::PromptDispatch> {
        use crate::acp::dispatch::{PromptDispatch, QueueReason};
        use crate::daemon::AcpWorkerState;

        let container = container?;
        if self.acp_supervisor.worker_state(id).await != AcpWorkerState::Absent
            || crate::acp::supervisor::container_remains(&container).await != Some(false)
        {
            return None;
        }
        let observation = self.native_control_observation(id, None, 0).await;
        let has_actor = observation.current.is_some();
        let (projection, unresolved_selection) = self
            .settle_native_control_observation(id, observation)
            .await;
        if let Some(unavailability) = projection.unavailable {
            return Some(PromptDispatch::Unavailable { unavailability });
        }
        (!has_actor
            && projection.context().is_some()
            && unresolved_selection.is_none()
            && self.prompt_container(id).await.as_deref() == Some(container.as_str())
            && self.acp_supervisor.worker_state(id).await == AcpWorkerState::Absent)
            .then_some(PromptDispatch::Queued {
                reason: QueueReason::WorkerDown,
            })
    }

    async fn prompt_container(&self, id: &str) -> Option<String> {
        self.instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| crate::acp::supervisor::enabled_container(i.sandbox_info.as_ref()))
    }

    /// `None` when the hold cannot be confirmed or ruled out.
    pub(crate) async fn waits_on_missing_container(&self, id: &str) -> Option<bool> {
        self.probe_missing_container(id, true).await
    }

    pub(crate) async fn try_waits_on_missing_container(&self, id: &str) -> Option<bool> {
        self.probe_missing_container(id, false).await
    }

    async fn probe_missing_container(&self, id: &str, wait: bool) -> Option<bool> {
        let Some(container) = self.prompt_container(id).await else {
            return Some(false);
        };
        let logged = if wait {
            crate::server::acp_reconciler::query_flushed(
                &self.acp_supervisor,
                &self.acp_event_store,
                id,
                "missing container",
                |store, id| store.logged_missing_container(id),
            )
            .await
            .flatten()
        } else {
            crate::server::acp_reconciler::try_query_flushed(
                self.native_state().ok()?.as_ref(),
                id,
                "missing container",
                |store, id| store.logged_missing_container(id),
            )
            .await?
        };
        if logged == Some(false) {
            return Some(false);
        }
        match crate::acp::supervisor::container_remains(&container).await {
            Some(false) => Some(true),
            Some(true) if logged == Some(true) => Some(false),
            _ => None,
        }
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
            _ = released.await;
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
    #[cfg(test)]
    pub(crate) fn arm_receipt_save_gate(&self) -> tokio::sync::oneshot::Sender<()> {
        let (release, released) = tokio::sync::oneshot::channel();
        *self.receipt_save_gate.lock().unwrap() = Some(released);
        release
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
}

const TERMINAL_INITIAL_TURN_READY_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a held first prompt waits before the pane is read again.
const HELD_TURN_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// What one attempt to type a terminal initial prompt came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnAttempt {
    /// Typed, failed with its error recorded, or no longer this drain's to type.
    Finished,
    /// The launch was replaced during a failed wait.
    Replaced,
    /// Another operation owns the row, or changed it during the wait.
    Deferred,
    /// The agent is ready but reads as busy or failed.
    Held,
}

struct HeldTerminalTurn {
    launch_started_at: Option<std::time::SystemTime>,
    turn_key: String,
    deadline: std::time::Instant,
}

/// The deadline in `hold`, when it is for this launch and turn.
fn held_deadline(
    hold: &Option<HeldTerminalTurn>,
    instance: &Instance,
    turn_key: &str,
) -> Option<std::time::Instant> {
    // Session identity capture advances the generation without relaunching the agent.
    hold.as_ref()
        .filter(|held| {
            held.launch_started_at == instance.capture_started_at && held.turn_key == turn_key
        })
        .map(|held| held.deadline)
}

/// Refuses a held first prompt once its deadline has passed.
fn ensure_hold_open(
    deadline: Option<std::time::Instant>,
    budget: std::time::Duration,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        deadline.is_none_or(|deadline| std::time::Instant::now() < deadline),
        "The agent was not free to take the prompt for over {} seconds, so it was not typed. The \
         agent may be busy or showing an error. Check the session's terminal, then send the \
         prompt yourself.",
        budget.as_secs()
    );
    Ok(())
}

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
    /// The rule-backed input box could not be read.
    InputLineUnreadable,
    /// The agent drew a dialog of its own over the input box; the declaration's
    /// `blocked_markers` name it.
    DeclaredBlock,
    /// An owned Session's visible rows could not be read, so no dialog check ran.
    PaneUnreadable,
}

/// Recovery enters only explicitly composed text. An unknown or occupied input
/// box cannot prove that Enter would not submit an earlier draft.
pub(crate) fn terminal_retry_has_clear_input(
    row: &Instance,
    session: &crate::tmux::Session,
    pane: &str,
) -> anyhow::Result<bool> {
    let capture = session.try_capture_pane_in(pane, 0).map_err(|error| {
        if row.has_input_line_rule() {
            anyhow::Error::from(TerminalPromptBlocker::InputLineUnreadable)
        } else {
            error
        }
    })?;
    if row.input_line_of(&capture) != crate::tmux::InputLine::Empty {
        return Ok(false);
    }
    let blocked = row.blocked_markers();
    Ok(blocked.is_empty()
        || TerminalPromptBlocker::declared(&blocked, &crate::tmux::utils::strip_ansi(&capture))
            .is_none())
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
            Self::InputLineUnreadable => ApiErrorCode::InputLineUnreadable,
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
            Self::InputLineUnreadable => f.write_str(crate::tmux::InputLine::UNREADABLE_MESSAGE),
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
/// a ready marker, such as a stale one that has since scrolled away, is `false`. A marker
/// still leaves the status read to pass.
fn pane_accepts_automatic_input(
    instance: &Instance,
    tmux: &crate::tmux::Session,
    pane: &str,
) -> anyhow::Result<bool> {
    let capture = tmux.try_capture_pane_in(pane, 0);
    #[cfg(test)]
    let capture = if crate::tmux::test_helpers::screen_capture_fails(pane) {
        Err(anyhow::anyhow!("final pane capture failed in test"))
    } else {
        capture
    };
    let capture = capture.map_err(|error| {
        tracing::debug!(target: "tmux.command", %error, "first-prompt capture failed");
        if instance.has_input_line_rule() {
            TerminalPromptBlocker::InputLineUnreadable
        } else {
            TerminalPromptBlocker::PaneUnreadable
        }
    })?;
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
    let lowered = screen.to_lowercase();
    // Without a marker nothing says the box is drawn, so the caller's own wait stood in for it.
    let ready = markers.is_empty() || markers.iter().any(|marker| lowered.contains(marker));
    if ready {
        // A status rule or hook can show the agent parked on a question for a person: never
        // type into that. A markerless bundled fallback without a pane detector cannot rule out
        // a dialog either, so hold its prompt when no matching rule decides; a launch-only
        // plugin agent keeps the documented allowance. A detected busy or error screen is
        // affirmative evidence that the composer is not accepting input, whatever the agent.
        let read = if markers.is_empty() {
            instance.detect_pane_for_input(&instance.source_profile, tmux, (&capture, 0), pane)
        } else {
            instance.detect_marked_pane_for_input(tmux, &capture, pane)
        };
        match read {
            Some((Some(crate::session::Status::Waiting), _)) => {
                return Err(TerminalPromptBlocker::AgentWaiting.into());
            }
            Some((
                Some(status @ (crate::session::Status::Running | crate::session::Status::Error)),
                rule,
            )) => {
                tracing::debug!(
                    target: "tmux.command",
                    session = %instance.id,
                    ?status,
                    rule,
                    "initial prompt held"
                );
                return Ok(false);
            }
            Some((None, crate::session::PANE_UNREADABLE_RULE)) => {
                return Err(TerminalPromptBlocker::PaneUnreadable.into());
            }
            // No status and no marker: nothing says the agent is free.
            Some((None, _)) if markers.is_empty() => return Ok(false),
            None if markers.is_empty() => match crate::tmux::no_detector_verdict(
                &instance.source_profile,
                &instance.tool,
                &instance.detect_as,
                Some(&screen),
                instance.hook_observation(),
            ) {
                crate::tmux::NoDetectorVerdict::Waiting => {
                    return Err(TerminalPromptBlocker::AgentWaiting.into());
                }
                crate::tmux::NoDetectorVerdict::Undecided => {
                    return Err(TerminalPromptBlocker::OmpUnreadable.into());
                }
                crate::tmux::NoDetectorVerdict::NotYet => return Ok(false),
                _ => {}
            },
            _ => {}
        }
    }
    Ok(ready)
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
            crate::tmux::InputLineWait::InputUnreadable => {
                return Err(TerminalPromptBlocker::InputLineUnreadable.into())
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
                instance.hook_observation(),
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
        write!(out, "{byte:02x}").expect("formatting into a String is infallible");
    }
    out
}

fn prompt_requires_wake(row: &Instance) -> bool {
    row.is_structured() && (row.status == crate::session::Status::Stopped || row.is_idle_dormant())
}

/// Called under the canonical row's Native lifecycle fence. A running phase or a
/// socket path alone cannot exempt an unsandboxed worker from the launch policy.
fn has_deliverable_host_owner(
    row: &Instance,
    storage: &crate::session::Storage,
    current: Option<&mut crate::acp::state::CurrentNativeAvailability>,
    can_attach: bool,
    journal: &crate::acp::event_store::EventStore,
) -> anyhow::Result<bool> {
    use crate::process::worker_registry;
    if prompt_requires_wake(row)
        || row.ensure_startable().is_err()
        || !row.launch_is_finalized()
        || row.terminal_handoff.is_some()
        || worker_registry::stop_requested(&row.id)
    {
        return Ok(false);
    }
    if let Some(current) = current {
        if row.require_resolved_acp_selection().is_err() {
            return Ok(current.initial_prompt_attempt(row, storage)?.is_some());
        }
        let selected = current
            .scope
            .choice
            .as_ref()
            .is_some_and(|choice| choice.matches(row));
        return Ok(current.scope.context
            == crate::acp::state::NativeEventContext::capture(row, storage)?
            && current.refresh(&row.id, selected)?
            && current.ready
            && current.qualify_owner(&row.id)?);
    }
    if !can_attach || row.require_resolved_acp_selection().is_err() {
        return Ok(false);
    }
    let Some(registry) = worker_registry::try_registry_lock(&row.id)? else {
        return Ok(false);
    };
    if registry.stop()?.is_some() {
        return Ok(false);
    }
    let Some(record) = registry.record()? else {
        return Ok(false);
    };
    drop(registry);
    if record.session_id != row.id
        || record.source_profile.as_deref() != Some(row.source_profile.as_str())
        || worker_registry::control_protocol_refusal(&record).is_some()
        || !worker_registry::is_record_live(&record)
        || !worker_registry::is_runner_current(&record)
    {
        return Ok(false);
    }
    let owner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record);
    // Qualify the stored route, not a new handshake. Actual reattachment still
    // needs the original producer and its exact incoming Native receipt.
    Ok(journal.certified_attach_store(row, storage, &owner).is_ok())
}

fn prompt_touch_rejection(
    row: &crate::session::Instance,
    generation: u64,
    title: &str,
    provider: Option<&str>,
    view: crate::session::View,
    no_revive: bool,
    creation_queue_start: bool,
) -> Option<PromptTouch> {
    if let Err(blocked) = row.ensure_startable() {
        return Some(PromptTouch::Blocked(blocked));
    }
    if row.lifecycle_generation != generation
        || row.title != title
        || row.agent_provider.as_deref() != provider
        || row.runtime != view
        || row.terminal_handoff.is_some()
        || (row.is_structured() && !row.launch_is_finalized() && !creation_queue_start)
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

    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_probe_completion_publishes_recovery_after_the_budget() {
        let home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("exited recovery", home.path().to_str().unwrap());
        row.source_profile = "test".into();
        row.status = crate::session::Status::Stopped;
        row.agent_pane.state = crate::session::PanePresence::Dead;
        let _storage = crate::session::Storage::new_unwatched("test").unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        let permits = state
            .session_service
            .recovery_probes
            .acquire_many(RECOVERY_PROBE_CONCURRENCY as u32)
            .await
            .unwrap();
        let initial = state.runtime.publish(&state).await.unwrap();
        assert!(initial.value.contents.sessions[0].recovery.is_none());

        // No mutation or direct runtime read follows the timeout. Releasing the
        // probe must wake the publisher before its unchanged-input safety tick.
        let mut snapshots = state.runtime.subscribe_snapshots();
        let publisher = tokio::spawn(super::super::runtime::publish_loop(state.clone()));
        drop(permits);
        let published = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            snapshots.changed().await.unwrap();
            snapshots.borrow().clone().unwrap()
        })
        .await;
        state.shutdown.cancel();
        publisher.await.unwrap();

        let published = published.expect("completed probe did not wake the publisher");
        let recovery = published.value.contents.sessions[0]
            .recovery
            .as_ref()
            .unwrap();
        assert_eq!(
            recovery.reason,
            crate::session::SessionRecoveryReason::RuntimeExited
        );
        assert!(recovery.actions.fresh);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_probe_timeout_keeps_the_failure_but_not_recovery_authority() {
        use crate::session::{RuntimeEvidence, SessionRecoveryReason, Status};

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "degraded-native-recovery",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let request = live.start_prompt("one explicit prompt").await;
                live.finish_prompt(&request, Some("provider_error")).await;
                super::super::acp_events::seed_owned_acp_status(&state, &id).await;
                assert!(state
                    .instances
                    .read()
                    .await
                    .iter()
                    .any(|row| row.id == id && row.status == Status::Error));

                let permits = state
                    .session_service
                    .recovery_probes
                    .acquire_many(RECOVERY_PROBE_CONCURRENCY as u32)
                    .await
                    .unwrap();
                let published = state.runtime.publish(&state).await.unwrap();
                let diagnostic = published
                    .value
                    .contents
                    .sessions
                    .iter()
                    .find(|row| row.id == id)
                    .and_then(|row| row.recovery.as_ref())
                    .unwrap();
                assert_eq!(diagnostic.reason, SessionRecoveryReason::OperationFailed);
                assert_eq!(diagnostic.diagnostic, "original request failed");
                assert_eq!(diagnostic.evidence.unwrap().reported_code, Some(-32603));
                assert_eq!(diagnostic.runtime, RuntimeEvidence::Unknown);
                assert!(diagnostic.expected.is_empty() && diagnostic.observe_expected.is_none());
                assert!(diagnostic.actions.attach);
                assert!(
                    !diagnostic.actions.stop
                        && !diagnostic.actions.retry_operation
                        && !diagnostic.actions.restart_same
                        && !diagnostic.actions.fresh
                );

                let mut snapshots = state.runtime.subscribe_snapshots();
                drop(permits);
                let publisher = tokio::spawn(super::super::runtime::publish_loop(state.clone()));
                let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        snapshots.changed().await.unwrap();
                        if snapshots.borrow().as_ref().is_some_and(|snapshot| {
                            snapshot.value.contents.sessions.iter().any(|row| {
                                row.id == id
                                    && row.recovery.as_ref().is_some_and(|recovery| {
                                        recovery.reason == SessionRecoveryReason::OperationFailed
                                            && recovery.runtime
                                                == RuntimeEvidence::AcpTransportReady
                                    })
                            })
                        }) {
                            break;
                        }
                    }
                })
                .await;
                publisher.abort();
                _ = publisher.await;
                observed.expect("normal publication resamples once probe capacity returns");
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| method.as_str() == "session/prompt")
                        .count(),
                    1,
                );
            })
        })
        .await;
    }

    fn save_agent_record(
        id: &str,
        agent: &str,
        live: bool,
    ) -> Option<std::os::unix::net::UnixListener> {
        let listener = crate::acp::supervisor::test_support::save_agent_record(id, agent, live);
        let mut record = crate::process::worker_registry::load_strict(id)
            .unwrap()
            .unwrap();
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        record.runner_identity = crate::process::process_birth_identity(record.pid).unwrap();
        crate::process::worker_registry::save(&record).unwrap();
        listener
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

    #[tokio::test]
    #[serial_test::serial]
    async fn early_initial_prompt_wraps_native_input_but_not_the_transcript() {
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                crate::session::config::update_config(|config| {
                    config.session.default_instructions = Some("Be terse.".into());
                })
                .unwrap();
                let project = scope.tempdir();
                let (pending, new_request) = tokio::sync::oneshot::channel();
                let (sent, native_prompt) = tokio::sync::oneshot::channel();
                let (mut pending, mut sent) = (Some(pending), Some(sent));
                let (config, native) = scope.native_peer(
                    project.path().to_path_buf(),
                    "claude",
                    "claude",
                    move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({
                                "protocolVersion": 1, "agentCapabilities": {}
                            }),
                            "session/new" => {
                                pending.take().unwrap().send(request["id"].clone()).unwrap();
                                return None;
                            }
                            "session/prompt" => {
                                sent.take().unwrap().send(request.clone()).unwrap();
                                serde_json::json!({"stopReason": "end_turn"})
                            }
                            method => panic!("unexpected Native method {method}"),
                        };
                        Some(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": result
                        }))
                    },
                );
                let client = scope.spawn(config, "early-instructions").await.unwrap();
                let new_id = tokio::time::timeout(Duration::from_secs(10), new_request)
                    .await
                    .unwrap()
                    .unwrap();
                let state = client.app_state();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let id = &client.id;
                let service = &state.session_service;
                let submission =
                    tokio::time::timeout(Duration::from_secs(10), service.prompt_submission(id))
                        .await
                        .expect("creator relinquishes submission while Native New is stalled");
                assert!(state.instances.read().await.iter().any(|row| {
                    row.id == *id
                        && row.launch_is_finalized()
                        && row.require_resolved_acp_selection().is_err()
                }));
                service
                    .send_turn(
                        &SessionCaller::User,
                        id,
                        SendTurnRequest {
                            resume_reservation: None,
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Explicit,
                            text: "first input",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            origin: crate::daemon::PromptOrigin::Dashboard,
                            origin_session: None,
                            no_revive: false,
                        },
                    )
                    .await
                    .unwrap_or_else(|error| panic!("first input was refused: {error}"));
                drop(submission);
                assert!(client.initial_prompt_identity().is_some());
                native
                    .send(serde_json::json!({
                        "jsonrpc": "2.0", "id": new_id, "result": {"sessionId": "early-native"}
                    }))
                    .await;
                let prompt = tokio::time::timeout(Duration::from_secs(10), native_prompt)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    prompt["params"]["prompt"][0]["text"],
                    "Be terse.\n\nfirst input"
                );
                assert!(state.acp_event_store.replay_from(id, 0).unwrap().iter().any(|stored| {
                    matches!(stored.event.as_ref(), crate::acp::Event::UserPromptSent { text, .. }
                        if text == "first input")
                }));
            })
        })
        .await;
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
            vec![row.clone()],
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
            .test_insert_worker_prompt_recording(&row)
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
            .unwrap_or_else(|error| panic!("{id} {text:?}: expected delivery: {error}"))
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
                "unconfirmed reset must not succeed"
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
        row.source_profile = "default".into();
        row.tool = tool.into();
        row.runtime = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
        row
    }

    /// What the stored log says about handing over the prompt of transcript row `row_id`.
    fn handoff_outcome(
        service: &SessionService,
        id: &str,
        row_id: &str,
    ) -> Option<crate::acp::state::PromptHandoffOutcome> {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        for stored in service.acp_event_store.replay_from(id, 0).unwrap() {
            model.apply_recorded_event(stored.seq, &stored.event, None, &stored.metadata);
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
        assert!(store.replay_from("switched", 0).unwrap().is_empty());
        assert_eq!(store.replay_from("kept", 0).unwrap().len(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_deferred_creation_keeps_first_and_second_prompts() {
        use crate::acp::dispatch::{PromptDispatch, QueueReason};
        use crate::acp::establishment::{AcpEstablishment, CreationStage, EstablishmentOrigin};

        crate::server::managed::with_managed_capacity(1000, 1, |scope| {
            Box::pin(async move {
                let project = scope.tempdir();
                let (occupant, _) = scope.native_peer(
                    project.path().to_path_buf(),
                    "codex",
                    "codex",
                    |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({"protocolVersion": 1, "agentCapabilities": {}}),
                            "session/new" => serde_json::json!({"sessionId": "occupied"}),
                            method => panic!("unexpected occupant request: {method}"),
                        };
                        Some(serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                    },
                );
                let occupant = scope.spawn(occupant, "occupies-capacity").await.unwrap();
                occupant.ready().await;
                let (config, native) = scope.native_peer(
                    project.path().to_path_buf(),
                    "codex",
                    "codex",
                    |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({"protocolVersion": 1, "agentCapabilities": {}}),
                            "session/new" => serde_json::json!({"sessionId": "deferred"}),
                            method => panic!("unexpected deferred creation request: {method}"),
                        };
                        Some(serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                    },
                );
                let (id, _) = scope.create_observed(config, "capacity-defers-creation").await;
                let state = scope.state.clone();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let service = &state.session_service;
                let submission = service.prompt_submission(&id).await;
                for text in ["first", "second"] {
                    assert!(matches!(
                        service.touch_and_wake_on_prompt(&id, false).await,
                        PromptTouch::Touched { resume_reservation: None, .. }
                    ));
                    assert_eq!(
                        service.prompt_dispatch_under_submission(&id, text, false, false).await.unwrap(),
                        PromptDispatch::Queued { reason: QueueReason::WorkerDown },
                    );
                    service.enqueue_prompt_durably(
                        &id, text.into(), text.into(), vec![], None, QueueSender::default(),
                        QueueAdmission::Dispatch,
                    ).await.unwrap().expect("durable queue entry");
                }
                let storage = crate::session::Storage::open_unwatched("test").unwrap();
                let row = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert!(row.launch_is_finalized());
                assert!(matches!(
                    row.acp_establishment,
                    Some(AcpEstablishment::Pending { attempt, .. })
                        if attempt.producer.is_none()
                            && matches!(attempt.origin, EstablishmentOrigin::Creation { stage: CreationStage::Ready })
                ));
                assert_eq!(
                    row.queued_prompts.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
                    ["first", "second"],
                );
                assert!(native.requests().is_empty());
                drop(submission);
                occupant.stop_session().await;
                crate::server::acp_reconciler::trigger_resume_background(
                    service,
                    &id,
                    crate::process::worker_registry::ResumeAuthority::Automatic,
                    crate::server::sandbox_login::LaunchOrigin::Unattended,
                    None,
                ).await.unwrap();
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    state.acp_supervisor.wait_until_ready(&id),
                ).await.unwrap().unwrap();
                assert_eq!(native.requests(), ["initialize", "session/new"]);
            })
        })
        .await;
    }

    async fn creation_prompt_queue_case(create_payload: bool) {
        use crate::acp::dispatch::{PromptDispatch, QueueReason};

        crate::server::managed::with_managed(move |scope| {
            Box::pin(async move {
                let project = scope.tempdir();
                let (new_seen, pending_new) = tokio::sync::oneshot::channel();
                let mut new_seen = Some(new_seen);
                let (prompt_seen, mut prompts) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(
                    project.path().to_path_buf(),
                    "codex",
                    "codex",
                    move |request| match request["method"].as_str()? {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"],
                            "result": {"protocolVersion": 1, "agentCapabilities": {}}
                        })),
                        "session/new" => {
                            new_seen.take().unwrap().send(request.clone()).unwrap();
                            None
                        }
                        "session/prompt" => {
                            let text = request["params"]["prompt"][0]["text"].as_str().unwrap();
                            prompt_seen.send(text.to_string()).unwrap();
                            Some(serde_json::json!({
                                "jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}
                            }))
                        }
                        method => panic!("unexpected creation request: {method}"),
                    },
                );
                let mut client = scope.spawn(config, "creation-first-prompt-queue").await.unwrap();
                let request = tokio::time::timeout(std::time::Duration::from_secs(10), pending_new)
                    .await.unwrap().unwrap();
                let id = client.id.clone();
                let id = id.as_str();
                let state = client.app_state();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let service = &state.session_service;
                let submission = service.prompt_submission(id).await;
                let storage = crate::session::Storage::open_unwatched("test").unwrap();
                let intent = if create_payload {
                    // Seed the durable payload an HTTP create would already have written.
                    let turn = crate::session::PendingInitialTurn {
                        text: "first".into(),
                        attachments: Vec::new(),
                        synthesized: false,
                        error: None,
                        error_code: None,
                        id: crate::session::PendingInitialTurn::fresh_id(),
                        origin: crate::daemon::PromptOrigin::Dashboard,
                        origin_session: None,
                    };
                    storage.update(|rows, _| {
                        rows.iter_mut().find(|row| row.id == id).unwrap().pending_initial_turn =
                            Some(turn.clone());
                        Ok(())
                    }).unwrap();
                    state.instances.write().await.iter_mut().find(|row| row.id == id)
                        .unwrap().pending_initial_turn = Some(turn);
                    None
                } else {
                    send_text(service, id, "first").await;
                    Some(client.initial_prompt_identity().expect("first prompt is held"))
                };
                assert!(matches!(
                    service.touch_and_wake_on_prompt(id, false).await,
                    PromptTouch::Touched { resume_reservation: None, .. }
                ));
                assert_eq!(
                    service.prompt_dispatch_under_submission(id, "second", false, false).await.unwrap(),
                    PromptDispatch::Queued { reason: QueueReason::WorkerDown },
                );
                service.enqueue_prompt_durably(
                    id, "second".into(), "second".into(), vec![], None, QueueSender::default(),
                    QueueAdmission::Dispatch,
                ).await.unwrap().expect("durable second prompt");
                service.clear_pending_turn_for_queued_dispatch(id).await;
                let row = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert_eq!(row.pending_initial_turn.as_ref().map(|turn| turn.text.as_str()),
                    create_payload.then_some("first"));
                assert!(matches!(row.queued_prompts.as_slice(), [second] if second.text == "second"));
                assert_eq!(client.initial_prompt_identity(), intent);
                assert_eq!(native.requests(), ["initialize", "session/new"]);
                drop(submission);
                native.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {"sessionId": "created"}
                })).await;
                client.ready().await;
                if create_payload {
                    service.drain_pending_initial_turn(id).await;
                }
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    assert_eq!(prompts.recv().await.as_deref(), Some("first"));
                    loop {
                        if matches!(client.next_event().await.unwrap(),
                            crate::acp::state::Event::Stopped { reason, .. } if reason == "prompt_complete")
                        {
                            break;
                        }
                    }
                    service.drain_queued_prompts_once(id).await;
                    assert_eq!(prompts.recv().await.as_deref(), Some("second"));
                }).await.unwrap();
                assert_eq!(native.requests(), ["initialize", "session/new", "session/prompt", "session/prompt"]);
                let row = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert!(row.pending_initial_turn.is_none());
                assert!(row.queued_prompts.is_empty());
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn creation_queues_the_second_prompt_behind_the_first() {
        creation_prompt_queue_case(false).await;
        creation_prompt_queue_case(true).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_queues_while_its_saved_conversation_is_loading() {
        use crate::acp::dispatch::{PromptDispatch, QueueReason};
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let project = scope.tempdir();
                let native_id = "queue-during-load-original";
                let (prime, _) = scope.native_peer(
                    project.path().to_path_buf(),
                    "codex",
                    "codex",
                    move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({
                                "protocolVersion": 1, "agentCapabilities": {"loadSession": true}
                            }),
                            "session/new" => serde_json::json!({"sessionId": native_id}),
                            method => panic!("unexpected Native method while establishing original: {method}"),
                        };
                        Some(serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                    },
                );
                let original = scope.spawn(prime, "queue-during-load").await.unwrap();
                original.ready().await;
                original.stop_session().await;

                let (load_seen, loading) = tokio::sync::oneshot::channel();
                let mut load_seen = Some(load_seen);
                let (config, native) = scope.native_peer(
                    project.path().to_path_buf(),
                    "codex",
                    "codex",
                    move |request| match request["method"].as_str()? {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"],
                            "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}
                        })),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], native_id);
                            load_seen.take().unwrap().send(request.clone()).unwrap();
                            None
                        }
                        method => panic!("unexpected Native method while loading: {method}"),
                    },
                );
                let client = scope.resume_stopped(&original.id, config).await;
                let request = tokio::time::timeout(Duration::from_secs(10), loading)
                    .await
                    .unwrap()
                    .unwrap();
                let state = client.app_state();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let id = &client.id;
                let service = &state.session_service;
                let _submission = service.prompt_submission(id).await;
                assert!(matches!(
                    service.touch_and_wake_on_prompt(id, false).await,
                    PromptTouch::Touched { resume_reservation: None, .. }
                ));
                assert_eq!(
                    service
                        .prompt_dispatch_under_submission(id, "after load", false, false)
                        .await
                        .unwrap(),
                    PromptDispatch::Queued { reason: QueueReason::WorkerDown },
                );
                let queued = service
                    .enqueue_prompt_durably(
                        id,
                        "during-load".into(),
                        "after load".into(),
                        vec![],
                        None,
                        QueueSender::default(),
                        QueueAdmission::Dispatch,
                    )
                    .await
                    .expect("matching in-flight Load accepts a durable queue entry")
                    .expect("session exists");
                assert_eq!(queued.text, "after load");
                assert_eq!(native.requests(), ["initialize", "session/load"]);
                native.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {}
                })).await;
                client.ready().await;
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn queued_reset_handoff_settles_only_after_confirmation() {
        use crate::acp::state::PromptHandoffOutcome;
        use std::time::Duration;

        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                for (name, confirmed, initial) in [
                    ("confirmed", true, false),
                    ("unknown", false, false),
                    ("initial-confirmed", true, true),
                    ("initial-unknown", false, true),
                ] {
                    let project = scope.tempdir();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let mut reset_request = Some(tx);
                    let mut first = true;
                    let (config, native) = scope.native_peer(
                        project.path().to_path_buf(),
                        "claude",
                        "claude",
                        move |request| {
                            let id = request.get("id")?;
                            let result = match request["method"].as_str()? {
                                "initialize" => serde_json::json!({
                                    "protocolVersion": 1, "agentCapabilities": {}
                                }),
                                "session/new" if first => {
                                    first = false;
                                    serde_json::json!({"sessionId": format!("before-{name}")})
                                }
                                "session/new" => {
                                    reset_request.take().unwrap().send(id.clone()).unwrap();
                                    return None;
                                }
                                "session/prompt" => {
                                    let text = &request["params"]["prompt"][0]["text"];
                                    assert!(confirmed, "an unknown reset must hold its follow-up");
                                    assert_eq!(text, "after the reset");
                                    serde_json::json!({"stopReason": "end_turn"})
                                }
                                other => panic!("unexpected request {other}"),
                            };
                            Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        },
                    );
                    let client = scope.spawn(config, name).await.unwrap();
                    client.ready().await;
                    let state = client.app_state();
                    crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                    let stored = crate::session::Storage::open_unwatched("test").unwrap();
                    let service = &state.session_service;
                    let id = client.id.clone();
                    let id = id.as_str();
                    let mut expected = vec!["initialize", "session/new"];
                    assert!(matches!(
                        state.acp_event_store.rate_limit_park(id).unwrap(),
                        crate::acp::event_store::ControlKnowledge::Known(None)
                    ));
                    let load_row = || {
                        stored
                            .load()
                            .unwrap()
                            .into_iter()
                            .find(|row| row.id == id)
                            .unwrap()
                    };
                    if initial {
                        service
                            .set_pending_initial_turn(
                                id,
                                "/clear".to_owned(),
                                vec![],
                                crate::daemon::PromptOrigin::Dashboard,
                            )
                            .await;
                    }
                    for (key, text) in [("first", "/clear"), ("after", "after the reset")] {
                        if initial && key == "first" {
                            continue;
                        }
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
                    let drain = scope.spawn_helper({
                        let service = Arc::clone(service);
                        let id = id.to_owned();
                        async move {
                            if initial {
                                service.drain_pending_initial_turn(&id).await;
                            } else {
                                service.drain_queued_prompts_once(&id).await;
                            }
                        }
                    });
                    let request = tokio::time::timeout(Duration::from_secs(10), rx)
                        .await
                        .unwrap_or_else(|_| {
                            panic!("{name} reset did not reach Native: {:?}", native.requests())
                        })
                        .unwrap();
                    expected.push("session/new");
                    let listed =
                        tokio::time::timeout(Duration::from_secs(5), service.queued_prompt_views(id))
                            .await
                            .unwrap_or_else(|_| panic!("{name} queue read waited for the worker"));
                    assert!(
                        matches!(listed.as_slice(), [row] if row.entry.id == "after" && !row.held)
                    );
                    if !confirmed {
                        native.close_stdout().await;
                        tokio::time::timeout(Duration::from_secs(10), drain)
                            .await
                            .unwrap_or_else(|_| panic!("{name} native EOF did not settle the reset"))
                            .unwrap();
                        service.retry_prompt_outcomes().await;
                        if initial {
                            let row = load_row();
                            let turn = row.pending_initial_turn.as_ref().unwrap();
                            assert!(initial_reset_is_held(&row, &turn.key()));
                            assert_eq!(turn.text, "/clear");
                            assert!(
                                matches!(row.queued_prompts.as_slice(), [after] if after.id == "after")
                            );
                            let submission = service.prompt_submission(id).await;
                            assert!(!service
                                .drain_pending_initial_turn_with_submission(id, &submission, None)
                                .await);
                        } else {
                            assert_eq!(
                                handoff_outcome(service, id, "first"),
                                Some(PromptHandoffOutcome::Unknown)
                            );
                            assert!(matches!(
                                service.prompt_admission(id, "first").await,
                                Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
                            ));
                            let queued = load_row().queued_prompts;
                            assert!(matches!(queued.as_slice(), [reset, after]
                                if reset.id == "first" && after.id == "after"));
                        }
                        service.drain_queued_prompts_once(id).await;
                        assert_eq!(native.requests(), expected, "{name}");
                        continue;
                    }
                    let lock = service.persist_lock(id).await.lock_owned().await;
                    native
                        .send(serde_json::json!({
                            "jsonrpc": "2.0", "id": request,
                            "result": {"sessionId": format!("after-{name}")}
                        }))
                        .await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while service.pending_prompt_outcome(id).is_none() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{name} native reset did not reach receipt persistence"));
                    let failure = stored.fail_writes_for_test();
                    drop(lock);
                    tokio::time::timeout(Duration::from_secs(10), drain)
                        .await
                        .unwrap_or_else(|_| panic!("{name} receipt write did not finish"))
                        .unwrap();
                    let retained = load_row();
                    let initial_key = if initial {
                        let turn = retained.pending_initial_turn.as_ref().unwrap();
                        let key = turn.key();
                        assert!(initial_reset_is_held(&retained, &key));
                        Some(key)
                    } else {
                        assert_eq!(retained.queued_prompts[0].text, "/clear");
                        assert!(matches!(
                            service.prompt_admission(id, "first").await,
                            Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
                        ));
                        None
                    };

                    drop(failure);
                    service.retry_prompt_outcomes().await;
                    let settled = load_row();
                    if let Some(key) = initial_key {
                        assert!(settled.pending_initial_turn.is_none());
                        assert!(!initial_reset_is_held(&settled, &key));
                    } else {
                        assert!(matches!(
                            service.prompt_admission(id, "first").await,
                            Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
                        ));
                        assert_eq!(handoff_outcome(service, id, "first"), None);
                    }
                    assert_eq!(settled.queued_prompts[0].id, "after");
                    service.drain_queued_prompts_once(id).await;
                    expected.push("session/prompt");
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while native.requests().len() < expected.len() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{name} follow-up did not reach Native"));
                    assert_eq!(native.requests(), expected, "{name}");
                    assert!(load_row().queued_prompts.is_empty());
                    client.stop_session().await;
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn queue_handoffs_recover_when_the_outcome_write_fails() {
        use crate::acp::state::PromptHandoffOutcome;
        use std::time::Duration;

        for events_fail in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let id = "queue-outcome-write";
            let row = structured_idle_row(id, "claude");
            let stored = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
            let service = persisted_queue_service(row);
            let _live = save_agent_record(id, "claude", true);
            let commands = service
                .acp_supervisor
                .test_insert_native_worker_cmd_recording(&service.instances.read().await[0])
                .await;
            service.acp_supervisor.test_publish_worker_attached(id);
            let text = "ordinary prompt";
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
            assert!(listed.is_empty());
            service.acp_supervisor.test_remove_worker(id).await;
            let failure = stored.fail_writes_for_test();
            if events_fail {
                service.acp_event_store.test_set_writes_failing(true);
            }
            tokio::time::timeout(Duration::from_secs(5), gate.wait())
                .await
                .unwrap();
            drain.await.unwrap();
            assert!(commands.lock().unwrap().is_empty());
            assert_eq!(stored.load().unwrap()[0].queued_prompts[0].text, text);
            assert!(matches!(
                service.prompt_admission(id, "first").await,
                Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
            ));

            if events_fail {
                service.retry_prompt_outcomes().await;
                assert_eq!(handoff_outcome(&service, id, "first"), None);
                service.acp_event_store.test_set_writes_failing(false);
                service
                    .acp_supervisor
                    .synthesize_stopped_for_orphan(id, "delivery_failed");
            } else {
                assert_eq!(
                    handoff_outcome(&service, id, "first"),
                    Some(PromptHandoffOutcome::Refused)
                );
            }
            drop(failure);
            service.retry_prompt_outcomes().await;
            assert_eq!(
                handoff_outcome(&service, id, "first"),
                Some(PromptHandoffOutcome::Refused)
            );
            assert!(matches!(
                service.prompt_admission(id, "first").await,
                Some(PromptAdmission::Queued(row)) if row.text == text
            ));
            let commands = service
                .acp_supervisor
                .test_insert_native_worker_cmd_recording(&service.instances.read().await[0])
                .await;
            service.drain_queued_prompts_once(id).await;
            service.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*commands.lock().unwrap(), ["prompt"]);
            assert!(stored.load().unwrap()[0].queued_prompts.is_empty());
            assert_eq!(
                handoff_outcome(&service, id, "first"),
                None,
                "delivered since"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unconfirmed_queued_reset_blocks_its_follow_up_after_reopening() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "unconfirmed-reset";
        let mut row = structured_idle_row(id, "claude");
        row.source_profile = "default".into();
        let service = persisted_queue_service(row);
        let _live = save_agent_record(id, "claude", true);
        service
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&service.instances.read().await[0])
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
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        service
            .acp_supervisor
            .test_gate_prompt_publish(gate.clone());
        let drain = tokio::spawn({
            let service = service.clone();
            async move { service.drain_queued_prompts_once(id).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait())
            .await
            .unwrap();
        drain.abort();
        assert!(drain.await.unwrap_err().is_cancelled());
        assert!(matches!(
            service.prompt_admission(id, "reset").await,
            Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
        ));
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
            .test_insert_native_worker_cmd_recording(&reopened.instances.read().await[0])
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
        // (session, queued rows, sending plugin, worker commands, rows left queued)
        let cases: [(&str, &[&str], Option<&str>, &[&str], &[&str]); 4] = [
            (
                "text-first",
                &["first", "/new", "after"],
                None,
                &["session/prompt"],
                &["/new", "after"],
            ),
            (
                "reset-first",
                &["/new", "after"],
                None,
                &["session/new"],
                &["after"],
            ),
            // A plugin's message resets with core's `/clear` but not with a declared `/reset`.
            (
                "plugin-core",
                &["/clear"],
                Some("cron"),
                &["session/new"],
                &[],
            ),
            (
                "plugin-declared",
                &["/reset"],
                Some("cron"),
                &["session/prompt"],
                &[],
            ),
        ];
        for (label, queued, plugin, commands, left) in cases {
            crate::server::managed::with_managed(|scope| Box::pin(async move {
 declare_custom_reset("/new");
 let agent = if plugin.is_some() { "claude" } else { "bridge" };
 let project = scope.tempdir();
 let mut generation = 0;
 let (config, native) = scope.native_peer(project.path().into(),agent,"claude",move |request| {
 let id = request.get("id")?;
 let result = match request["method"].as_str().unwrap() {
 "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
 "session/new" => { generation+=1; serde_json::json!({"sessionId":format!("queue-reset-{generation}")}) },
 "session/prompt" => { assert_eq!(request["params"]["prompt"][0]["text"],queued[0]); serde_json::json!({"stopReason":"end_turn"}) },
 other => panic!("unexpected ACP method: {other}"),
 };
 Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
 });
 let client = scope.spawn(config,label).await.unwrap();client.ready().await;
 let state = client.app_state();crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
 let service=&state.session_service; let id=client.id.as_str();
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
                            plugin: plugin.map(str::to_string),
                            ..QueueSender::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            service.drain_queued_prompts_once(id).await;
tokio::time::timeout(std::time::Duration::from_secs(10),async { while native.requests().len()<3 { tokio::task::yield_now().await; }}).await.expect("the queued command reached the native worker");assert_eq!(&native.requests()[2..],commands,"{id}");
            let retained: Vec<String> = service
                .queued_prompts_snapshot(id)
                .await
                .into_iter()
                .map(|row| row.text)
                .collect();
            assert_eq!(retained, left, "{id}");
})).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lost_ready_receiver_preserves_the_batch_for_a_replacement() {
        use crate::acp::supervisor::test_support::{spawn_request, AgentKeyGate};
        use crate::acp::supervisor::ResumeKind;
        use crate::process::worker_registry::ResumeAuthority;
        use crate::server::managed::with_managed;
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
            service.acp_supervisor.spawn_inner(request_for("bridge"), starting).await.unwrap();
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
                service.acp_supervisor.spawn_inner(request_for("claude"), reservation).await.unwrap();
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
    async fn native_eof_retires_a_published_clear_without_forwarding_it() {
        use crate::server::managed::with_managed;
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
                                    execution: crate::acp::agent_profiles::resolve("opencode")
                                        .execution
                                        .clone(),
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
                    loop {
                        if service
                            .prompt_native_unavailability(&id)
                            .await
                            .unwrap()
                            .is_some()
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("physical EOF before forwarding");
                let (_, outcome) = tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(published.wait(), send)
                })
                .await
                .unwrap();
                let outcome = outcome.unwrap();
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
            .execution
            .is_clear_command("/new"));
        let recorded = service
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = save_agent_record(id, "", true);
        let classified = service.agent_profile(id, Some("/new")).await.unwrap();
        assert_eq!(classified.agent, "claude");
        assert!(!classified.execution.is_clear_command("/new"));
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

    /// A batch cut with one execution is withheld from a worker pinned with another, so the
    /// drain leaves its rows queued and cuts them again against the pin.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_turn_cut_with_one_execution_is_withheld_from_a_worker_pinned_with_another() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "pinned-reset";
        let row = structured_idle_row(id, "claude");
        let service = persisted_queue_service(row.clone());
        let _live = save_agent_record(id, "claude", true);
        let recorded = service
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&row)
            .await;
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
            resume_reservation: None,
            resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
            text: "/reset",
            attachments: &[],
            woke_idle_dormant: false,
            prompt_ids: Vec::new(),
            synthesized: false,
            origin_session: None,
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
        row.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Terminal;
        inst.status = crate::session::Status::Idle;
        inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
            text: text.to_string(),
            attachments: Vec::new(),
            synthesized: false,
            error: None,
            error_code: None,
            id: String::new(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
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
    /// completes after it, still refuses. A rule-backed capture failure refuses unless a later
    /// readable empty box clears; a successful but unclassified read or an agent without a rule
    /// still passes on the first read.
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
                _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
            }
        }
        use crate::tmux::InputLineWait::{Busy, Cleared, InputUnreadable};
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
                Busy,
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
                "no-rule-unreadable-pane",
                "opencode",
                0,
                Then::KillFirst,
                false,
                Cleared,
            ),
            (
                "unknown-first",
                "claude",
                3_000,
                Then::KillFirst,
                false,
                InputUnreadable,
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
                InputUnreadable,
            ),
            (
                "initial-unknown-with-checks",
                "claude",
                0,
                Then::KillFirst,
                true,
                InputUnreadable,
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
            let initial =
                inst.input_line_in(&session, &pane_id, &crate::tmux::TmuxCommandDeadline::new());
            if matches!(then, Then::KillFirst) {
                assert_eq!(
                    initial,
                    if tool == "claude" {
                        crate::tmux::InputLine::Unreadable
                    } else {
                        crate::tmux::InputLine::Unknown
                    },
                    "{name}: direct read"
                );
            }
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

    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn an_initial_prompt_with_an_unreadable_final_capture_names_its_code() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-final-read", "term-final-read", "initial-turn");
        inst.tool = "claude".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        let pane = start_terminal_pane(&inst, INPUT_BOX_SCRIPT, false);
        wait_for_pane(&pane, |screen| screen.contains("for shortcuts"));
        let pane_id = crate::tmux::test_helpers::only_pane_id(pane.name());
        let tmux = crate::tmux::Session::from_name(pane.name());
        assert_eq!(
            inst.input_line_of(&tmux.try_capture_pane_in(&pane_id, 0).unwrap()),
            crate::tmux::InputLine::Empty
        );
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let service = state.session_service.clone();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        // Only the final capture fails: the wait has already read a real empty box.
        let target = pane_id.clone();
        crate::tmux::test_helpers::on_input_captured(&pane_id, move || {
            crate::tmux::test_helpers::fail_screen_captures(&target, 1);
        });
        service
            .drain_terminal_initial_turn_within(
                "sess-final-read",
                std::time::Duration::from_secs(3),
            )
            .await;
        let turn = pending_turn(&service, "sess-final-read").await.unwrap();
        assert_eq!(turn.error_code.as_deref(), Some("input_line_unreadable"));
        assert_eq!(turn.text, "initial-turn");
        let stored = crate::session::Storage::new_unwatched(&inst.source_profile)
            .unwrap()
            .load_instances_complete()
            .unwrap();
        let stored_turn = stored[0].pending_initial_turn.as_ref().unwrap();
        assert_eq!(
            stored_turn.error_code.as_deref(),
            Some("input_line_unreadable")
        );
        assert!(!pane_text(&pane).contains("initial-turn"));

        let mut no_rule = inst.clone();
        no_rule.tool = "no-input-line-rule".into();
        assert!(!no_rule.has_input_line_rule());
        crate::tmux::test_helpers::fail_screen_captures(&pane_id, 1);
        let error = pane_accepts_automatic_input(&no_rule, &tmux, &pane_id).unwrap_err();
        assert_eq!(
            error.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::PaneUnreadable),
        );
        assert!(!pane_text(&pane).contains("initial-turn"));
    }

    #[test]
    #[serial_test::serial]
    fn terminal_retry_final_capture_failure_is_typed_for_rule_backed_agent() {
        let mut inst = terminal_turn_instance("sess-retry-read", "term-retry-read", "unused");
        inst.tool = "claude".into();
        assert!(inst.has_input_line_rule());
        let tmux = crate::tmux::Session::from_name("aoe_test_retry_missing_session");
        let error = terminal_retry_has_clear_input(&inst, &tmux, "%999999").unwrap_err();
        assert_eq!(
            error.downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::InputLineUnreadable)
        );

        let mut no_rule = inst.clone();
        no_rule.tool = "no-input-line-rule".into();
        assert!(!no_rule.has_input_line_rule());
        let error = terminal_retry_has_clear_input(&no_rule, &tmux, "%999999").unwrap_err();
        assert!(error.downcast_ref::<TerminalPromptBlocker>().is_none());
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
                _ = seen.send((started.elapsed(), screen));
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

    /// A ready marker does not hide a rule or hook that holds input, whichever rules
    /// read the pane, and a healthy welcome screen still takes the prompt.
    #[test]
    #[serial_test::serial]
    fn a_ready_marker_still_reads_the_rules_and_hook() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.marked-panes"
name = "Marked panes"
version = "1.0.0"
api_version = 76
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "marked-helper"
command = "marked-helper"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
ready_markers = ["shift+tab to cycle"]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "waiting"
contains = "proceed?"
[[agent_integrations]]
tool = "launch-only-helper"
command = "launch-only-helper"
[agent_integrations.launch]
ready_markers = ["shift+tab to cycle"]
[[agent_integrations]]
tool = "markerless-helper"
command = "markerless-helper"
provider_versions = [">=1.0.0"]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
keep_status = true
contains = "transcript"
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
        let footer = "bypass permissions on (shift+tab to cycle)";
        let rule = "\u{2500}".repeat(20);
        let welcome = format!(
            "Claude Code\n{rule}\n\u{276f} \x1b[2mTry \"fix lint\"\x1b[0m\n{rule}\n{footer}"
        );
        let quoted = format!("What's new\nFixed \"esc to interrupt\" hint\n{welcome}");
        let working = format!("\u{2736} Working\u{2026} (4s \u{b7} \u{2193} 88 tokens)\n{quoted}");
        let viewer = format!("Showing detailed transcript\nctrl+o to toggle\n{footer}");
        let opencode = include_str!("../../tests/fixtures/opencode/idle/002_mini.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.split("   ").next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        let busy = format!("{opencode}\nesc interrupt");
        let (yes, hold, refuse) = (Some(true), Some(false), None);
        // What the pane accepts with no hook, then an idle, running and waiting one.
        for (case, tool, alias, screen, accepts) in [
            (
                "plugin",
                "marked-helper",
                "",
                footer,
                [yes, yes, hold, refuse],
            ),
            (
                "no-rules",
                "launch-only-helper",
                "",
                footer,
                [yes, yes, hold, refuse],
            ),
            (
                "alias",
                "marked-helper",
                "claude",
                footer,
                [yes, yes, hold, refuse],
            ),
            ("no-match", "claude", "", footer, [yes, yes, hold, refuse]),
            ("kept", "claude", "", &viewer, [yes, yes, hold, refuse]),
            (
                "kept",
                "markerless-helper",
                "",
                &viewer,
                [hold, hold, hold, refuse],
            ),
            // Claude's drawn box outranks a waiting hook.
            ("welcome", "claude", "", &welcome, [yes, yes, hold, yes]),
            ("quoted", "claude", "", &quoted, [yes, yes, hold, hold]),
            ("working", "claude", "", &working, [yes, hold, hold, hold]),
            (
                "welcome",
                "opencode",
                "",
                &opencode,
                [yes, yes, hold, refuse],
            ),
            ("busy", "opencode", "", &busy, [hold, hold, hold, hold]),
        ] {
            let mut inst = terminal_turn_instance(&format!("sess-{tool}-{case}"), case, "unused");
            inst.project_path = temp.path().to_string_lossy().to_string();
            inst.tool = tool.into();
            inst.command = tool.into();
            inst.detect_as = alias.into();
            let file = temp.path().join("screen");
            std::fs::write(&file, screen).unwrap();
            let script = format!("cat '{}'; exec cat", file.display());
            let pane = start_terminal_pane(&inst, &script, false);
            let last = screen.trim_end().lines().last().unwrap().trim();
            wait_for_pane(&pane, |shown| shown.contains(last));
            let tmux = crate::tmux::Session::from_name(pane.name());
            let pane_id = crate::tmux::test_helpers::only_pane_id(pane.name());
            for (hook, expected) in ["", "idle", "running", "waiting"].into_iter().zip(accepts) {
                if !hook.is_empty() {
                    let dir = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
                    std::fs::write(dir.join("status"), hook).unwrap();
                }
                let read = pane_accepts_automatic_input(&inst, &tmux, &pane_id);
                assert_eq!(
                    read.as_ref().ok().copied(),
                    expected,
                    "{tool} {case} {hook:?}"
                );
                if let Err(error) = read {
                    assert_eq!(
                        error.downcast_ref::<TerminalPromptBlocker>(),
                        Some(&TerminalPromptBlocker::AgentWaiting),
                        "{tool} {case} {hook:?}"
                    );
                }
            }
            crate::hooks::cleanup_hook_status_dir(&inst.id);
        }
    }

    /// A ready agent whose status never stops holding the prompt fails the turn once the budget
    /// has passed, however many times the pane was read meanwhile.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_first_prompt_held_past_the_budget_fails_with_an_error() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = terminal_turn_instance("sess-held", "term-held", "must-not-type");
        inst.tool = "claude".into();
        let footer = "bypass permissions on (shift+tab to cycle)";
        let pane = start_terminal_pane(&inst, &format!("echo '{footer}'; exec cat"), false);
        wait_for_pane(&pane, |screen| screen.contains(footer));
        let hook = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
        std::fs::write(hook.join("status"), "error").unwrap();
        let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
            .session_service
            .clone();

        let budget = std::time::Duration::from_secs(3);
        let started = std::time::Instant::now();
        service
            .drain_terminal_initial_turn_within(&inst.id, budget)
            .await;
        crate::hooks::cleanup_hook_status_dir(&inst.id);

        let error = pending_turn(&service, &inst.id).await.unwrap().error;
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("not free to take the prompt")),
            "{error:?}"
        );
        assert!(started.elapsed() >= budget, "the hold was cut short");
        assert!(!pane_text(&pane).contains("must-not-type"));
    }

    /// A retry spends only what is left of the hold: a marker that stays away fails at the
    /// deadline, also after a rename during the wait, and one that is back is not typed into when
    /// the deadline passes under the guards.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_held_prompts_deadline_binds_the_wait_and_the_send() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        for (case, script) in [
            ("away", "echo busy; exec cat"),
            ("renamed", "echo busy; exec cat"),
            ("back", READY_AGENT_SCRIPT),
            ("captured", READY_AGENT_SCRIPT),
        ] {
            let id = format!("sess-hold-{case}");
            let mut inst =
                terminal_turn_instance(&id, &format!("term-hold-{case}"), "must-not-type");
            inst.capture_started_at = Some(std::time::SystemTime::now());
            let pane = start_terminal_pane(&inst, script, false);
            if case == "captured" {
                wait_for_pane(&pane, |screen| screen.contains("ask anything"));
            }
            let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
                .session_service
                .clone();
            let key = inst.pending_initial_turn.as_ref().unwrap().key();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            crate::tmux::test_helpers::on_screen_captured(
                &crate::tmux::test_helpers::only_pane_id(pane.name()),
                move || std::thread::sleep(deadline.duration_since(std::time::Instant::now())),
            );
            let mut hold = Some(HeldTerminalTurn {
                launch_started_at: inst.capture_started_at,
                turn_key: key,
                deadline,
            });
            if case == "captured" {
                service.instances.write().await[0].lifecycle_generation += 1;
            }

            let budget = std::time::Duration::from_secs(60);
            let (mut attempt, ()) = tokio::join!(
                service.attempt_terminal_initial_turn(&id, budget, &mut hold),
                async {
                    // Polled first, the attempt has read the row.
                    if case == "renamed" {
                        service.instances.write().await[0].title = "new-name".into();
                    }
                },
            );
            if case == "renamed" {
                assert_eq!(attempt, TurnAttempt::Deferred);
                attempt = service
                    .attempt_terminal_initial_turn(&id, budget, &mut hold)
                    .await;
            }
            assert_eq!(attempt, TurnAttempt::Finished, "{case}");

            assert!(deadline.elapsed() < budget / 2, "{case}: a full new wait");
            let error = pending_turn(&service, &id).await.unwrap().error;
            assert!(
                error.is_some_and(|error| error.contains("not free to take the prompt")),
                "{case}"
            );
            assert!(!pane_text(&pane).contains("must-not-type"), "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_held_prompt_expiring_during_buffer_load_never_reaches_the_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let text = "expired paste must not reach the pane";
        let inst = terminal_turn_instance("sess-hold-load", "term-hold-load", text);
        // Observe body bytes without Enter, and render a bare Enter as ^M.
        let pane = start_terminal_pane(
            &inst,
            r"stty raw -echo && printf 'ask anything\r\n' && exec cat -uv",
            false,
        );
        wait_for_pane(&pane, |screen| screen.contains("ask anything"));
        let pane_id = crate::tmux::test_helpers::only_pane_id(pane.name());
        let service = crate::server::test_support::build_test_app_state(vec![inst.clone()])
            .session_service
            .clone();
        let budget = std::time::Duration::from_secs(3);
        let deadline = std::time::Instant::now() + budget;
        let (loaded, load_finished) = tokio::sync::oneshot::channel();
        let (release, held_load) = std::sync::mpsc::channel();
        crate::tmux::test_helpers::on_paste_buffer_loaded(&pane_id, move || {
            loaded.send(std::time::Instant::now()).unwrap();
            held_load
                .recv_timeout(budget + std::time::Duration::from_secs(2))
                .expect("release the loaded buffer");
        });
        let mut hold = Some(HeldTerminalTurn {
            launch_started_at: inst.capture_started_at,
            turn_key: inst.pending_initial_turn.as_ref().unwrap().key(),
            deadline,
        });
        let (attempt, ()) = tokio::join!(
            service.attempt_terminal_initial_turn(&inst.id, budget, &mut hold),
            async move {
                let loaded_at = tokio::time::timeout_at(deadline.into(), load_finished)
                    .await
                    .expect("load-buffer must complete before the prompt deadline")
                    .expect("observe a successful load-buffer");
                assert!(loaded_at < deadline);
                tokio::time::sleep_until(deadline.into()).await;
                assert!(std::time::Instant::now() >= deadline);
                release.send(()).unwrap();
            },
        );
        assert_eq!(attempt, TurnAttempt::Finished);

        // The reader must consume the sentinel before the negative assertion. Any earlier
        // pane write would have reached the same reader first, even without Enter.
        let sentinel = "input-drain-sentinel";
        tmux_keys(&pane_id, &["-l", sentinel]);
        wait_for_pane(&pane, |screen| screen.contains(sentinel));
        let screen = pane_text(&pane);
        assert_eq!(screen.trim(), format!("ask anything\n{sentinel}"));
        let error = pending_turn(&service, &inst.id)
            .await
            .and_then(|turn| turn.error);
        assert!(error.is_some_and(|error| error.contains("not free to take the prompt")));
    }

    #[test]
    #[serial_test::serial]
    fn automatic_first_input_refuses_an_unreadable_pane() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let inst = terminal_turn_instance("sess-unreadable", "term-unreadable", "must not type");
        let dir = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
        std::fs::write(dir.join("status"), "running").unwrap();
        let tmux = inst.tmux_session().unwrap();
        let result = pane_accepts_automatic_input(&inst, &tmux, "%2147483647");
        crate::hooks::cleanup_hook_status_dir(&inst.id);
        assert_eq!(
            result.unwrap_err().downcast_ref::<TerminalPromptBlocker>(),
            Some(&TerminalPromptBlocker::PaneUnreadable),
        );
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
        _ = sender.await;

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
        inst.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Structured;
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
                    inst.runtime = crate::session::View::Structured;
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
            origin_session: None,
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
            inst.runtime = crate::session::View::Structured;
            inst.source_profile = "default".into();
            inst.pending_initial_turn = pending_turn;
            crate::server::test_support::select_retained_for_test(&mut inst);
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
            visible.runtime = crate::session::View::Structured;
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

    #[tokio::test]
    #[serial_test::serial]
    async fn stopped_prompt_without_dormancy_launches_its_existing_reservation_once() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stopped-without-dormancy", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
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
        instance.runtime = crate::session::View::Structured;
        instance.idle_dormant_since = Some(crate::time::Timestamp::now());
        crate::server::test_support::select_retained_for_test(&mut instance);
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
        assert!(!matches!(outcome, PromptTouch::Touched { .. }));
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
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
        inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
            error: None,
            error_code: None,
            text: "continuation".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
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
            .enqueue_prompt_durably(
                "sess-supersede",
                "a".into(),
                "plain".into(),
                vec![],
                None,
                QueueSender::default(),
                QueueAdmission::Explicit,
            )
            .await
            .expect("queue write succeeds")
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
            .expect("queue write succeeds")
            .expect("session exists");
        let row = on_disk();
        assert!(row.pending_initial_turn.is_none());
        assert_eq!(
            row.queued_prompts
                .iter()
                .map(|prompt| (prompt.id.as_str(), prompt.text.as_str()))
                .collect::<Vec<_>>(),
            [("a", "plain"), ("b", "fresh")]
        );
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
            origin_session: None,
        };
        let mut inst = Instance::new("queue", "/tmp/aoe-queue-project");
        inst.id = "sess-undo".to_string();
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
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
                    origin_plugin: None,
                    origin_session: None,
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
        inst.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Structured;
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
        inst.runtime = crate::session::View::Structured;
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

    /// On a plugin-created session, only a row a plugin queued is held to the stored mode; a
    /// row without `origin_plugin` (the user's, or a session's) is delivered as an ordinary
    /// prompt. The sender is recorded either way.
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
            let service = persisted_queue_service(row);
            let cmds = service
                .acp_supervisor
                .test_insert_native_worker_cmd_recording(&service.instances.read().await[0])
                .await;
            let _live = save_agent_record(id, "claude", true);
            let sender = QueueSender {
                plugin: plugin.map(str::to_string),
                session: Some("peer-1".into()),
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
            let delivered = service.acp_event_store.replay_from(id, 0).unwrap().into_iter().any(|stored| { let e = stored.event.as_ref();
                matches!(e, crate::acp::Event::UserPromptSent { origin_session: Some(s), .. } if s == "peer-1")
            });
            assert!(delivered, "{plugin:?}");
            crate::process::worker_registry::delete(id).ok();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_expired_queue_attachment_rejects_only_its_prompt_and_drains_the_next() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "expired-queue-attachment";
        let row = structured_idle_row(id, "claude");
        let service = persisted_queue_service(row.clone());
        let _live = save_agent_record(id, "claude", true);
        let prompts = service
            .acp_supervisor
            .test_insert_worker_prompt_recording(&row)
            .await;
        service.acp_supervisor.test_publish_worker_attached(id);
        let attachment = crate::daemon::PromptAttachmentRef {
            id: "expired".into(),
            kind: crate::daemon::PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: Some("expired.png".into()),
            size: 12,
        };
        for (key, text, attachments) in [
            ("first", "must not send without its file", vec![attachment]),
            ("second", "send this next", vec![]),
        ] {
            service
                .enqueue_prompt(
                    id,
                    key.into(),
                    text.into(),
                    attachments,
                    None,
                    QueueSender::default(),
                )
                .await
                .unwrap();
        }

        service.drain_queued_prompts_once(id).await;
        service.acp_supervisor.test_flush_worker_commands(id).await;
        let events = service.acp_event_store.replay_from(id, 0).unwrap();
        let outcomes: Vec<_> = events
            .iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::PromptRejected { reason, text, .. } => {
                    Some((reason.as_str(), text.as_str()))
                }
                crate::acp::Event::UserPromptSent { text, .. } => Some(("sent", text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                (QUEUED_ATTACHMENTS_EXPIRED, "must not send without its file"),
                ("sent", "send this next"),
            ]
        );
        assert_eq!(*prompts.lock().unwrap(), ["send this next"]);
        assert!(service.queued_prompts_snapshot(id).await.is_empty());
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
        let service = persisted_queue_service(row.clone());
        let commands = service
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&row)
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
            plugin: Some("cron".into()),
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
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::PromptRejected { attachments, .. } => {
                    let [attachment] = attachments.as_slice() else {
                        panic!("expected one attachment per rejection");
                    };
                    Some(attachment.id.clone())
                }
                _ => None,
            })
            .collect();
        assert!(service.queued_prompts_snapshot(id).await.is_empty());
        service.acp_supervisor.test_flush_worker_commands(id).await;
        assert_eq!(commands.lock().unwrap().as_slice(), &["set_mode"]);
        assert_eq!(refs.len(), 1, "{refs:?}");
        for reference in refs {
            let stored = service.acp_event_store.load_attachment(id, &reference);
            assert_eq!(stored.as_ref().map(|(_, data)| data), Some(&blob.data));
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
            origin_plugin: None,
            origin_session: None,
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
                    origin_plugin: None,
                    origin_session: None,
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
            origin_plugin: origin.map(str::to_string),
            origin_session: None,
            origin: PromptOrigin::Unknown,
        };
        let surface = |mut e: QueuedPromptEntry, origin| {
            e.origin = origin;
            e
        };
        let profile = &crate::acp::agent_profiles::resolve("claude").execution;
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
            row.runtime = crate::session::View::Structured;
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            crate::server::test_support::select_retained_for_test(&mut row);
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

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_after_explicit_wake_releases_the_same_unissued_creation() {
        use crate::acp::establishment::{
            insert_created_instance, AcpEstablishment, CreationStage, EstablishmentDispatch,
            EstablishmentOrigin,
        };
        use crate::process::worker_registry::ResumeAuthority;
        use crate::server::sandbox_login::LaunchOrigin;

        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("login-wake-creation", home.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.status = crate::session::Status::Stopped;
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        insert_created_instance(&mut Vec::new(), &mut row, &storage).unwrap();
        let preparing = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        let original = row.finish_acp_creation(&storage, &preparing).unwrap();
        row.release_unissued_acp_selection(&storage, &original)
            .unwrap();
        let id = row.id.clone();
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let service = &state.session_service;

        let _submission = service.prompt_submission(&id).await;
        let PromptTouch::Touched {
            idle_dormant,
            resume_reservation: Some(reservation),
        } = service.touch_and_wake_on_prompt(&id, false).await
        else {
            panic!("the stopped creation must admit its original attempt");
        };
        let admitted = reservation.establishment.as_ref().unwrap();
        assert_eq!(admitted.id, original.id);
        assert!(matches!(
            admitted.origin,
            EstablishmentOrigin::Creation {
                stage: CreationStage::Admitted,
            }
        ));
        let result = service
            .send_turn(
                &SessionCaller::User,
                &id,
                SendTurnRequest {
                    resume_reservation: Some(reservation),
                    resume_authority: ResumeAuthority::Explicit,
                    text: "keep this prompt",
                    attachments: &[],
                    woke_idle_dormant: idle_dormant,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_session: None,
                    no_revive: false,
                    origin: crate::daemon::PromptOrigin::Dashboard,
                },
            )
            .await;
        assert!(matches!(result, Err(SendTurnError::LoginRequired(_))));
        assert_eq!(
            service.sandbox_login.held_origin(&id),
            Some(LaunchOrigin::Interactive)
        );
        assert_eq!(
            service.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Absent
        );
        assert_eq!(std::fs::read_to_string(calls).unwrap_or_default(), "");

        let mut stored = storage.load().unwrap().remove(0);
        assert!(matches!(
            &stored.acp_establishment,
            Some(AcpEstablishment::Pending {
                attempt,
                dispatch: Some(EstablishmentDispatch::Unissued),
            }) if attempt.same_source(&original)
                && matches!(attempt.origin, EstablishmentOrigin::Creation {
                    stage: CreationStage::Ready,
                })
        ));
        let retry = stored.arm_acp_establishment(&storage, None).unwrap();
        assert_eq!(retry.id, original.id);
        assert_eq!(retry.target, original.target);
        assert_eq!(retry.source_context, original.source_context);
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
