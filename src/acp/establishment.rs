//! One-shot native conversation establishment, independent of runtime readiness.

use crate::acp::state::{NativeBindingState, NativeEventContext};
use crate::session::{Instance, Storage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod sandbox_switch;
pub use sandbox_switch::{
    SandboxSwitchPhase, StagedSandboxLaunch, StagedSandboxSwitch, StagedSandboxTarget,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttemptId(Uuid);

impl std::fmt::Display for AttemptId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for AttemptId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityPhase {
    Pending,
    Blocked,
    Applied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityKey {
    pub id: AttemptId,
    pub phase: AuthorityPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum EstablishmentTarget {
    New,
    Load { session_id: String, import: bool },
    Fork { session_id: String },
}

impl EstablishmentTarget {
    pub fn method(&self) -> &'static str {
        match self {
            Self::New => "session/new",
            Self::Load { .. } => "session/load",
            Self::Fork { .. } => "session/fork",
        }
    }

    pub fn accepts_request(&self, method: &str, request: &serde_json::Value) -> bool {
        if method != self.method() {
            return false;
        }
        match self {
            Self::New => request.get("sessionId").is_none(),
            Self::Load { session_id, .. } | Self::Fork { session_id } => {
                request.get("sessionId").and_then(serde_json::Value::as_str)
                    == Some(session_id.as_str())
            }
        }
    }

    pub fn resulting_session_id<'a>(
        &'a self,
        result: &'a serde_json::Value,
    ) -> Result<&'a str, EstablishmentRefusal> {
        match self {
            Self::Load { session_id, .. } => {
                let result = result
                    .as_object()
                    .ok_or(EstablishmentRefusal::Unconfirmed)?;
                if result
                    .get("sessionId")
                    .is_some_and(|returned| returned.as_str() != Some(session_id.as_str()))
                {
                    return Err(EstablishmentRefusal::Superseded);
                }
                Ok(session_id)
            }
            Self::New | Self::Fork { .. } => result
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or(EstablishmentRefusal::Unconfirmed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationStage {
    // Admitted records consumed intent, not a successful B admission or readiness.
    Preparing,
    PreparingAdmitted,
    Ready,
    Admitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EstablishmentOrigin {
    Creation { stage: CreationStage },
    Selection,
    Same,
    Fresh,
    LiveFresh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstablishmentAttempt {
    pub id: AttemptId,
    pub profile: String,
    pub session_id: String,
    pub created_at: crate::time::Timestamp,
    pub source_context: NativeEventContext,
    pub context: NativeEventContext,
    pub generation: u64,
    pub preimage: NativeBindingState,
    pub destination: NativeBindingState,
    pub target: EstablishmentTarget,
    pub origin: EstablishmentOrigin,
    pub producer: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) switch_source: Option<Box<AgentSwitchSource>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentSwitchSource {
    binding: NativeBindingState,
    model: Option<String>,
    mode: Option<String>,
    effort: Option<String>,
    load_capable: Option<bool>,
    terminal_rebind_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<AgentSwitchSettings>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSwitchSettings {
    model: Option<String>,
    mode: Option<String>,
    terminal_rebind_pending: bool,
}

impl AgentSwitchSettings {
    fn matches(&self, row: &Instance) -> bool {
        self.model == row.agent_model
            && self.mode == row.acp_mode_id
            && row.acp_effort.is_none()
            && row.acp_load_session_capable.is_none()
            && self.terminal_rebind_pending == row.terminal_rebind_pending
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstablishmentBlockReason {
    NotIssued,
    Unsupported,
    Rejected,
    OutcomeUnknown,
    ReplayUnconfirmed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstablishmentDispatch {
    Unissued,
    MayHaveIssued,
    /// The exact runner that could issue this Load, retained with the attempt across Stop.
    MayHaveIssuedBy(crate::acp::runner_lifecycle::RunnerIdentity),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AcpEstablishment {
    Pending {
        attempt: Box<EstablishmentAttempt>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch: Option<EstablishmentDispatch>,
    },
    Blocked {
        attempt: Box<EstablishmentAttempt>,
        reason: EstablishmentBlockReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    },
    Applied {
        attempt_id: AttemptId,
    },
}

impl AcpEstablishment {
    fn unissued(attempt: Box<EstablishmentAttempt>) -> Self {
        Self::Pending {
            attempt,
            dispatch: Some(EstablishmentDispatch::Unissued),
        }
    }

    pub fn key(&self) -> AuthorityKey {
        match self {
            Self::Pending { attempt, .. } => AuthorityKey {
                id: attempt.id,
                phase: AuthorityPhase::Pending,
            },
            Self::Blocked { attempt, .. } => AuthorityKey {
                id: attempt.id,
                phase: AuthorityPhase::Blocked,
            },
            Self::Applied { attempt_id } => AuthorityKey {
                id: *attempt_id,
                phase: AuthorityPhase::Applied,
            },
        }
    }

    pub fn unresolved(&self) -> bool {
        !matches!(self, Self::Applied { .. })
    }

    pub fn attempt(&self) -> Option<&EstablishmentAttempt> {
        match self {
            Self::Pending { attempt, .. } | Self::Blocked { attempt, .. } => Some(attempt),
            Self::Applied { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstablishmentExpected {
    pub context: NativeEventContext,
    pub choice: NativeBindingState,
    pub authority: Option<AcpEstablishment>,
}

impl EstablishmentExpected {
    pub fn capture(row: &Instance, storage: &Storage) -> anyhow::Result<Self> {
        Ok(Self {
            context: NativeEventContext::capture(row, storage)?,
            choice: NativeBindingState::capture(row),
            authority: row.acp_establishment.clone(),
        })
    }

    pub fn matches(&self, row: &Instance, storage: &Storage) -> anyhow::Result<bool> {
        Ok(self.context == NativeEventContext::capture(row, storage)?
            && self.choice.matches(row)
            && self.authority == row.acp_establishment)
    }

    pub fn revision(&self) -> anyhow::Result<EstablishmentRevision> {
        use sha2::Digest as _;
        struct Writer<'a>(&'a mut sha2::Sha256);
        impl std::io::Write for Writer<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // This complete comparison graph contains ordered structs/vectors, not maps.
        // Its derived serialization includes all checkpoint-route markers (including
        // None versus Some(false)). PrimeRuntime's skipped observation is also
        // excluded from its equality; its compared proof_path remains serialized.
        // An unrepresentable path fails closed instead of producing a partial digest.
        let mut digest = sha2::Sha256::new();
        digest.update(b"agent-of-empires/establishment-recovery-revision/v1\0");
        serde_json::to_writer(Writer(&mut digest), self)?;
        Ok(EstablishmentRevision(digest.finalize().into()))
    }
}

/// Public comparison data, never Native/callback/resource authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EstablishmentRevision([u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstablishmentRecoveryRequest {
    pub revision: EstablishmentRevision,
    pub action: EstablishmentRecoveryAction,
}

impl EstablishmentRecoveryRequest {
    pub fn resolve(
        self,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<EstablishmentRecovery> {
        let expected = EstablishmentExpected::capture(row, storage)?;
        anyhow::ensure!(
            self.revision == expected.revision()?,
            EstablishmentRefusal::Superseded
        );
        Ok(EstablishmentRecovery {
            expected,
            action: self.action,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstablishmentRecoveryAction {
    Same,
    Fresh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstablishmentRecovery {
    pub expected: EstablishmentExpected,
    pub action: EstablishmentRecoveryAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeEstablishmentOutcome {
    Succeeded { session_id: String },
    Failed { reason: EstablishmentBlockReason },
}

/// Completeness of the original native response boundary, not a new attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeReplayClosure {
    pub notifications: u64,
    pub closed: bool,
    pub lost: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEstablishmentReceipt {
    pub attempt: std::sync::Arc<EstablishmentAttempt>,
    pub owner: crate::acp::runner_lifecycle::RunnerIdentity,
    pub store: Option<crate::session::ExecutionBinding>,
    /// Absent in receipts from before the launch recorded transcript sharing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_shared_with_cli: Option<bool>,
    pub outcome: NativeEstablishmentOutcome,
    pub replay: NativeReplayClosure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstablishmentPostimage {
    pub attempt_id: AttemptId,
    pub context: NativeEventContext,
    pub choice: NativeBindingState,
}

/// Frozen current-session observation permission, not a turn or request ACK.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSessionPermission {
    pub postimage: EstablishmentPostimage,
    pub generation: u64,
    pub profile_identity: (u64, u64),
    pub owner: crate::acp::runner_lifecycle::RunnerIdentity,
}

/// Compact source evidence copied before native ingress can queue or await.
/// Only the authenticated runner transport supplies this observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSessionStamp {
    pub context: NativeEventContext,
    pub generation: u64,
    pub profile_identity: (u64, u64),
}

/// Positive, pre-queue authority for one still-Pending original handshake.
/// This is never interchangeable with an Applied current-session stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalRequestStamp {
    pub attempt_id: AttemptId,
    pub context: NativeEventContext,
    pub generation: u64,
    pub profile_identity: (u64, u64),
}

impl OriginalRequestStamp {
    pub fn capture(
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
        reported_session: Option<&str>,
    ) -> anyhow::Result<Self> {
        row.ensure_startable()?;
        if let (EstablishmentTarget::Load { session_id, .. }, Some(reported)) =
            (&receipt.attempt.target, reported_session)
        {
            anyhow::ensure!(session_id == reported, EstablishmentRefusal::Superseded);
        }
        anyhow::ensure!(
            row.is_structured()
                && row.terminal_handoff.is_none()
                && !matches!(
                    row.status,
                    crate::session::Status::Stopped | crate::session::Status::Deleting
                )
                && receipt.attempt.producer.is_some()
                && receipt.owner.birth_fingerprint.is_some()
                && receipt.attempt.generation == row.lifecycle_generation
                && receipt.attempt.allows_effects()
                && receipt.attempt.matches_pending(row, storage)?,
            EstablishmentRefusal::Superseded
        );
        Ok(Self {
            attempt_id: receipt.attempt.id,
            context: NativeEventContext::capture(row, storage)?,
            generation: row.lifecycle_generation,
            profile_identity: storage.bound_profile_identity()?,
        })
    }
}

/// Identity of one actual admission, unrelated to the native JSON-RPC id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NativeOperationId(Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeOperationCorrelation {
    pub operation_id: NativeOperationId,
    pub request_nonce: Option<Uuid>,
}

impl NativeOperationCorrelation {
    pub fn new(request_nonce: Option<Uuid>) -> Self {
        Self {
            operation_id: NativeOperationId(Uuid::new_v4()),
            request_nonce,
        }
    }
}

/// One business operation retains both its admission identity and permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeOperationPermission {
    pub correlation: NativeOperationCorrelation,
    pub session: NativeSessionPermission,
}

impl NativeOperationPermission {
    pub async fn capture_owned(
        receipt: &std::sync::Arc<NativeEstablishmentReceipt>,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        correlation: NativeOperationCorrelation,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<Self> {
        enum Wait {
            Lifecycle,
            Registry,
        }
        let mut storage = Storage::open_reference(&receipt.attempt.profile)?;
        let mut candidate: Option<NativeSessionPermission> = None;
        loop {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                crate::process::worker_registry::RegistryBusy
            );
            let receipt_for_probe = receipt.clone();
            let (returned_storage, returned_candidate, wait) =
                tokio::task::spawn_blocking(move || {
                    let receipt = &receipt_for_probe;
                    let wait = if let Some(_native) =
                        storage.try_acquire_instance_lifecycle_lock(&receipt.attempt.session_id)?
                    {
                        storage.verify_bound_profile()?;
                        let row = storage
                            .load_instances_complete()?
                            .into_iter()
                            .find(|row| row.id == receipt.attempt.session_id)
                            .ok_or(crate::session::SessionGone)?;
                        if candidate.is_none() {
                            candidate = Some(NativeSessionPermission::capture(
                                receipt, &row, &storage, &owner,
                            )?);
                        }
                        let permission = candidate
                            .as_ref()
                            .expect("captured under lifecycle exclusion");
                        anyhow::ensure!(
                            permission.matches(receipt, &row, &storage)?,
                            EstablishmentRefusal::Superseded
                        );
                        if let Some(registry) = crate::process::worker_registry::try_registry_lock(
                            &receipt.attempt.session_id,
                        )? {
                            permission.check_owner(receipt, &registry)?;
                            storage.verify_bound_profile()?;
                            None
                        } else {
                            Some(Wait::Registry)
                        }
                    } else {
                        Some(Wait::Lifecycle)
                    };
                    anyhow::Ok((storage, candidate, wait))
                })
                .await??;
            storage = returned_storage;
            candidate = returned_candidate;
            let Some(wait) = wait else {
                return Ok(Self {
                    correlation,
                    session: candidate.expect("validated original candidate"),
                });
            };
            match wait {
                Wait::Lifecycle => {
                    tokio::time::sleep_until(
                        deadline
                            .min(tokio::time::Instant::now() + std::time::Duration::from_millis(2)),
                    )
                    .await
                }
                Wait::Registry => drop(
                    crate::process::worker_registry::registry_lock_until(
                        &receipt.attempt.session_id,
                        deadline,
                    )
                    .await?,
                ),
            }
        }
    }

    pub fn matches(
        &self,
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<bool> {
        self.session.matches(receipt, row, storage)
    }

    pub fn effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.session.effect_guard(receipt)
    }

    pub fn try_effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.session.try_effect_guard(receipt)
    }
}

/// Every native request declares its frozen scope. Observation never grants a
/// business effect, and Original cannot cross its original lifecycle context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeRequestScope {
    Operation {
        permission: std::sync::Arc<NativeOperationPermission>,
    },
    /// Bound to a genuine native callback by the existing reverse request ticket.
    /// Callback identity is not an originating prompt or user-operation correlation.
    Callback {
        permission: std::sync::Arc<NativeSessionPermission>,
    },
    /// Current session observation only; never a client business request or callback ticket.
    Session {
        permission: std::sync::Arc<NativeSessionPermission>,
    },
    Original {
        attempt: std::sync::Arc<EstablishmentAttempt>,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        store: Option<std::sync::Arc<crate::session::ExecutionBinding>>,
        operation: Option<NativeOperationCorrelation>,
    },
    Observation,
}

impl NativeRequestScope {
    pub fn owner(&self) -> Option<crate::acp::runner_lifecycle::RunnerIdentity> {
        match self {
            Self::Operation { permission } => Some(permission.session.owner),
            Self::Callback { permission } | Self::Session { permission } => Some(permission.owner),
            Self::Original { owner, .. } => Some(*owner),
            Self::Observation => None,
        }
    }

    pub fn correlation(&self) -> Option<NativeOperationCorrelation> {
        match self {
            Self::Operation { permission } => Some(permission.correlation),
            Self::Original { operation, .. } => *operation,
            Self::Callback { .. } | Self::Session { .. } | Self::Observation => None,
        }
    }

    pub fn origin(
        &self,
        receipt: Option<&NativeEstablishmentReceipt>,
    ) -> Option<crate::acp::state::NativeEventOrigin> {
        use crate::acp::state::NativeEventOrigin;
        let session = match self {
            Self::Operation { permission } => &permission.session,
            Self::Callback { permission } | Self::Session { permission } => permission,
            Self::Original { attempt, owner, .. } => {
                return NativeEventOrigin::owned_attempt(attempt, Some(*owner));
            }
            Self::Observation => return None,
        };
        let receipt = receipt?;
        if session.postimage.attempt_id != receipt.attempt.id || session.owner != receipt.owner {
            return None;
        }
        let original = NativeEventOrigin::owned_attempt(&receipt.attempt, Some(session.owner))?;
        Some(NativeEventOrigin {
            context: session.postimage.context,
            generation: session.generation,
            ..original
        })
    }

    pub fn matches(
        &self,
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Operation { permission } => permission.matches(receipt, row, storage),
            Self::Callback { permission } | Self::Session { permission } => {
                permission.matches(receipt, row, storage)
            }
            Self::Original {
                attempt,
                owner,
                store,
                ..
            } => {
                row.ensure_startable()?;
                if !row.is_structured()
                    || row.terminal_handoff.is_some()
                    || !attempt.allows_effects()
                    || attempt.as_ref() != receipt.attempt.as_ref()
                    || *owner != receipt.owner
                    || owner.birth_fingerprint.is_none()
                    || !receipt.same_store(store.as_deref())
                    || attempt.context != NativeEventContext::capture(row, storage)?
                {
                    return Ok(false);
                }
                if attempt.matches_pending(row, storage)? {
                    return Ok(true);
                }
                Ok(receipt.current_applied_postimage(row, storage, owner)?
                    == receipt.postimage(attempt.context)?)
            }
            Self::Observation => Ok(false),
        }
    }

    /// A synchronous callback effect, never a human/protocol continuation.
    pub fn effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.lock_effect_guard(receipt, false)
    }

    pub fn try_effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.lock_effect_guard(receipt, true)
    }

    fn lock_effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        if let Self::Operation { permission } = self {
            return if nonblocking {
                permission.try_effect_guard(receipt)
            } else {
                permission.effect_guard(receipt)
            };
        }
        if let Self::Callback { permission } | Self::Session { permission } = self {
            return if nonblocking {
                permission.try_effect_guard(receipt)
            } else {
                permission.effect_guard(receipt)
            };
        }
        let owner = self.owner().ok_or(EstablishmentRefusal::Unconfirmed)?;
        let storage = Storage::open_reference(&receipt.attempt.profile)?;
        let native = if nonblocking {
            storage
                .try_acquire_instance_lifecycle_lock(&receipt.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?
        } else {
            storage.acquire_instance_lifecycle_lock(&receipt.attempt.session_id)?
        };
        let row = storage
            .load_instances_complete()?
            .into_iter()
            .find(|row| row.id == receipt.attempt.session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            self.matches(receipt, &row, &storage)?,
            EstablishmentRefusal::Superseded
        );
        let registry =
            crate::process::worker_registry::try_registry_lock(&receipt.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            registry.stop()?.is_none()
                && owner.owns_record(&record)
                && record.source_profile.as_deref() == Some(receipt.attempt.profile.as_str())
                && crate::process::process_birth_identity(owner.pid)?
                    .map(|birth| crate::process::process_birth_fingerprint(&birth))
                    == owner.birth_fingerprint,
            EstablishmentRefusal::Superseded
        );
        Ok((native, registry))
    }
}

/// Private continuation evidence accompanies the frozen wire scope. Keeping the
/// original receipt here prevents a later result from borrowing a successor's
/// projection merely because the physical runner or native session id matches.
#[derive(Debug, Clone)]
pub struct NativeRequestContext {
    pub scope: NativeRequestScope,
    pub receipt: Option<std::sync::Arc<NativeEstablishmentReceipt>>,
    observation: Option<NativeSessionEffectCache>,
    callback: Option<NativeCallbackContext>,
    stop_terminal: Option<std::sync::Arc<SubmittedStopTerminal>>,
}

#[derive(Clone)]
struct SubmittedStopTerminal {
    claim: std::sync::Arc<super::acp_client::lifecycle::TerminalClaim>,
    epoch: u64,
    prompt: NativeOperationCorrelation,
}

impl std::fmt::Debug for SubmittedStopTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmittedStopTerminal")
            .field("epoch", &self.epoch)
            .field("prompt", &self.prompt)
            .finish_non_exhaustive()
    }
}

type NativeEffectGuard<'a> = (
    crate::session::StorageFlock,
    crate::process::worker_registry::RegistryGuard<'a>,
);

pub(super) struct StopTerminalGuard<'a> {
    _effect: NativeEffectGuard<'a>,
    pub origin: super::state::NativeEventOrigin,
    pub prompt: NativeOperationCorrelation,
}

#[derive(Debug, Clone)]
struct NativeSessionEffectCache {
    fence: std::sync::Arc<crate::session::NativeInputFence>,
    original: std::sync::Arc<EstablishmentPostimage>,
}

/// Genuine original reverse-request authority, shared with the existing ingress.
#[derive(Debug)]
pub struct NativeCallbackOriginal {
    pub attempt: std::sync::Arc<EstablishmentAttempt>,
    pub owner: crate::acp::runner_lifecycle::RunnerIdentity,
    pub store: Option<crate::session::ExecutionBinding>,
    pub postimage: std::sync::OnceLock<std::sync::Arc<EstablishmentPostimage>>,
    pub notification_scope:
        std::sync::Mutex<Option<(NativeSessionStamp, std::sync::Arc<NativeRequestContext>)>>,
}

impl NativeCallbackOriginal {
    pub fn matches_original(&self, row: &Instance, storage: &Storage) -> anyhow::Result<bool> {
        row.ensure_startable()?;
        if !row.is_structured() || row.terminal_handoff.is_some() {
            return Ok(false);
        }
        if !self.attempt.allows_effects() || !self.attempt.matches_physical_source(row, storage)? {
            return Ok(false);
        }
        let pending = self.attempt.matches_pending_source(row, storage)?;
        let applied = self.postimage.get().is_some_and(|postimage| {
            postimage.attempt_id == self.attempt.id
                && postimage.context == self.attempt.context
                && postimage.choice.matches(row)
                && row.acp_establishment
                    == Some(AcpEstablishment::Applied {
                        attempt_id: self.attempt.id,
                    })
        });
        Ok(pending || applied)
    }

    pub fn check_owner(
        &self,
        registry: &crate::process::worker_registry::RegistryGuard<'_>,
    ) -> anyhow::Result<()> {
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            registry.stop()?.is_none()
                && self.owner.birth_fingerprint.is_some()
                && self.owner.owns_record(&record)
                && record.source_profile.as_deref() == Some(self.attempt.profile.as_str())
                && crate::process::process_birth_identity(self.owner.pid)?
                    .map(|birth| crate::process::process_birth_fingerprint(&birth))
                    == self.owner.birth_fingerprint,
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct NativeConstructorObservation {
    original: std::sync::Arc<NativeCallbackOriginal>,
    fence: std::sync::Arc<crate::session::NativeInputFence>,
    origin: crate::acp::state::NativeEventOrigin,
    autonomous: Option<NativeAutonomousConstructor>,
}

impl NativeConstructorObservation {
    pub fn capture(
        original: std::sync::Arc<NativeCallbackOriginal>,
        context: NativeEventContext,
        fence: std::sync::Arc<crate::session::NativeInputFence>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        anyhow::ensure!(
            context == original.attempt.context,
            EstablishmentRefusal::Superseded
        );
        let origin = crate::acp::state::NativeEventOrigin::owned_attempt(
            &original.attempt,
            Some(original.owner),
        )
        .ok_or(EstablishmentRefusal::Unconfirmed)?;
        Ok(std::sync::Arc::new(Self {
            original,
            fence,
            origin,
            autonomous: None,
        }))
    }

    pub fn for_autonomous(
        &self,
        stamp: NativeSessionStamp,
        root_session_id: agent_client_protocol::v1::schema::SessionId,
        projection: std::sync::Weak<crate::acp::event_sender::ProjectionState>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        anyhow::ensure!(
            stamp.context == self.original.attempt.context
                && stamp.generation == self.original.attempt.generation,
            EstablishmentRefusal::Superseded
        );
        Ok(std::sync::Arc::new(Self {
            original: std::sync::Arc::clone(&self.original),
            fence: std::sync::Arc::clone(&self.fence),
            origin: self.origin,
            autonomous: Some(NativeAutonomousConstructor {
                stamp,
                root_session_id,
                projection,
            }),
        }))
    }

    pub fn origin(&self) -> crate::acp::state::NativeEventOrigin {
        self.origin
    }

    pub fn try_publication_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.lock_publication_guard(true)
    }

    pub fn publication_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.lock_publication_guard(false)
    }

    fn lock_publication_guard(
        &self,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        let (native, ()) = self
            .fence
            .lock_observation_project(
                |row, storage| {
                    row.ensure_startable()?;
                    anyhow::ensure!(
                        !matches!(
                            row.status,
                            crate::session::Status::Stopped | crate::session::Status::Deleting
                        ) && row.terminal_handoff.is_none()
                            && self.original.attempt.generation == row.lifecycle_generation
                            && self.original.attempt.context
                                == NativeEventContext::capture(row, storage)?
                            && self.original.matches_original(row, storage)?,
                        EstablishmentRefusal::Superseded
                    );
                    if let Some(autonomous) = &self.autonomous {
                        let projection = autonomous
                            .projection
                            .upgrade()
                            .ok_or(EstablishmentRefusal::Unconfirmed)?;
                        let receipt = projection
                            .autonomous_receipt(self.origin, autonomous.root_session_id.0.as_ref())
                            .ok_or(EstablishmentRefusal::Unconfirmed)?;
                        let postimage = self
                            .original
                            .postimage
                            .get()
                            .ok_or(EstablishmentRefusal::Unconfirmed)?;
                        anyhow::ensure!(
                            NativeSessionPermission::capture_stamp(
                                &receipt, postimage, row, storage,
                            )? == autonomous.stamp,
                            EstablishmentRefusal::Superseded
                        );
                    }
                    Ok(())
                },
                nonblocking,
            )?
            .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let registry =
            crate::process::worker_registry::try_registry_lock(&self.original.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?;
        self.original.check_owner(&registry)?;
        Ok((native, registry))
    }
}

#[derive(Debug)]
struct NativeAutonomousConstructor {
    stamp: NativeSessionStamp,
    root_session_id: agent_client_protocol::v1::schema::SessionId,
    projection: std::sync::Weak<crate::acp::event_sender::ProjectionState>,
}

#[derive(Debug, Clone)]
struct NativeCallbackContext {
    original: std::sync::Arc<NativeCallbackOriginal>,
    stamp: Option<NativeSessionStamp>,
    original_stamp: Option<OriginalRequestStamp>,
    parent_session_id: Option<std::sync::Arc<str>>,
    target_session_id: Option<std::sync::Arc<str>>,
    fence: std::sync::Arc<crate::session::NativeInputFence>,
}

#[derive(Clone, Copy)]
enum CallbackUse {
    Current,
    CurrentAnswer,
    OriginalAnswer,
    OriginalDecision,
    OriginalIo,
    OwnedResource,
}

impl NativeCallbackContext {
    fn guard(
        &self,
        purpose: CallbackUse,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        let current = matches!(purpose, CallbackUse::Current | CallbackUse::CurrentAnswer);
        let answer = matches!(
            purpose,
            CallbackUse::CurrentAnswer | CallbackUse::OriginalAnswer
        );
        let new_io = matches!(purpose, CallbackUse::OriginalIo);
        let original_decision = matches!(
            purpose,
            CallbackUse::OriginalDecision | CallbackUse::OriginalAnswer
        );
        let project = |row: &Instance, storage: &Storage| {
            anyhow::ensure!(
                self.original.matches_original(row, storage)?,
                EstablishmentRefusal::Superseded
            );
            // An answer owns an existing question, not a new effect at the
            // current generation. Compare its context at the captured generation.
            let matches_stamp = |context, generation, profile_identity| -> anyhow::Result<bool> {
                Ok((generation == row.lifecycle_generation
                    || (answer
                        && generation < row.lifecycle_generation
                        && !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())))
                    && profile_identity == storage.bound_profile_identity()?
                    && context
                        == NativeEventContext::capture_identity(
                            &row.id,
                            row.created_at,
                            generation,
                            storage,
                        )?)
            };
            if original_decision {
                let stamp = self
                    .original_stamp
                    .ok_or(EstablishmentRefusal::Unconfirmed)?;
                anyhow::ensure!(
                    stamp.attempt_id == self.original.attempt.id
                        && matches_stamp(stamp.context, stamp.generation, stamp.profile_identity)?
                        && !matches!(
                            row.status,
                            crate::session::Status::Stopped | crate::session::Status::Deleting
                        ),
                    EstablishmentRefusal::Superseded
                );
                // A New callback does not select an id. A Load decision remains
                // bound to its observed parent, including a registered child target.
                if let (EstablishmentTarget::Load { session_id, .. }, Some(reported)) = (
                    &self.original.attempt.target,
                    self.parent_session_id.as_deref(),
                ) {
                    anyhow::ensure!(session_id == reported, EstablishmentRefusal::Superseded);
                }
            }
            if new_io {
                anyhow::ensure!(
                    self.target_session_id
                        .as_deref()
                        .is_some_and(|sid| !sid.is_empty()),
                    EstablishmentRefusal::Unconfirmed
                );
                anyhow::ensure!(
                    self.parent_session_id
                        .as_ref()
                        .is_none_or(|parent| self.target_session_id.as_ref() == Some(parent)),
                    EstablishmentRefusal::Superseded
                );
            }
            if let (true, Some(postimage), Some(session_id)) = (
                current || new_io,
                self.original.postimage.get(),
                if new_io {
                    self.target_session_id.as_deref()
                } else {
                    self.parent_session_id.as_deref()
                },
            ) {
                anyhow::ensure!(
                    postimage.choice.acp_session_id.as_deref() == Some(session_id),
                    EstablishmentRefusal::Superseded
                );
            }
            if current || new_io {
                anyhow::ensure!(
                    !matches!(
                        row.status,
                        crate::session::Status::Stopped | crate::session::Status::Deleting
                    ),
                    EstablishmentRefusal::Superseded
                );
            }
            if current {
                anyhow::ensure!(
                    row.acp_establishment
                        == Some(AcpEstablishment::Applied {
                            attempt_id: self.original.attempt.id,
                        }),
                    EstablishmentRefusal::Unconfirmed
                );
                let stamp = self.stamp.ok_or(EstablishmentRefusal::Unconfirmed)?;
                anyhow::ensure!(
                    matches_stamp(stamp.context, stamp.generation, stamp.profile_identity)?,
                    EstablishmentRefusal::Superseded
                );
            }
            Ok(())
        };
        let (native, ()) = match purpose {
            CallbackUse::Current | CallbackUse::OriginalDecision => {
                self.fence.lock_observation_project(project, nonblocking)?
            }
            CallbackUse::OriginalIo | CallbackUse::CurrentAnswer | CallbackUse::OriginalAnswer
                if !nonblocking =>
            {
                self.fence.lock_original_history_project(project)?
            }
            CallbackUse::OriginalIo
            | CallbackUse::OwnedResource
            | CallbackUse::CurrentAnswer
            | CallbackUse::OriginalAnswer => {
                self.fence.try_lock_original_history_project(project)?
            }
        }
        .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let registry =
            crate::process::worker_registry::try_registry_lock(&self.original.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?;
        self.original.check_owner(&registry)?;
        Ok((native, registry))
    }
}

impl NativeRequestContext {
    pub fn new(
        scope: NativeRequestScope,
        receipt: Option<std::sync::Arc<NativeEstablishmentReceipt>>,
    ) -> Self {
        Self {
            scope,
            receipt,
            observation: None,
            callback: None,
            stop_terminal: None,
        }
    }

    pub fn session_observation(
        receipt: std::sync::Arc<NativeEstablishmentReceipt>,
        original: std::sync::Arc<EstablishmentPostimage>,
        stamp: NativeSessionStamp,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            original.as_ref() == &receipt.postimage(receipt.attempt.context)?,
            EstablishmentRefusal::Unconfirmed
        );
        let permission = NativeSessionPermission::from_stamp(&receipt, &original, stamp)?;
        let fence = crate::session::NativeInputFence::capture_route(
            &receipt.attempt.profile,
            &receipt.attempt.session_id,
            receipt.attempt.created_at,
            stamp.generation,
            false,
            Some(stamp.profile_identity),
        )?;
        Ok(Self {
            scope: NativeRequestScope::Session {
                permission: std::sync::Arc::new(permission),
            },
            receipt: Some(receipt),
            observation: Some(NativeSessionEffectCache { fence, original }),
            callback: None,
            stop_terminal: None,
        })
    }

    fn observation_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
        cache: &NativeSessionEffectCache,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        let NativeRequestScope::Session { permission } = &self.scope else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        let (native, ()) = cache
            .fence
            .lock_observation_project(
                |row, storage| {
                    NativeSessionPermission::admit_row(row)?;
                    anyhow::ensure!(
                        permission.owner == receipt.owner
                            && permission.generation == row.lifecycle_generation
                            && permission.profile_identity == storage.bound_profile_identity()?
                            && permission.postimage.attempt_id == receipt.attempt.id
                            && permission.postimage.context
                                == NativeEventContext::capture(row, storage)?
                            && permission.postimage.choice == cache.original.choice
                            && permission.postimage.choice.matches(row)
                            && receipt.attempt.matches_physical_source(row, storage)?,
                        EstablishmentRefusal::Superseded
                    );
                    Ok(())
                },
                nonblocking,
            )?
            .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let registry =
            crate::process::worker_registry::try_registry_lock(&receipt.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?;
        NativeSessionPermission::check_stamp_owner(receipt, &registry)?;
        Ok((native, registry))
    }

    /// Only the authenticated reverse ticket may call this constructor.
    pub fn callback(
        original: std::sync::Arc<NativeCallbackOriginal>,
        stamp: Option<NativeSessionStamp>,
        original_stamp: Option<OriginalRequestStamp>,
        parent_session_id: Option<std::sync::Arc<str>>,
        target_session_id: Option<std::sync::Arc<str>>,
    ) -> anyhow::Result<Self> {
        let fence = crate::session::NativeInputFence::capture_route(
            &original.attempt.profile,
            &original.attempt.session_id,
            original.attempt.created_at,
            stamp
                .map(|stamp| stamp.generation)
                .or_else(|| original_stamp.map(|stamp| stamp.generation))
                .unwrap_or(original.attempt.generation),
            false,
            stamp
                .map(|stamp| stamp.profile_identity)
                .or_else(|| original_stamp.map(|stamp| stamp.profile_identity)),
        )?;
        anyhow::ensure!(
            !(stamp.is_some() && original_stamp.is_some()),
            EstablishmentRefusal::Unconfirmed
        );
        Ok(Self {
            // This wire value alone deliberately grants no native input.
            scope: NativeRequestScope::Observation,
            receipt: None,
            observation: None,
            callback: Some(NativeCallbackContext {
                original,
                stamp,
                original_stamp,
                parent_session_id,
                target_session_id,
                fence,
            }),
            stop_terminal: None,
        })
    }

    pub fn try_owned_resource_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.callback
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?
            .guard(CallbackUse::OwnedResource, true)
    }

    pub fn original_io_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.callback
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?
            .guard(CallbackUse::OriginalIo, false)
    }

    pub fn try_original_io_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.callback
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?
            .guard(CallbackUse::OriginalIo, true)
    }

    pub fn is_original_decision(&self) -> bool {
        self.callback
            .as_ref()
            .is_some_and(|callback| callback.original_stamp.is_some())
    }

    pub fn try_decision_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        self.decision_guard(true)
    }

    pub fn decision_guard(
        &self,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        let callback = self
            .callback
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let purpose = if callback.original_stamp.is_some() {
            CallbackUse::OriginalAnswer
        } else {
            CallbackUse::CurrentAnswer
        };
        callback.guard(purpose, nonblocking)
    }

    pub(super) fn decision_publication_guard(
        &self,
        nonblocking: bool,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        let callback = self
            .callback
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let purpose = if callback.original_stamp.is_some() {
            CallbackUse::OriginalDecision
        } else {
            CallbackUse::Current
        };
        callback.guard(purpose, nonblocking)
    }

    pub fn same_callback_source(&self, other: &Self) -> bool {
        match (&self.callback, &other.callback) {
            (Some(left), Some(right)) => {
                left.original.attempt.same_source(&right.original.attempt)
                    && left.original.owner == right.original.owner
                    && left.original.store == right.original.store
                    && left
                        .original
                        .store
                        .as_ref()
                        .and_then(|binding| binding.exported_default_store.as_ref())
                        == right
                            .original
                            .store
                            .as_ref()
                            .and_then(|binding| binding.exported_default_store.as_ref())
                    && left.parent_session_id == right.parent_session_id
                    && left.target_session_id == right.target_session_id
            }
            _ => false,
        }
    }

    pub fn effect_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        if let Some(callback) = &self.callback {
            return callback.guard(CallbackUse::Current, false);
        }
        let receipt = self
            .receipt
            .as_deref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if let Some(cache) = &self.observation {
            return self.observation_guard(receipt, cache, false);
        }
        self.scope.effect_guard(receipt)
    }

    /// The new command still needs current permission at its wire boundary.
    /// Match it to the admitted turn without requiring its older row generation.
    pub(crate) fn continues_turn(&self, original: &Self) -> bool {
        let (
            NativeRequestScope::Operation {
                permission: command,
            },
            NativeRequestScope::Operation { permission: turn },
            Some(command_receipt),
            Some(turn_receipt),
        ) = (
            &self.scope,
            &original.scope,
            &self.receipt,
            &original.receipt,
        )
        else {
            return false;
        };
        let command = &command.session;
        let turn = &turn.session;
        command.generation >= turn.generation
            && command.owner == turn.owner
            && command.profile_identity == turn.profile_identity
            && command.postimage.attempt_id == turn.postimage.attempt_id
            && command.postimage.choice == turn.postimage.choice
            && command_receipt.attempt.same_source(&turn_receipt.attempt)
            && command_receipt.same_store(turn_receipt.store.as_ref())
    }

    /// Check custody of the same selected turn after an accepted stop write.
    /// This does not authorize issuing an operation at a stale generation.
    pub(crate) fn try_turn_continuation_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        let NativeRequestScope::Operation { permission } = &self.scope else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        let receipt = self
            .receipt
            .as_deref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        permission
            .session
            .lock_effect_guard(receipt, true, true)
            .map(|(guard, _, _)| guard)
    }

    /// Bind one host terminal to the exact local turn after Stop was submitted.
    /// The frozen operation scope still governs all wire writes.
    pub(super) fn with_submitted_stop_terminal(
        mut self,
        original: &Self,
        claim: std::sync::Arc<super::acp_client::lifecycle::TerminalClaim>,
        epoch: u64,
    ) -> Option<Self> {
        let prompt = original.correlation()?;
        if !self.continues_turn(original) || self.correlation()? == prompt {
            return None;
        }
        self.stop_terminal = Some(std::sync::Arc::new(SubmittedStopTerminal {
            claim,
            epoch,
            prompt,
        }));
        Some(self)
    }

    pub(super) fn is_submitted_stop_terminal(&self) -> bool {
        self.stop_terminal.is_some()
    }

    /// A host terminal may follow its unchanged turn across an auxiliary
    /// generation. The drain keeps both exclusions through the durable append.
    pub(super) fn stop_terminal_guard(
        &self,
        nonblocking: bool,
    ) -> anyhow::Result<StopTerminalGuard<'_>> {
        let terminal = self
            .stop_terminal
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let NativeRequestScope::Operation { permission } = &self.scope else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        let receipt = self
            .receipt
            .as_deref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let original = self.origin().ok_or(EstablishmentRefusal::Unconfirmed)?;
        let (effect, context, generation) =
            permission
                .session
                .lock_effect_guard(receipt, nonblocking, true)?;
        anyhow::ensure!(
            terminal.claim.claimed_turn() == Some(terminal.epoch),
            EstablishmentRefusal::Superseded
        );
        Ok(StopTerminalGuard {
            _effect: effect,
            origin: super::state::NativeEventOrigin {
                context,
                generation,
                ..original
            },
            prompt: terminal.prompt,
        })
    }

    pub fn try_effect_guard(
        &self,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'_>,
    )> {
        if let Some(callback) = &self.callback {
            return callback.guard(CallbackUse::Current, true);
        }
        let receipt = self
            .receipt
            .as_deref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if let Some(cache) = &self.observation {
            return self.observation_guard(receipt, cache, true);
        }
        self.scope.try_effect_guard(receipt)
    }

    pub fn with_original_evidence(
        &self,
        receipt: std::sync::Arc<NativeEstablishmentReceipt>,
    ) -> anyhow::Result<Self> {
        let NativeRequestScope::Original {
            attempt,
            owner,
            store,
            ..
        } = &self.scope
        else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        anyhow::ensure!(
            attempt.as_ref() == receipt.attempt.as_ref()
                && *owner == receipt.owner
                && receipt.same_store(store.as_deref())
                && receipt.session_id().is_some_and(|sid| !sid.is_empty())
                && receipt.replay.closed
                && !receipt.replay.lost,
            EstablishmentRefusal::Unconfirmed
        );
        Ok(Self::new(self.scope.clone(), Some(receipt)))
    }

    pub fn correlation(&self) -> Option<NativeOperationCorrelation> {
        self.scope.correlation()
    }

    pub fn has_current_callback(&self) -> bool {
        self.callback
            .as_ref()
            .is_some_and(|callback| callback.stamp.is_some())
    }

    pub fn origin(&self) -> Option<crate::acp::state::NativeEventOrigin> {
        if let Some(callback) = &self.callback {
            return crate::acp::state::NativeEventOrigin::owned_attempt(
                &callback.original.attempt,
                Some(callback.original.owner),
            );
        }
        self.scope.origin(self.receipt.as_deref())
    }
}

/// A resource START permission captured for that purpose at Native framing.
/// This is not a callback ticket, public scope, or originating user operation.
#[derive(Debug, Clone)]
pub struct NativeResourceStartContext {
    context: std::sync::Arc<NativeRequestContext>,
    session_id: agent_client_protocol::v1::schema::SessionId,
}

impl NativeResourceStartContext {
    pub fn from_frame(
        context: std::sync::Arc<NativeRequestContext>,
        session_id: agent_client_protocol::v1::schema::SessionId,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            matches!(&context.scope, NativeRequestScope::Session { .. })
                && context.observation.is_some()
                && context
                    .receipt
                    .as_deref()
                    .and_then(NativeEstablishmentReceipt::session_id)
                    == Some(session_id.0.as_ref()),
            EstablishmentRefusal::Unconfirmed
        );
        Ok(Self {
            context,
            session_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeResourceLocation {
    Host,
    Container { runtime: String, container: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkflowSelector {
    pub run_id: String,
    pub transcript_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeResourceSelector {
    Agent {
        agent_id: String,
        tool_call_id: String,
        output_file: String,
        source: NativeResourceLocation,
    },
    Task {
        task_id: String,
        tool_call_id: Option<String>,
        session_id: String,
        claude_home: std::path::PathBuf,
        workflow: Option<NativeWorkflowSelector>,
    },
    WorkflowChild {
        parent_allocation: Uuid,
        run_id: String,
        task_id: String,
        agent_id: String,
        output_file: String,
        source: NativeResourceLocation,
    },
}

/// Durable private evidence of one genuinely admitted tracking allocation.
/// Payload paths never enter public frame metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeResourceWitness {
    pub allocation: Uuid,
    pub selector: std::sync::Arc<NativeResourceSelector>,
    pub origin: crate::acp::state::NativeEventOrigin,
    pub profile: String,
    pub session_id: String,
    pub created_at: crate::time::Timestamp,
    pub native_session_id: agent_client_protocol::v1::schema::SessionId,
    pub postimage: std::sync::Arc<EstablishmentPostimage>,
    pub admitted: NativeSessionStamp,
}

impl NativeResourceWitness {
    pub fn matches_agent_launch(
        &self,
        agent: &str,
        tool: &str,
        path: &str,
        workflow_run: Option<&str>,
    ) -> bool {
        match self.selector.as_ref() {
            NativeResourceSelector::Agent {
                agent_id,
                tool_call_id,
                output_file,
                ..
            } => agent_id == agent && tool_call_id == tool && output_file == path,
            NativeResourceSelector::WorkflowChild {
                agent_id,
                output_file,
                run_id,
                ..
            } => agent_id == agent && output_file == path && workflow_run == Some(run_id.as_str()),
            _ => false,
        }
    }

    pub fn matches_task_launch(
        &self,
        task: &str,
        tool: Option<&str>,
        workflow: Option<&crate::acp::state::WorkflowLaunch>,
    ) -> bool {
        match self.selector.as_ref() {
            NativeResourceSelector::Task {
                task_id,
                tool_call_id,
                session_id,
                workflow: selected,
                ..
            } => {
                task_id == task
                    && tool_call_id.as_deref() == tool
                    && session_id == self.native_session_id.0.as_ref()
                    && match (selected, workflow) {
                        (None, None) => true,
                        (Some(selected), Some(workflow)) => {
                            selected.run_id == workflow.run_id
                                && selected.transcript_dir == workflow.transcript_dir
                        }
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
enum NativeResourceSource {
    Current(std::sync::Arc<NativeResourceStartContext>),
    Original(std::sync::Arc<NativeResourceWitness>),
}

/// Lives in the existing tracking allocation, not another resource registry.
#[derive(Debug)]
pub struct NativeResourceAuthority {
    witness: Option<std::sync::Arc<NativeResourceWitness>>,
    selector: std::sync::Arc<NativeResourceSelector>,
    source: NativeResourceSource,
    fence: std::sync::Arc<crate::session::NativeInputFence>,
    started: std::sync::atomic::AtomicBool,
    workflow_root: std::sync::OnceLock<std::path::PathBuf>,
}

impl NativeResourceAuthority {
    pub fn start(
        start: std::sync::Arc<NativeResourceStartContext>,
        selector: NativeResourceSelector,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        let NativeRequestScope::Session { .. } = &start.context.scope else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        let cache = start
            .context
            .observation
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if let NativeResourceSelector::Task { session_id, .. } = &selector {
            anyhow::ensure!(
                session_id == start.session_id.0.as_ref(),
                EstablishmentRefusal::Superseded
            );
        }
        Ok(std::sync::Arc::new(Self {
            witness: None,
            selector: std::sync::Arc::new(selector),
            source: NativeResourceSource::Current(start.clone()),
            fence: std::sync::Arc::clone(&cache.fence),
            started: std::sync::atomic::AtomicBool::new(false),
            workflow_root: std::sync::OnceLock::new(),
        }))
    }

    /// Called at the existing map's real tracking-allocation insertion.
    /// Adoption retains the original logical resource ID, not a new operation.
    pub fn for_tracking_allocation(
        self: &std::sync::Arc<Self>,
        allocation: Uuid,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        if self.witness.is_some() {
            return Ok(std::sync::Arc::clone(self));
        }
        let witness = match &self.source {
            NativeResourceSource::Current(start) => {
                let NativeRequestScope::Session { permission } = &start.context.scope else {
                    anyhow::bail!(EstablishmentRefusal::Unconfirmed);
                };
                let receipt = start
                    .context
                    .receipt
                    .as_deref()
                    .ok_or(EstablishmentRefusal::Unconfirmed)?;
                let cache = start
                    .context
                    .observation
                    .as_ref()
                    .ok_or(EstablishmentRefusal::Unconfirmed)?;
                NativeResourceWitness {
                    allocation,
                    selector: std::sync::Arc::clone(&self.selector),
                    origin: crate::acp::state::NativeEventOrigin::owned_attempt(
                        &receipt.attempt,
                        Some(receipt.owner),
                    )
                    .ok_or(EstablishmentRefusal::Unconfirmed)?,
                    profile: receipt.attempt.profile.clone(),
                    session_id: receipt.attempt.session_id.clone(),
                    created_at: receipt.attempt.created_at,
                    native_session_id: start.session_id.clone(),
                    postimage: std::sync::Arc::clone(&cache.original),
                    admitted: NativeSessionStamp {
                        context: permission.postimage.context,
                        generation: permission.generation,
                        profile_identity: permission.profile_identity,
                    },
                }
            }
            NativeResourceSource::Original(parent) => NativeResourceWitness {
                allocation,
                selector: std::sync::Arc::clone(&self.selector),
                origin: parent.origin,
                profile: parent.profile.clone(),
                session_id: parent.session_id.clone(),
                created_at: parent.created_at,
                native_session_id: parent.native_session_id.clone(),
                postimage: std::sync::Arc::clone(&parent.postimage),
                admitted: parent.admitted,
            },
        };
        Ok(std::sync::Arc::new(Self {
            witness: Some(std::sync::Arc::new(witness)),
            selector: std::sync::Arc::clone(&self.selector),
            source: self.source.clone(),
            fence: std::sync::Arc::clone(&self.fence),
            started: std::sync::atomic::AtomicBool::new(
                self.started.load(std::sync::atomic::Ordering::Acquire),
            ),
            workflow_root: std::sync::OnceLock::new(),
        }))
    }

    pub fn adopt(
        witness: std::sync::Arc<NativeResourceWitness>,
        receipt: &NativeEstablishmentReceipt,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        anyhow::ensure!(
            crate::acp::state::NativeEventOrigin::owned_attempt(
                &receipt.attempt,
                Some(receipt.owner)
            ) == Some(witness.origin)
                && receipt.attempt.profile == witness.profile
                && receipt.attempt.session_id == witness.session_id
                && receipt.attempt.created_at == witness.created_at
                && receipt.session_id() == Some(witness.native_session_id.0.as_ref())
                && receipt.replay.closed
                && !receipt.replay.lost
                && witness.postimage.as_ref() == &receipt.postimage(witness.origin.context)?,
            EstablishmentRefusal::Unconfirmed
        );
        let fence = crate::session::NativeInputFence::capture_route(
            &witness.profile,
            &witness.session_id,
            witness.created_at,
            witness.admitted.generation,
            false,
            Some(witness.admitted.profile_identity),
        )?;
        Ok(std::sync::Arc::new(Self {
            selector: std::sync::Arc::clone(&witness.selector),
            source: NativeResourceSource::Original(std::sync::Arc::clone(&witness)),
            witness: Some(witness),
            fence,
            started: std::sync::atomic::AtomicBool::new(true),
            workflow_root: std::sync::OnceLock::new(),
        }))
    }

    pub fn selector(&self) -> &NativeResourceSelector {
        &self.selector
    }

    pub fn same_resource(&self, other: &Self) -> bool {
        let identity = |authority: &Self| {
            authority
                .witness
                .as_ref()
                .map(|witness| witness.origin)
                .or_else(|| match &authority.source {
                    NativeResourceSource::Current(start) => {
                        start.context.receipt.as_deref().and_then(|receipt| {
                            crate::acp::state::NativeEventOrigin::owned_attempt(
                                &receipt.attempt,
                                Some(receipt.owner),
                            )
                        })
                    }
                    NativeResourceSource::Original(parent) => Some(parent.origin),
                })
        };
        self.selector == other.selector && identity(self) == identity(other)
    }

    pub fn witness(&self) -> Option<std::sync::Arc<NativeResourceWitness>> {
        if self.started.load(std::sync::atomic::Ordering::Acquire) {
            self.witness.clone()
        } else {
            None
        }
    }

    fn original_guard(
        &self,
    ) -> anyhow::Result<(
        crate::process::worker_registry::RegistryGuard<'_>,
        crate::session::StorageFlock,
    )> {
        let witness = self
            .witness
            .as_deref()
            .or_else(|| match &self.source {
                NativeResourceSource::Original(parent) => Some(parent.as_ref()),
                NativeResourceSource::Current(_) => None,
            })
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let (native, ()) = self
            .fence
            .lock_original_history_project(|row, storage| {
                row.ensure_startable()?;
                anyhow::ensure!(
                    row.is_structured()
                        && row.terminal_handoff.is_none()
                        && witness.origin.same_physical_row(row, storage)?
                        && witness.postimage.context == witness.origin.context
                        && witness.postimage.attempt_id == witness.origin.attempt_id
                        && witness.postimage.choice.matches(row)
                        && row.acp_establishment
                            == Some(AcpEstablishment::Applied {
                                attempt_id: witness.origin.attempt_id,
                            }),
                    EstablishmentRefusal::Superseded
                );
                Ok(())
            })?
            .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let owner = witness
            .origin
            .owner
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let registry = crate::process::worker_registry::try_registry_lock(&witness.session_id)?
            .ok_or(crate::process::worker_registry::RegistryBusy)?;
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            registry.stop()?.is_none()
                && owner.birth_fingerprint.is_some()
                && owner.owns_record(&record)
                && record.source_profile.as_deref() == Some(witness.profile.as_str())
                && crate::process::process_birth_identity(owner.pid)?
                    .map(|birth| crate::process::process_birth_fingerprint(&birth))
                    == owner.birth_fingerprint,
            EstablishmentRefusal::Superseded
        );
        // Tuple fields drop in order. Keep lifecycle locked until the
        // registry is free so a waiting reader cannot spuriously see it busy.
        Ok((registry, native))
    }

    /// Guard actual tracking-state insertion too, without pretending IO began.
    /// Hold native exclusions before the existing allocation-map lock.
    pub fn admit_tracking<T>(
        &self,
        insert: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _guard = match &self.source {
            NativeResourceSource::Current(start)
                if !self.started.load(std::sync::atomic::Ordering::Acquire) =>
            {
                let (native, registry) = start.context.try_effect_guard()?;
                (registry, native)
            }
            _ => self.original_guard()?,
        };
        insert()
    }

    /// Invoke inside real blocking IO or at actual container command spawn.
    /// Only successful execution of that effect establishes Original custody.
    pub fn with_read<T>(&self, effect: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.witness
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let already_owned = self.started.load(std::sync::atomic::Ordering::Acquire);
        let _guard = if already_owned {
            self.original_guard()?
        } else {
            match &self.source {
                NativeResourceSource::Original(_) => self.original_guard()?,
                NativeResourceSource::Current(start) => match start.context.effect_guard() {
                    Ok((native, registry)) => (registry, native),
                    Err(_) if self.started.load(std::sync::atomic::Ordering::Acquire) => {
                        self.original_guard()?
                    }
                    Err(error) => return Err(error),
                },
            }
        };
        let result = effect()?;
        self.started
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(result)
    }

    pub fn bind_workflow_root(&self, root: &std::path::Path) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(
                self.selector(),
                NativeResourceSelector::Task {
                    workflow: Some(_),
                    ..
                }
            ) && self.witness().is_some(),
            EstablishmentRefusal::Unconfirmed
        );
        if let Some(existing) = self.workflow_root.get() {
            anyhow::ensure!(existing == root, EstablishmentRefusal::Superseded);
        } else {
            self.workflow_root
                .set(root.to_path_buf())
                .map_err(|_| EstablishmentRefusal::Superseded)?;
        }
        Ok(())
    }

    /// Derive a bounded read-only child of the already-owned workflow journal.
    pub fn workflow_child(
        &self,
        agent_id: &str,
        output_file: &std::path::Path,
        retained: Option<std::sync::Arc<NativeResourceWitness>>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        let parent = self.witness().ok_or(EstablishmentRefusal::Unconfirmed)?;
        let NativeResourceSelector::Task {
            task_id,
            workflow: Some(workflow),
            ..
        } = self.selector()
        else {
            anyhow::bail!(EstablishmentRefusal::Unconfirmed);
        };
        let root = self
            .workflow_root
            .get()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        anyhow::ensure!(
            output_file.parent() == Some(root.as_path())
                && output_file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix("agent-"))
                    .and_then(|name| name.strip_suffix(".jsonl"))
                    == Some(agent_id),
            EstablishmentRefusal::Superseded
        );
        let output_path = output_file
            .to_str()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let selector = if let Some(witness) = retained.as_ref() {
            let same_selector = matches!(witness.selector.as_ref(),
                NativeResourceSelector::WorkflowChild {
                    parent_allocation, run_id, task_id: selected_task, agent_id: selected_agent,
                    output_file: selected_path, source: NativeResourceLocation::Host,
                } if *parent_allocation == parent.allocation && run_id == &workflow.run_id
                    && selected_task == task_id && selected_agent == agent_id
                    && selected_path == output_path);
            anyhow::ensure!(
                witness.allocation != parent.allocation
                    && same_selector
                    && witness.origin == parent.origin
                    && witness.profile == parent.profile
                    && witness.session_id == parent.session_id
                    && witness.created_at == parent.created_at
                    && witness.native_session_id == parent.native_session_id
                    && witness.postimage == parent.postimage
                    && witness.admitted == parent.admitted,
                EstablishmentRefusal::Superseded
            );
            std::sync::Arc::clone(&witness.selector)
        } else {
            std::sync::Arc::new(NativeResourceSelector::WorkflowChild {
                parent_allocation: parent.allocation,
                run_id: workflow.run_id.clone(),
                task_id: task_id.clone(),
                agent_id: agent_id.to_string(),
                output_file: output_path.to_string(),
                source: NativeResourceLocation::Host,
            })
        };
        let started = retained.is_some();
        Ok(std::sync::Arc::new(Self {
            witness: retained,
            selector,
            source: NativeResourceSource::Original(parent),
            fence: std::sync::Arc::clone(&self.fence),
            started: std::sync::atomic::AtomicBool::new(started),
            workflow_root: std::sync::OnceLock::new(),
        }))
    }

    pub fn check_transcript(
        &self,
        source: &crate::acp::background_agent::TranscriptSource,
        path: &str,
    ) -> anyhow::Result<()> {
        let (expected, location) = match self.selector() {
            NativeResourceSelector::Agent {
                output_file,
                source,
                ..
            }
            | NativeResourceSelector::WorkflowChild {
                output_file,
                source,
                ..
            } => (output_file, source),
            NativeResourceSelector::Task { .. } => anyhow::bail!(EstablishmentRefusal::Superseded),
        };
        let same_source = match (location, source) {
            (
                NativeResourceLocation::Host,
                crate::acp::background_agent::TranscriptSource::Host,
            ) => true,
            (
                NativeResourceLocation::Container { runtime, container },
                crate::acp::background_agent::TranscriptSource::Container {
                    runtime: actual_runtime,
                    container: actual_container,
                },
            ) => {
                runtime.as_bytes() == actual_runtime.as_bytes()
                    && container.as_bytes() == actual_container.as_bytes()
            }
            _ => false,
        };
        anyhow::ensure!(
            same_source && expected == path,
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }

    pub fn progress_sender(
        &self,
        events: &crate::acp::event_sender::EventSender,
    ) -> crate::acp::event_sender::EventSender {
        if !self.started.load(std::sync::atomic::Ordering::Acquire) {
            return events.with_metadata(crate::acp::event_sender::EventMetadata::history());
        }
        let Some(witness) = self.witness.as_deref() else {
            return events.with_metadata(crate::acp::event_sender::EventMetadata::history());
        };
        events.with_resource_reference(witness)
    }

    pub fn start_sender(
        &self,
        events: &crate::acp::event_sender::EventSender,
    ) -> crate::acp::event_sender::EventSender {
        match self.witness() {
            Some(witness) => events.with_resource_witness(witness),
            None => events.with_metadata(crate::acp::event_sender::EventMetadata::history()),
        }
    }
}

impl NativeSessionPermission {
    pub fn capture(
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
        owner: &crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> anyhow::Result<Self> {
        Self::admit_row(row)?;
        Ok(Self {
            postimage: receipt.current_applied_postimage(row, storage, owner)?,
            generation: row.lifecycle_generation,
            profile_identity: storage.bound_profile_identity()?,
            owner: *owner,
        })
    }

    pub fn capture_stamp(
        receipt: &NativeEstablishmentReceipt,
        postimage: &EstablishmentPostimage,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<NativeSessionStamp> {
        Self::admit_row(row)?;
        anyhow::ensure!(
            receipt.attempt.producer.is_some()
                && receipt.owner.birth_fingerprint.is_some()
                && receipt.session_id().is_some_and(|sid| !sid.is_empty())
                && receipt.replay.closed
                && !receipt.replay.lost,
            EstablishmentRefusal::Unconfirmed
        );
        anyhow::ensure!(
            postimage.attempt_id == receipt.attempt.id
                && postimage.context == receipt.attempt.context
                && receipt.attempt.matches_physical_source(row, storage)?
                && postimage.choice.matches(row)
                && row.acp_establishment
                    == Some(AcpEstablishment::Applied {
                        attempt_id: receipt.attempt.id,
                    }),
            EstablishmentRefusal::Superseded
        );
        Ok(NativeSessionStamp {
            context: NativeEventContext::capture(row, storage)?,
            generation: row.lifecycle_generation,
            profile_identity: storage.bound_profile_identity()?,
        })
    }

    /// Reconstruct only from authenticated, pre-queue native observation.
    /// The unchanged original postimage supplies choice, never a current row.
    pub fn from_stamp(
        receipt: &NativeEstablishmentReceipt,
        original: &EstablishmentPostimage,
        stamp: NativeSessionStamp,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            original.attempt_id == receipt.attempt.id
                && original.context == receipt.attempt.context
                && receipt.owner.birth_fingerprint.is_some()
                && receipt.replay.closed
                && !receipt.replay.lost,
            EstablishmentRefusal::Unconfirmed
        );
        let mut postimage = original.clone();
        postimage.context = stamp.context;
        Ok(Self {
            postimage,
            generation: stamp.generation,
            profile_identity: stamp.profile_identity,
            owner: receipt.owner,
        })
    }

    pub fn check_stamp_owner(
        receipt: &NativeEstablishmentReceipt,
        registry: &crate::process::worker_registry::RegistryGuard<'_>,
    ) -> anyhow::Result<()> {
        let owner = receipt.owner;
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            owner.birth_fingerprint.is_some()
                && registry.stop()?.is_none()
                && owner.owns_record(&record)
                && record.source_profile.as_deref() == Some(receipt.attempt.profile.as_str())
                && crate::process::process_birth_identity(owner.pid)?
                    .map(|birth| crate::process::process_birth_fingerprint(&birth))
                    == owner.birth_fingerprint,
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }

    fn admit_row(row: &Instance) -> anyhow::Result<()> {
        row.ensure_startable()?;
        anyhow::ensure!(
            row.is_structured()
                && row.terminal_handoff.is_none()
                && !row.is_idle_dormant()
                && !matches!(
                    row.status,
                    crate::session::Status::Creating
                        | crate::session::Status::Deleting
                        | crate::session::Status::Stopped
                )
                && !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()),
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }

    pub fn matches(
        &self,
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<bool> {
        Self::admit_row(row)?;
        Ok(self
            .matching_context(receipt, row, storage, false)?
            .is_some())
    }

    fn matching_context(
        &self,
        receipt: &NativeEstablishmentReceipt,
        row: &Instance,
        storage: &Storage,
        continue_turn: bool,
    ) -> anyhow::Result<Option<NativeEventContext>> {
        if self.profile_identity != storage.bound_profile_identity()?
            || !(self.generation == row.lifecycle_generation
                || continue_turn && self.generation < row.lifecycle_generation)
        {
            return Ok(None);
        }
        let mut current = receipt.current_applied_postimage(row, storage, &self.owner)?;
        let context = current.context;
        if self.generation < row.lifecycle_generation {
            current.context = NativeEventContext::capture_identity(
                &row.id,
                row.created_at,
                self.generation,
                storage,
            )?;
        }
        Ok((self.postimage == current).then_some(context))
    }

    /// Build the physical route from this permission's frozen generation and
    /// profile identity. Never derive a replacement permission after queueing.
    pub fn effect_fence(
        &self,
        receipt: &NativeEstablishmentReceipt,
    ) -> anyhow::Result<std::sync::Arc<crate::session::NativeInputFence>> {
        let _effect = self.effect_guard(receipt)?;
        crate::session::NativeInputFence::capture_route(
            &receipt.attempt.profile,
            &receipt.attempt.session_id,
            receipt.attempt.created_at,
            self.generation,
            false,
            Some(self.profile_identity),
        )
    }

    /// Synchronous effect boundary. Callers release both guards before awaits.
    pub fn effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.lock_effect_guard(receipt, false, false)
            .map(|(guard, _, _)| guard)
    }

    pub fn try_effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
    ) -> anyhow::Result<(
        crate::session::StorageFlock,
        crate::process::worker_registry::RegistryGuard<'a>,
    )> {
        self.lock_effect_guard(receipt, true, false)
            .map(|(guard, _, _)| guard)
    }

    fn lock_effect_guard<'a>(
        &self,
        receipt: &'a NativeEstablishmentReceipt,
        nonblocking: bool,
        continue_turn: bool,
    ) -> anyhow::Result<(NativeEffectGuard<'a>, NativeEventContext, u64)> {
        let storage = Storage::open_reference(&receipt.attempt.profile)?;
        let native = if nonblocking {
            storage
                .try_acquire_instance_lifecycle_lock(&receipt.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?
        } else {
            storage.acquire_instance_lifecycle_lock(&receipt.attempt.session_id)?
        };
        let row = storage
            .load_instances_complete()?
            .into_iter()
            .find(|row| row.id == receipt.attempt.session_id)
            .ok_or(crate::session::SessionGone)?;
        Self::admit_row(&row)?;
        let context = self
            .matching_context(receipt, &row, &storage, continue_turn)?
            .ok_or(EstablishmentRefusal::Superseded)?;
        let registry =
            crate::process::worker_registry::try_registry_lock(&receipt.attempt.session_id)?
                .ok_or(crate::process::worker_registry::RegistryBusy)?;
        self.check_owner(receipt, &registry)?;
        Ok(((native, registry), context, row.lifecycle_generation))
    }

    fn check_owner(
        &self,
        receipt: &NativeEstablishmentReceipt,
        registry: &crate::process::worker_registry::RegistryGuard<'_>,
    ) -> anyhow::Result<()> {
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            registry.stop()?.is_none()
                && self.owner.owns_record(&record)
                && record.source_profile.as_deref() == Some(receipt.attempt.profile.as_str())
                && crate::process::process_birth_identity(self.owner.pid)?
                    .map(|birth| crate::process::process_birth_fingerprint(&birth))
                    == self.owner.birth_fingerprint,
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }
}

impl EstablishmentPostimage {
    pub fn matches(&self, row: &Instance, storage: &Storage) -> anyhow::Result<bool> {
        Ok(self.context == NativeEventContext::capture(row, storage)?
            && self.choice.matches(row)
            && row.acp_establishment
                == Some(AcpEstablishment::Applied {
                    attempt_id: self.attempt_id,
                }))
    }
}

impl NativeEstablishmentReceipt {
    pub fn session_id(&self) -> Option<&str> {
        match &self.outcome {
            NativeEstablishmentOutcome::Succeeded { session_id } => Some(session_id),
            NativeEstablishmentOutcome::Failed { .. } => None,
        }
    }

    pub fn same_store(&self, other: Option<&crate::session::ExecutionBinding>) -> bool {
        self.store.as_ref() == other
            && self
                .store
                .as_ref()
                .map(|store| store.exported_default_store)
                == other.map(|store| store.exported_default_store)
    }
    /// Verify a current Applied choice from immutable original evidence.
    ///
    /// This pure predicate does not certify the receipt or physical custody.
    /// Callers must also prove the original seal/cache and current owner under
    /// their existing lifecycle and registry exclusions.
    pub fn current_applied_postimage(
        &self,
        row: &Instance,
        storage: &Storage,
        owner: &crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> anyhow::Result<EstablishmentPostimage> {
        anyhow::ensure!(
            self.attempt.producer.is_some()
                && owner.birth_fingerprint.is_some()
                && self.owner == *owner
                && self.session_id().is_some_and(|sid| !sid.is_empty())
                && self.replay.closed
                && !self.replay.lost,
            EstablishmentRefusal::Unconfirmed
        );
        anyhow::ensure!(
            self.attempt.matches_physical_source(row, storage)?,
            EstablishmentRefusal::Superseded
        );
        let postimage = self.postimage(NativeEventContext::capture(row, storage)?)?;
        anyhow::ensure!(
            postimage.matches(row, storage)?,
            EstablishmentRefusal::Superseded
        );
        Ok(postimage)
    }

    pub fn postimage(&self, context: NativeEventContext) -> anyhow::Result<EstablishmentPostimage> {
        let sid = self.session_id().ok_or(EstablishmentRefusal::Unconfirmed)?;
        if let EstablishmentTarget::Load { session_id, .. } = &self.attempt.target {
            anyhow::ensure!(session_id == sid, EstablishmentRefusal::Superseded);
        }
        let mut choice = self.attempt.destination.clone();
        choice.acp_session_id = Some(sid.to_owned());
        choice.fork_pending = None;
        choice.import_pending = None;
        choice.authority = Some(AuthorityKey {
            id: self.attempt.id,
            phase: AuthorityPhase::Applied,
        });
        choice.choice.establish_acp_identity(
            sid,
            self.store.as_ref(),
            choice.sandboxed,
            matches!(self.attempt.target, EstablishmentTarget::Load { .. }),
            self.transcript_shared_with_cli,
        );
        Ok(EstablishmentPostimage {
            attempt_id: self.attempt.id,
            context,
            choice,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EstablishmentRefusal {
    #[error("The agent is still starting. Your messages are saved. Try again in a moment.")]
    FirstStartInProgress,
    #[error(
        "We could not confirm which conversation can receive messages. Open this session in the web dashboard and choose Retry if it is offered, or Start fresh to continue in a new conversation."
    )]
    Unresolved,
    #[error(
        "We could not confirm a saved conversation. Your saved messages are unchanged. Open the web dashboard and choose Start fresh to begin without the earlier context."
    )]
    NoSelection,
    #[error("The conversation changed while this was running. Check the conversation before trying again.")]
    Superseded,
    #[error(
        "We could not confirm the conversation is ready. Check the session before trying again."
    )]
    Unconfirmed,
}

impl EstablishmentAttempt {
    pub fn same_source(&self, other: &Self) -> bool {
        self.same_attempt(other) && self.producer == other.producer
    }

    pub fn same_attempt(&self, other: &Self) -> bool {
        self.id == other.id
            && self.profile == other.profile
            && self.session_id == other.session_id
            && self.created_at == other.created_at
            && self.source_context == other.source_context
            && self.preimage == other.preimage
            && self.switch_source == other.switch_source
            && self.target == other.target
            && match (self.origin, other.origin) {
                (EstablishmentOrigin::Creation { .. }, EstablishmentOrigin::Creation { .. }) => {
                    true
                }
                (left, right) => left == right,
            }
    }

    pub fn is_provider_switch(&self) -> bool {
        self.origin == EstablishmentOrigin::Selection
            && self.switch_source.as_ref().is_some_and(|source| {
                source.binding.agent_provider != self.destination.agent_provider
            })
    }

    pub(super) fn is_agent_switch(&self) -> bool {
        self.origin == EstablishmentOrigin::Fresh
            && self
                .switch_source
                .as_ref()
                .is_some_and(|source| source.binding.agent_name != self.destination.agent_name)
    }

    pub(super) fn can_retry_unissued(&self) -> bool {
        self.switch_source.is_none()
            && matches!(
                self.origin,
                EstablishmentOrigin::Selection
                    | EstablishmentOrigin::Same
                    | EstablishmentOrigin::Fresh
                    | EstablishmentOrigin::Creation {
                        stage: CreationStage::Admitted,
                    }
            )
    }

    fn awaits_creation_admission(&self) -> bool {
        self.producer.is_none()
            && matches!(
                self.origin,
                EstablishmentOrigin::Creation {
                    stage: CreationStage::Ready,
                }
            )
    }

    fn awaits_explicit_retry(&self) -> bool {
        self.producer.is_none()
            && self.switch_source.is_none()
            && matches!(
                self.origin,
                EstablishmentOrigin::Selection
                    | EstablishmentOrigin::Same
                    | EstablishmentOrigin::Fresh
            )
    }

    pub fn allows_effects(&self) -> bool {
        !matches!(
            self.origin,
            EstablishmentOrigin::Creation {
                stage: CreationStage::Preparing
                    | CreationStage::PreparingAdmitted
                    | CreationStage::Ready,
            }
        )
    }

    pub fn matches_physical_source(
        &self,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<bool> {
        Ok(self.profile == storage.profile()
            && self.session_id == row.id
            && self.created_at == row.created_at
            && self.context
                == NativeEventContext::capture_identity(
                    &row.id,
                    row.created_at,
                    self.generation,
                    storage,
                )?)
    }

    /// Called off the async executor before the original RPC is emitted.
    pub fn effect_fence(&self) -> anyhow::Result<std::sync::Arc<crate::session::NativeInputFence>> {
        anyhow::ensure!(
            self.producer.is_some() && self.allows_effects(),
            EstablishmentRefusal::Unconfirmed
        );
        let storage = Storage::open_reference(&self.profile)?;
        let _lifecycle = storage.acquire_instance_lifecycle_lock(&self.session_id)?;
        let row = storage
            .load_instances_complete()?
            .into_iter()
            .find(|row| row.id == self.session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            self.matches_pending(&row, &storage)?,
            EstablishmentRefusal::Superseded
        );
        crate::session::NativeInputFence::capture_route(
            &self.profile,
            &self.session_id,
            self.created_at,
            self.generation,
            true,
            Some(storage.bound_profile_identity()?),
        )
    }
    /// Caller holds native lifecycle exclusion before making the establishment RPC possible.
    pub(crate) fn persist_dispatch(
        &self,
        storage: &Storage,
        owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    ) -> anyhow::Result<()> {
        let staged = storage
            .load_instances_complete()?
            .into_iter()
            .find(|row| row.id == self.session_id)
            .ok_or(crate::session::SessionGone)?;
        if let Some(stage) = &staged.staged_sandbox_switch {
            stage.check_dispatch(&staged, storage, self, owner)?;
        }
        storage.update_complete(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.session_id)
                .ok_or(crate::session::SessionGone)?;
            anyhow::ensure!(
                row.staged_sandbox_switch == staged.staged_sandbox_switch,
                EstablishmentRefusal::Superseded
            );
            row.claim_acp_dispatch(storage, self, owner)
        })
    }

    pub fn applied_fence(
        &self,
        postimage: &EstablishmentPostimage,
    ) -> anyhow::Result<std::sync::Arc<crate::session::NativeInputFence>> {
        anyhow::ensure!(
            self.id == postimage.attempt_id && self.context == postimage.context,
            EstablishmentRefusal::Superseded
        );
        let storage = Storage::open_reference(&self.profile)?;
        let _lifecycle = storage.acquire_instance_lifecycle_lock(&self.session_id)?;
        let row = storage
            .load_instances_complete()?
            .into_iter()
            .find(|row| row.id == self.session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            postimage.matches(&row, &storage)?,
            EstablishmentRefusal::Unresolved
        );
        crate::session::NativeInputFence::capture_route(
            &self.profile,
            &self.session_id,
            self.created_at,
            self.generation,
            false,
            Some(storage.bound_profile_identity()?),
        )
    }

    /// Original source survives generation-only rebases; Current checks stay separate.
    pub fn matches_pending_source(
        &self,
        row: &Instance,
        storage: &Storage,
    ) -> anyhow::Result<bool> {
        Ok(
            matches!(&row.acp_establishment, Some(AcpEstablishment::Pending { attempt, .. })
            if self.same_source(attempt) && self.destination == attempt.destination)
                && self.matches_physical_source(row, storage)?
                && self.destination.matches(row),
        )
    }

    pub fn matches_pending(&self, row: &Instance, storage: &Storage) -> anyhow::Result<bool> {
        Ok(
            matches!(&row.acp_establishment, Some(AcpEstablishment::Pending { attempt, .. })
                if attempt.as_ref() == self)
                && self.profile == storage.profile()
                && self.session_id == row.id
                && self.created_at == row.created_at
                && self.generation == row.lifecycle_generation
                && self.context == NativeEventContext::capture(row, storage)?
                && self.destination.matches(row),
        )
    }
}

/// Insert a genuinely absent app session and its initial native permission together.
pub fn insert_created_instance(
    rows: &mut Vec<Instance>,
    row: &mut Instance,
    storage: &Storage,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !rows.iter().any(|existing| existing.id == row.id),
        EstablishmentRefusal::Superseded
    );
    anyhow::ensure!(
        row.acp_establishment.is_none(),
        EstablishmentRefusal::Superseded
    );
    if row.is_structured() {
        row.arm_establishment(storage, true, None, false)?;
        let Some(AcpEstablishment::Pending { attempt, .. }) = row.acp_establishment.as_mut() else {
            unreachable!("absent-row creation was armed");
        };
        attempt.origin = EstablishmentOrigin::Creation {
            stage: CreationStage::PreparingAdmitted,
        };
    }
    rows.push(row.clone());
    Ok(())
}

impl Instance {
    pub fn require_resolved_acp_selection(&self) -> Result<(), EstablishmentRefusal> {
        if !self.is_structured() {
            return Ok(());
        }
        if self
            .staged_sandbox_switch
            .as_ref()
            .is_some_and(|stage| stage.blocks_lifecycle())
        {
            return Err(EstablishmentRefusal::Unresolved);
        }
        if self.ready_acp_creation() {
            return Ok(());
        }
        if self
            .acp_establishment
            .as_ref()
            .is_some_and(AcpEstablishment::unresolved)
        {
            return Err(EstablishmentRefusal::Unresolved);
        }
        self.selected_acp_target().map(|_| ())
    }

    /// A finalized, unissued creation can be admitted to launch but cannot receive prompts yet.
    pub fn ready_acp_creation(&self) -> bool {
        self.is_structured()
            && self.launch_is_finalized()
            && matches!(&self.acp_establishment,
                Some(AcpEstablishment::Pending {
                    attempt,
                    dispatch: Some(EstablishmentDispatch::Unissued),
                }) if attempt.awaits_creation_admission())
    }

    /// The caller must still check that the exact admitted producer is live.
    pub fn pending_acp_first_start(&self) -> Option<&EstablishmentAttempt> {
        match &self.acp_establishment {
            Some(AcpEstablishment::Pending {
                attempt,
                dispatch: Some(_),
            }) if matches!(
                self.status,
                crate::session::Status::Starting | crate::session::Status::Idle
            ) && matches!(
                attempt.origin,
                EstablishmentOrigin::Creation {
                    stage: CreationStage::Admitted
                }
            ) =>
            {
                Some(attempt)
            }
            _ => None,
        }
    }

    /// An explicit launch may resume this unbound choice; prompt delivery may not.
    pub fn prepared_acp_retry(&self) -> Option<&EstablishmentAttempt> {
        match &self.acp_establishment {
            Some(AcpEstablishment::Pending { attempt, dispatch })
                if self.launch_is_finalized()
                    && (attempt.awaits_explicit_retry()
                        || (*dispatch == Some(EstablishmentDispatch::Unissued)
                            && attempt.producer.is_some()
                            && attempt.can_retry_unissued())) =>
            {
                Some(attempt)
            }
            _ => None,
        }
    }

    pub fn selected_acp_target(&self) -> Result<EstablishmentTarget, EstablishmentRefusal> {
        if let Some(parent) = self.fork_pending.as_ref().filter(|id| !id.is_empty()) {
            return Ok(EstablishmentTarget::Fork {
                session_id: parent.clone(),
            });
        }
        match &self.resume_intent {
            crate::session::ResumeIntent::Use(id) if !id.is_empty() => {
                return Ok(EstablishmentTarget::Load {
                    session_id: id.clone(),
                    import: self.import_pending == Some(true),
                });
            }
            crate::session::ResumeIntent::Fork { from } if !from.is_empty() => {
                return Ok(EstablishmentTarget::Fork {
                    session_id: from.clone(),
                });
            }
            crate::session::ResumeIntent::Cleared => return Err(EstablishmentRefusal::NoSelection),
            _ => {}
        }
        self.acp_session_id
            .as_ref()
            .filter(|id| !id.is_empty())
            .map(|id| EstablishmentTarget::Load {
                session_id: id.clone(),
                import: self.import_pending == Some(true),
            })
            .ok_or(EstablishmentRefusal::NoSelection)
    }

    /// Caller owns the native CAS. Only the absent-row factory passes `creation`.
    /// A missing legacy selection never becomes permission to create a conversation.
    pub fn arm_acp_establishment(
        &mut self,
        storage: &Storage,
        recovery: Option<&EstablishmentRecovery>,
    ) -> anyhow::Result<EstablishmentAttempt> {
        if recovery.is_none() {
            if let Some(attempt) = self
                .prepared_acp_retry()
                .filter(|attempt| attempt.producer.is_none())
            {
                anyhow::ensure!(
                    attempt.matches_pending(self, storage)?,
                    EstablishmentRefusal::Superseded
                );
                return Ok(attempt.clone());
            }
        }
        match self.acp_establishment.as_ref() {
            Some(AcpEstablishment::Pending { attempt, .. })
                if recovery.is_none() && self.ready_acp_creation() =>
            {
                anyhow::ensure!(
                    attempt.matches_pending(self, storage)?,
                    EstablishmentRefusal::Superseded
                );
                let Some(AcpEstablishment::Pending { attempt, .. }) =
                    self.acp_establishment.as_mut()
                else {
                    unreachable!("checked pending launch");
                };
                attempt.origin = EstablishmentOrigin::Creation {
                    stage: CreationStage::Admitted,
                };
                Ok(attempt.as_ref().clone())
            }
            _ => self.arm_establishment(storage, false, recovery, true),
        }
    }

    /// Start a Structured conversation without replacing the saved Terminal conversation.
    pub fn arm_acp_establishment_for_view_switch(
        &mut self,
        storage: &Storage,
    ) -> anyhow::Result<()> {
        let recovery = EstablishmentRecovery {
            expected: EstablishmentExpected::capture(self, storage)?,
            action: EstablishmentRecoveryAction::Fresh,
        };
        self.arm_establishment(storage, false, Some(&recovery), true)?;
        Ok(())
    }

    fn arm_establishment(
        &mut self,
        storage: &Storage,
        creation: bool,
        recovery: Option<&EstablishmentRecovery>,
        retain_terminal_conversation: bool,
    ) -> anyhow::Result<EstablishmentAttempt> {
        anyhow::ensure!(
            self.staged_sandbox_switch.is_none(),
            EstablishmentRefusal::Unresolved
        );
        if let Some(recovery) = recovery {
            anyhow::ensure!(
                recovery.expected.matches(self, storage)?,
                EstablishmentRefusal::Superseded
            );
        } else {
            anyhow::ensure!(
                !self
                    .acp_establishment
                    .as_ref()
                    .is_some_and(AcpEstablishment::unresolved),
                EstablishmentRefusal::Unresolved
            );
        }
        let original_target =
            if recovery.is_some_and(|r| r.action == EstablishmentRecoveryAction::Same) {
                self.acp_establishment
                    .as_ref()
                    .and_then(AcpEstablishment::attempt)
                    .map(|attempt| {
                        anyhow::ensure!(
                            attempt.profile == storage.profile()
                                && attempt.session_id == self.id
                                && attempt.created_at == self.created_at
                                && attempt.generation == self.lifecycle_generation
                                && attempt.context == NativeEventContext::capture(self, storage)?
                                && attempt.destination.selection_matches(self),
                            EstablishmentRefusal::Superseded
                        );
                        Ok::<_, anyhow::Error>(attempt.target.clone())
                    })
                    .transpose()?
            } else {
                None
            };
        let preimage = NativeBindingState::capture(self);
        let unissued_new = recovery.is_some_and(|recovery| {
            recovery.action == EstablishmentRecoveryAction::Same
                && self
                    .acp_establishment
                    .as_ref()
                    .and_then(AcpEstablishment::attempt)
                    .is_some_and(|attempt| {
                        attempt.target == EstablishmentTarget::New
                            && (attempt.producer.is_none()
                                || matches!(
                                    self.acp_establishment,
                                    Some(AcpEstablishment::Blocked {
                                        reason: EstablishmentBlockReason::NotIssued,
                                        ..
                                    })
                                ))
                    })
        });
        let creation_new = creation
            && self.acp_session_id.is_none()
            && self.fork_pending.is_none()
            && self.import_pending != Some(true)
            && matches!(
                self.resume_intent,
                crate::session::ResumeIntent::Default | crate::session::ResumeIntent::Cleared
            );
        let fresh = creation_new
            || unissued_new
            || recovery.is_some_and(|r| r.action == EstablishmentRecoveryAction::Fresh);
        if fresh {
            // An unissued retry keeps the original destination's Terminal context, if any.
            self.clear_acp_selection_for_fresh(retain_terminal_conversation || unissued_new);
        }
        let target = if fresh {
            EstablishmentTarget::New
        } else {
            match original_target {
                Some(target) => {
                    anyhow::ensure!(
                        target != EstablishmentTarget::New,
                        EstablishmentRefusal::Unresolved
                    );
                    target
                }
                None => self.selected_acp_target()?,
            }
        };
        let context = NativeEventContext::capture(self, storage)?;
        let id = AttemptId(Uuid::new_v4());
        let mut destination = NativeBindingState::capture(self);
        destination.authority = Some(AuthorityKey {
            id,
            phase: AuthorityPhase::Pending,
        });
        let attempt = EstablishmentAttempt {
            id,
            profile: storage.profile().to_owned(),
            session_id: self.id.clone(),
            created_at: self.created_at,
            source_context: context,
            context,
            generation: self.lifecycle_generation,
            preimage,
            destination,
            target,
            origin: if creation {
                EstablishmentOrigin::Creation {
                    stage: CreationStage::Preparing,
                }
            } else {
                match recovery.map(|recovery| recovery.action) {
                    Some(EstablishmentRecoveryAction::Same) => EstablishmentOrigin::Same,
                    Some(EstablishmentRecoveryAction::Fresh) => EstablishmentOrigin::Fresh,
                    None => EstablishmentOrigin::Selection,
                }
            },
            producer: None,
            switch_source: None,
        };
        self.acp_establishment = Some(AcpEstablishment::unissued(Box::new(attempt.clone())));
        Ok(attempt)
    }
    /// Arm a switch to `provider` with the model its agent declares for one.
    pub fn arm_acp_provider_switch(
        &mut self,
        storage: &Storage,
        provider: &str,
        model: Option<&str>,
    ) -> anyhow::Result<EstablishmentAttempt> {
        anyhow::ensure!(
            self.agent_provider.as_deref() != Some(provider),
            EstablishmentRefusal::Superseded
        );
        let source = Box::new(AgentSwitchSource {
            binding: NativeBindingState::capture(self),
            model: self.agent_model.clone(),
            mode: self.acp_mode_id.clone(),
            effort: self.acp_effort.clone(),
            load_capable: self.acp_load_session_capable,
            terminal_rebind_pending: self.terminal_rebind_pending,
            destination: Some(AgentSwitchSettings {
                model: model.map(str::to_owned),
                mode: self.acp_mode_id.clone(),
                terminal_rebind_pending: self.terminal_rebind_pending,
            }),
        });
        self.agent_provider = Some(provider.to_owned());
        self.agent_model = model.map(str::to_owned);
        let mut attempt = self.arm_acp_establishment(storage, None)?;
        attempt.switch_source = Some(source);
        self.acp_establishment = Some(AcpEstablishment::unissued(Box::new(attempt.clone())));
        Ok(attempt)
    }

    pub const ACP_PROVIDER_DEFAULT_MODEL: &str = "default";

    pub fn unissued_acp_switch(&self) -> Option<&EstablishmentAttempt> {
        match &self.acp_establishment {
            Some(AcpEstablishment::Pending {
                attempt,
                dispatch: Some(EstablishmentDispatch::Unissued),
            }) if attempt.is_provider_switch() || attempt.is_agent_switch() => Some(attempt),
            _ => None,
        }
    }

    pub fn restore_unissued_acp_switch(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        let Some(current) = self.unissued_acp_switch() else {
            return Ok(false);
        };
        if !current.same_source(expected)
            || current.producer != expected.producer
            || current.destination != expected.destination
            || current.generation < expected.generation
            || !current.matches_pending(self, storage)?
        {
            return Ok(false);
        }
        let current = current.clone();
        let expected = &current;
        if expected.is_provider_switch() {
            let restored = self.restore_unissued_acp_provider_switch(storage, expected)?;
            if restored {
                self.restore_staged_sandbox(expected, false);
            }
            return Ok(restored);
        }
        if !expected.matches_pending(self, storage)?
            || !expected
                .switch_source
                .as_ref()
                .and_then(|source| source.destination.as_ref())
                .is_some_and(|destination| destination.matches(self))
        {
            return Ok(false);
        }
        let restored = self.restore_acp_establishment_preimage(storage, expected)?;
        if restored {
            self.restore_staged_sandbox(expected, false);
        }
        Ok(restored)
    }

    fn restore_unissued_acp_provider_switch(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        if self.unissued_acp_switch() != Some(expected) {
            return Ok(false);
        }
        self.restore_acp_provider_switch(storage, expected)
    }

    /// Go back to the source provider. The caller proves the new one opened nothing.
    fn restore_acp_provider_switch(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        let source = expected
            .switch_source
            .as_ref()
            .expect("provider switch source");
        let armed_model = source
            .destination
            .as_ref()
            .map_or(Some(Self::ACP_PROVIDER_DEFAULT_MODEL), |armed| {
                armed.model.as_deref()
            });
        if !expected.matches_pending(self, storage)? || self.agent_model.as_deref() != armed_model {
            return Ok(false);
        }
        let previous = &source.binding;
        anyhow::ensure!(
            previous
                .authority
                .is_none_or(|key| key.phase == AuthorityPhase::Applied),
            EstablishmentRefusal::Superseded
        );
        self.agent_provider.clone_from(&previous.agent_provider);
        self.agent_model.clone_from(&source.model);
        self.acp_load_session_capable = source.load_capable;
        self.acp_establishment = previous
            .authority
            .map(|key| AcpEstablishment::Applied { attempt_id: key.id });
        anyhow::ensure!(previous.matches(self), EstablishmentRefusal::Superseded);
        self.validate_acp_establishment(storage)?;
        Ok(true)
    }

    pub fn arm_acp_agent_switch(
        &mut self,
        storage: &Storage,
        target: &str,
        model: Option<&str>,
    ) -> anyhow::Result<EstablishmentAttempt> {
        let resolved = !self
            .acp_establishment
            .as_ref()
            .is_some_and(AcpEstablishment::unresolved)
            && self.selected_acp_target().is_ok();
        let switch_source = resolved.then(|| {
            Box::new(AgentSwitchSource {
                binding: NativeBindingState::capture(self),
                model: self.agent_model.clone(),
                mode: self.acp_mode_id.clone(),
                effort: self.acp_effort.clone(),
                load_capable: self.acp_load_session_capable,
                terminal_rebind_pending: self.terminal_rebind_pending,
                destination: Some(AgentSwitchSettings {
                    model: model.map(str::to_owned),
                    mode: self
                        .acp_mode_id
                        .as_ref()
                        .filter(|_| self.yolo_mode)
                        .cloned(),
                    terminal_rebind_pending: true,
                }),
            })
        });
        self.agent_name = Some(target.to_owned());
        self.agent_model = model.map(str::to_owned);
        if !self.yolo_mode {
            self.acp_mode_id = None;
        }
        self.acp_effort = None;
        self.acp_load_session_capable = None;
        self.terminal_rebind_pending = true;
        let recovery = EstablishmentRecovery {
            expected: EstablishmentExpected::capture(self, storage)?,
            action: EstablishmentRecoveryAction::Fresh,
        };
        let mut attempt = self.arm_establishment(storage, false, Some(&recovery), false)?;
        attempt.switch_source = switch_source;
        self.acp_establishment = Some(AcpEstablishment::unissued(Box::new(attempt.clone())));
        Ok(attempt)
    }

    pub(super) fn release_unissued_acp_agent_switch(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
        producer: Uuid,
    ) -> anyhow::Result<()> {
        // Admission can commit the producer before reporting cancellation. Allow that
        // one change, not a lifecycle rebase or a different producer's admission.
        let bound;
        let expected = if expected.producer.is_none()
            && self
                .unissued_acp_switch()
                .is_some_and(|attempt| attempt.producer == Some(producer))
        {
            bound = EstablishmentAttempt {
                producer: Some(producer),
                ..expected.clone()
            };
            &bound
        } else {
            expected
        };
        self.restore_unissued_acp_switch(storage, expected)
            .map(|_| ())
    }

    /// Release the original selection before any Native establishment RPC, even after Stop rebases it.
    pub fn release_unissued_acp_selection(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<()> {
        if expected.is_provider_switch() {
            return self
                .restore_unissued_acp_switch(storage, expected)
                .map(|_| ());
        }
        let unissued = match self.acp_establishment.as_ref() {
            Some(AcpEstablishment::Pending {
                dispatch:
                    Some(
                        EstablishmentDispatch::MayHaveIssued
                        | EstablishmentDispatch::MayHaveIssuedBy(_),
                    ),
                ..
            }) => false,
            Some(AcpEstablishment::Blocked {
                attempt,
                reason: EstablishmentBlockReason::NotIssued,
                ..
            }) => {
                expected.same_source(attempt)
                    && expected.destination.same_selection(&attempt.destination)
                    && expected.matches_physical_source(self, storage)?
                    && attempt.destination.matches(self)
            }
            _ => expected.matches_pending_source(self, storage)?,
        };
        if !unissued {
            return Ok(());
        }
        if !expected.can_retry_unissued() {
            return Ok(());
        }
        if expected.origin != EstablishmentOrigin::Selection {
            let mut attempt = match self.acp_establishment.take() {
                Some(
                    AcpEstablishment::Pending { attempt, .. }
                    | AcpEstablishment::Blocked { attempt, .. },
                ) => attempt,
                _ => unreachable!("matched unissued establishment"),
            };
            if matches!(attempt.origin, EstablishmentOrigin::Creation { .. }) {
                attempt.origin = EstablishmentOrigin::Creation {
                    stage: CreationStage::Ready,
                };
            }
            attempt.producer = None;
            attempt.destination.authority = Some(AuthorityKey {
                id: attempt.id,
                phase: AuthorityPhase::Pending,
            });
            self.acp_establishment = Some(AcpEstablishment::unissued(attempt));
            return Ok(());
        }
        let previous = expected.preimage.authority;
        anyhow::ensure!(
            expected.preimage.selection_matches(self)
                && previous.is_none_or(|key| key.phase == AuthorityPhase::Applied),
            EstablishmentRefusal::Superseded
        );
        self.acp_establishment =
            previous.map(|key| AcpEstablishment::Applied { attempt_id: key.id });
        Ok(())
    }

    fn clear_acp_selection_for_fresh(&mut self, retain_terminal_conversation: bool) {
        use crate::session::ResumeIntent;

        self.acp_session_id = None;
        self.fork_pending = None;
        self.import_pending = None;

        // A pending Native New does not replace the saved Terminal conversation.
        // On success the receipt's launch-time sharing policy decides whether it
        // changes that conversation. Drop any explicit ACP selection meanwhile.
        self.resume_intent = if retain_terminal_conversation
            && self.agent_session_id.is_some()
            && self.resume_intent != ResumeIntent::Cleared
        {
            ResumeIntent::Default
        } else {
            ResumeIntent::Cleared
        };
        if !retain_terminal_conversation {
            self.set_agent_conversation(None, None, None);
        }
        self.resume_binding = None;
        self.active_execution = None;
    }

    /// Install one already captured proposal; never allocate another attempt id.
    pub fn install_prepared_acp_fresh(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentExpected,
        proposed: &EstablishmentAttempt,
        producer: Uuid,
    ) -> anyhow::Result<()> {
        self.ensure_startable()?;
        anyhow::ensure!(
            expected.matches(self, storage)?
                && self.is_structured()
                && self.launch_is_finalized()
                && self.terminal_handoff.is_none()
                && proposed.profile == storage.profile()
                && proposed.session_id == self.id
                && proposed.created_at == self.created_at
                && proposed.generation == self.lifecycle_generation
                && proposed.context == NativeEventContext::capture(self, storage)?
                && proposed.source_context == proposed.context
                && proposed.preimage == expected.choice
                && proposed.origin == EstablishmentOrigin::LiveFresh
                && proposed.target == EstablishmentTarget::New
                && proposed.producer == Some(producer)
                && matches!(self.acp_establishment,
                    Some(AcpEstablishment::Applied { attempt_id }) if attempt_id != proposed.id),
            EstablishmentRefusal::Superseded
        );
        self.clear_acp_selection_for_fresh(true);
        self.acp_establishment = Some(AcpEstablishment::unissued(Box::new(proposed.clone())));
        anyhow::ensure!(
            proposed.matches_pending(self, storage)?,
            EstablishmentRefusal::Superseded
        );
        Ok(())
    }

    /// Only the exact creating controller may finish setup; reservation expiry is
    /// not this transition. The caller commits this with its final setup fields.
    pub fn finish_acp_creation(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<EstablishmentAttempt> {
        anyhow::ensure!(
            expected.matches_pending(self, storage)? && expected.producer.is_none(),
            EstablishmentRefusal::Superseded
        );
        let stage = match expected.origin {
            EstablishmentOrigin::Creation {
                stage: CreationStage::Preparing,
            } => CreationStage::Ready,
            EstablishmentOrigin::Creation {
                stage: CreationStage::PreparingAdmitted,
            } => CreationStage::Admitted,
            _ => anyhow::bail!(EstablishmentRefusal::Superseded),
        };
        let mut attempt = expected.clone();
        attempt.origin = EstablishmentOrigin::Creation { stage };
        self.acp_establishment = Some(AcpEstablishment::unissued(Box::new(attempt.clone())));
        Ok(attempt)
    }
    /// A qualified terminal fallback discards the unused ACP creation permission
    /// before any terminal agent starts. It is never a reusable ACP New marker.
    pub fn discard_acp_creation(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            expected.matches_pending(self, storage)?
                && expected.producer.is_none()
                && matches!(
                    expected.origin,
                    EstablishmentOrigin::Creation {
                        stage: CreationStage::Preparing | CreationStage::PreparingAdmitted,
                    }
                ),
            EstablishmentRefusal::Superseded
        );
        self.acp_establishment = None;
        Ok(())
    }

    pub fn rebase_acp_generation(&mut self, storage: &Storage) -> anyhow::Result<()> {
        let Some(expected) = self
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
        else {
            return Ok(());
        };
        anyhow::ensure!(
            expected.matches_physical_source(self, storage)?
                && expected.destination.selection_matches(self),
            EstablishmentRefusal::Superseded
        );
        let context = NativeEventContext::capture(self, storage)?;
        match self.acp_establishment.as_mut() {
            Some(
                AcpEstablishment::Pending { attempt, .. }
                | AcpEstablishment::Blocked { attempt, .. },
            ) => {
                attempt.context = context;
                attempt.generation = self.lifecycle_generation;
            }
            _ => unreachable!("checked unresolved establishment"),
        }
        Ok(())
    }

    /// Confirms that the exact source restored by a failed switch is still selected.
    pub fn matches_restored_acp_establishment(&self, attempt: &EstablishmentAttempt) -> bool {
        if let Some(source) = &attempt.switch_source {
            source.binding.matches(self)
                && self.agent_model == source.model
                && self.acp_mode_id == source.mode
                && self.acp_effort == source.effort
                && self.acp_load_session_capable == source.load_capable
                && self.terminal_rebind_pending == source.terminal_rebind_pending
        } else {
            attempt.origin == EstablishmentOrigin::LiveFresh && attempt.preimage.matches(self)
        }
    }

    /// The caller proved the establishment definitely failed, so a switch and a live Fresh
    /// go back to their source. An unknown outcome must never reach this.
    pub(super) fn restore_failed_acp_establishment(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        if expected.is_provider_switch() {
            return self.restore_acp_provider_switch(storage, expected);
        }
        self.restore_acp_establishment_preimage(storage, expected)
    }

    pub(super) fn restore_staged_sandbox(&mut self, exact: &EstablishmentAttempt, refused: bool) {
        if let Some(stage) = self.staged_sandbox_switch.as_mut().filter(|stage| {
            stage.attempt.same_source(exact)
                && stage.attempt.destination == exact.destination
                && matches!(
                    stage.phase,
                    SandboxSwitchPhase::Preparing | SandboxSwitchPhase::Staged
                )
        }) {
            stage.phase = if refused && stage.provider_switch_id.is_some() {
                SandboxSwitchPhase::Refused
            } else {
                SandboxSwitchPhase::Restored
            };
        }
    }

    fn restore_acp_establishment_preimage(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        let source = expected.switch_source.as_deref();
        let previous = if let Some(source) = source {
            &source.binding
        } else if expected.origin == EstablishmentOrigin::LiveFresh {
            &expected.preimage
        } else {
            return Ok(false);
        };
        anyhow::ensure!(
            expected.target == EstablishmentTarget::New
                && expected.matches_pending(self, storage)?
                && previous
                    .authority
                    .is_none_or(|key| key.phase == AuthorityPhase::Applied)
                && previous.project_path == self.project_path
                && previous.agent_provider == self.agent_provider
                && previous.choice.tool == self.tool
                && previous.sandboxed == self.is_sandboxed()
                && (source.is_some() || previous.agent_name == self.agent_name),
            EstablishmentRefusal::Superseded
        );
        self.adopt_conversation_state(previous.choice.clone());
        self.acp_session_id.clone_from(&previous.acp_session_id);
        self.fork_pending.clone_from(&previous.fork_pending);
        self.import_pending = previous.import_pending;
        self.acp_establishment = previous
            .authority
            .map(|key| AcpEstablishment::Applied { attempt_id: key.id });
        if let Some(source) = source {
            self.agent_name.clone_from(&previous.agent_name);
            self.agent_model.clone_from(&source.model);
            self.acp_mode_id.clone_from(&source.mode);
            self.acp_effort.clone_from(&source.effort);
            self.acp_load_session_capable = source.load_capable;
            self.terminal_rebind_pending = source.terminal_rebind_pending;
        }
        self.validate_acp_establishment(storage)?;
        Ok(true)
    }

    pub fn block_acp_establishment(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
        reason: EstablishmentBlockReason,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            expected.matches_pending(self, storage)?,
            EstablishmentRefusal::Superseded
        );
        let dispatch_owner = match &self.acp_establishment {
            Some(AcpEstablishment::Pending {
                dispatch: Some(EstablishmentDispatch::MayHaveIssuedBy(owner)),
                ..
            }) => Some(*owner),
            _ => None,
        };
        let mut attempt = expected.clone();
        attempt.destination.authority = Some(AuthorityKey {
            id: attempt.id,
            phase: AuthorityPhase::Blocked,
        });
        self.acp_establishment = Some(AcpEstablishment::Blocked {
            attempt: Box::new(attempt),
            reason,
            dispatch_owner,
        });
        Ok(())
    }

    pub fn bind_acp_producer(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
        producer: Uuid,
    ) -> anyhow::Result<EstablishmentAttempt> {
        anyhow::ensure!(
            expected.matches_pending(self, storage)?,
            EstablishmentRefusal::Superseded
        );
        anyhow::ensure!(expected.allows_effects(), EstablishmentRefusal::Unresolved);
        let Some(AcpEstablishment::Pending { attempt, .. }) = &mut self.acp_establishment else {
            unreachable!("checked Pending");
        };
        anyhow::ensure!(
            attempt.producer.is_none_or(|original| original == producer),
            EstablishmentRefusal::Superseded
        );
        attempt.producer = Some(producer);
        Ok(attempt.as_ref().clone())
    }

    fn claim_acp_dispatch(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
        owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            expected.producer.is_some() && expected.matches_pending(self, storage)?,
            EstablishmentRefusal::Superseded
        );
        let Some(AcpEstablishment::Pending { dispatch, .. }) = self.acp_establishment.as_mut()
        else {
            unreachable!("checked pending effect");
        };
        anyhow::ensure!(
            !matches!(
                *dispatch,
                Some(
                    EstablishmentDispatch::MayHaveIssued
                        | EstablishmentDispatch::MayHaveIssuedBy(_)
                )
            ),
            EstablishmentRefusal::Unconfirmed
        );
        *dispatch = Some(
            owner
                .filter(|owner| {
                    owner.birth_fingerprint.is_some()
                        && matches!(&expected.target, EstablishmentTarget::Load { .. })
                })
                .map_or(
                    EstablishmentDispatch::MayHaveIssued,
                    EstablishmentDispatch::MayHaveIssuedBy,
                ),
        );
        Ok(())
    }

    /// The new launch owns its reservation. An old producer can no longer issue once this CAS wins.
    pub(super) fn bind_acp_launch_producer(
        &mut self,
        storage: &Storage,
        expected: &EstablishmentAttempt,
        producer: Uuid,
    ) -> anyhow::Result<EstablishmentAttempt> {
        if expected.producer.is_none_or(|bound| bound == producer) {
            return self.bind_acp_producer(storage, expected, producer);
        }
        anyhow::ensure!(
            expected.can_retry_unissued()
                && expected.matches_pending(self, storage)?
                && matches!(
                    self.acp_establishment,
                    Some(AcpEstablishment::Pending {
                        dispatch: Some(EstablishmentDispatch::Unissued),
                        ..
                    })
                ),
            EstablishmentRefusal::Unconfirmed
        );
        let Some(AcpEstablishment::Pending { attempt, .. }) = self.acp_establishment.as_mut()
        else {
            unreachable!("checked unissued effect");
        };
        attempt.producer = Some(producer);
        Ok(attempt.as_ref().clone())
    }

    pub fn commit_acp_establishment(
        &mut self,
        storage: &Storage,
        receipt: &NativeEstablishmentReceipt,
        seal: &crate::acp::event_store::EstablishmentSeal,
        destination: NativeEventContext,
    ) -> anyhow::Result<EstablishmentPostimage> {
        let expected = &receipt.attempt;
        anyhow::ensure!(
            receipt.owner.birth_fingerprint.is_some(),
            EstablishmentRefusal::Unconfirmed
        );
        anyhow::ensure!(seal.matches(receipt), EstablishmentRefusal::Unconfirmed);
        anyhow::ensure!(
            expected.matches_physical_source(self, storage)?,
            EstablishmentRefusal::Superseded
        );
        if self.acp_establishment
            == Some(AcpEstablishment::Applied {
                attempt_id: expected.id,
            })
        {
            let postimage = receipt.postimage(destination)?;
            anyhow::ensure!(
                self.unsaved_container.is_none()
                    && self.staged_sandbox_switch.as_ref().is_none_or(|stage| {
                        stage.attempt.as_ref() == receipt.attempt.as_ref()
                            && stage.matches_saved_pair(self)
                    }),
                EstablishmentRefusal::Unconfirmed
            );
            anyhow::ensure!(
                postimage.matches(self, storage)?,
                EstablishmentRefusal::Superseded
            );
            return Ok(postimage);
        }
        let pending = match &self.acp_establishment {
            Some(AcpEstablishment::Pending { attempt, .. }) => attempt,
            _ => anyhow::bail!(EstablishmentRefusal::Superseded),
        };
        anyhow::ensure!(
            expected.same_source(pending)
                && pending.context == destination
                && pending.context == NativeEventContext::capture(self, storage)?
                && pending.generation == self.lifecycle_generation
                && pending.destination == expected.destination
                && pending.destination.matches(self),
            EstablishmentRefusal::Superseded
        );
        let postimage = receipt.postimage(destination)?;
        if self.is_sandboxed() && (expected.is_provider_switch() || expected.is_agent_switch()) {
            let stage = self
                .staged_sandbox_switch
                .as_ref()
                .ok_or(EstablishmentRefusal::Unconfirmed)?;
            stage.ready_for_receipt(self, storage, receipt)?;
            let target = stage.target()?;
            self.sandbox_info = Some(target.info.clone());
            self.sandbox_pin = Some(target.pin.clone());
            self.unsaved_container = None;
            if stage.has_replaced_guest() {
                self.staged_sandbox_switch
                    .as_mut()
                    .expect("checked stage")
                    .phase = SandboxSwitchPhase::Committed;
            } else {
                self.staged_sandbox_switch = None;
            }
        }
        if expected.is_agent_switch() {
            self.acp_model_config.clear();
        }
        let choice = &postimage.choice.choice;
        self.acp_session_id = postimage.choice.acp_session_id.clone();
        self.fork_pending = None;
        self.import_pending = None;
        self.set_agent_conversation(
            choice.session_id.clone(),
            choice.binding.clone(),
            choice.pi_session_path.clone(),
        );
        self.resume_binding = choice.resume_binding.clone();
        self.resume_intent = choice.intent.clone();
        self.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: expected.id,
        });
        Ok(postimage)
    }

    /// Validate stored metadata, not current runtime authority. A profile restored
    /// to another directory retains its unresolved attempt without reauthorizing
    /// it. Admission and effect fences still require the original physical binding.
    pub fn validate_acp_establishment(&self, storage: &Storage) -> anyhow::Result<()> {
        let Some(authority) = &self.acp_establishment else {
            return Ok(());
        };
        let Some(attempt) = authority.attempt() else {
            anyhow::ensure!(
                self.acp_session_id
                    .as_ref()
                    .is_some_and(|id| !id.is_empty()),
                "Applied ACP establishment has no selected identity"
            );
            anyhow::ensure!(
                self.fork_pending.is_none() && self.import_pending != Some(true),
                "Applied ACP establishment retains unfinished selection"
            );
            return Ok(());
        };
        anyhow::ensure!(
            attempt.profile == storage.profile()
                && attempt.session_id == self.id
                && attempt.created_at == self.created_at
                && attempt.generation == self.lifecycle_generation
                && attempt.destination.matches(self)
                && attempt.destination.authority == Some(authority.key())
                && attempt
                    .preimage
                    .authority
                    .is_none_or(|key| key.id != attempt.id),
            "ACP establishment scope or selection is inconsistent"
        );
        match &attempt.target {
            EstablishmentTarget::New => anyhow::ensure!(
                self.acp_session_id.is_none()
                    && self.fork_pending.is_none()
                    && self.import_pending != Some(true),
                "New ACP establishment retains a different target"
            ),
            target => anyhow::ensure!(
                self.selected_acp_target()? == *target,
                "ACP establishment target contradicts its selection"
            ),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::EstablishmentTarget;
    use serde_json::json;

    #[test]
    fn native_result_identity_obeys_the_selected_target() {
        let load = || EstablishmentTarget::Load {
            session_id: "existing".into(),
            import: false,
        };
        for (target, result, expected) in [
            (
                EstablishmentTarget::New,
                json!({"sessionId":"new"}),
                Some("new"),
            ),
            (EstablishmentTarget::New, json!({}), None),
            (EstablishmentTarget::New, json!({"sessionId":""}), None),
            (EstablishmentTarget::New, json!({"sessionId":42}), None),
            (
                EstablishmentTarget::Fork {
                    session_id: "parent".into(),
                },
                json!({"sessionId":"child"}),
                Some("child"),
            ),
            (
                EstablishmentTarget::Fork {
                    session_id: "parent".into(),
                },
                json!({}),
                None,
            ),
            (load(), json!({}), Some("existing")),
            (load(), json!({"sessionId":"existing"}), Some("existing")),
            (load(), json!({"sessionId":"different"}), None),
            (load(), json!({"sessionId":42}), None),
            (load(), json!(null), None),
        ] {
            assert_eq!(
                target.resulting_session_id(&result).ok(),
                expected,
                "{target:?}: {result}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn unused_agent_switch_restores_the_source_route_and_selection() {
        use super::*;
        use crate::session::{Status, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("agent-switch-source", home.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.agent_name = Some("claude".into());
        row.agent_model = Some("source-model".into());
        row.acp_effort = Some("high".into());
        row.acp_session_id = Some("source-session".into());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: AttemptId(Uuid::new_v4()),
        });
        let expected = EstablishmentExpected::capture(&row, &storage).unwrap();

        let attempt = row
            .arm_acp_agent_switch(&storage, "codex", Some("destination-model"))
            .unwrap();
        assert_eq!(row.agent_name.as_deref(), Some("codex"));
        assert!(row.acp_session_id.is_none());
        let serialized = serde_json::to_string(&row).unwrap();
        let mut row: Instance = serde_json::from_str(&serialized).unwrap();
        let mut changed = row.clone();
        changed.agent_model = Some("newer-model".into());
        assert!(!changed
            .restore_unissued_acp_switch(&storage, &attempt)
            .unwrap());
        assert_eq!(changed.agent_model.as_deref(), Some("newer-model"));

        let producer = Uuid::new_v4();
        let bound = row.bind_acp_producer(&storage, &attempt, producer).unwrap();
        assert!(!row.restore_unissued_acp_switch(&storage, &attempt).unwrap());
        row.release_unissued_acp_agent_switch(&storage, &attempt, Uuid::new_v4())
            .unwrap();
        assert_eq!(row.unissued_acp_switch(), Some(&bound));

        let mut issued = row.clone();
        issued.claim_acp_dispatch(&storage, &bound, None).unwrap();
        issued
            .release_unissued_acp_agent_switch(&storage, &bound, producer)
            .unwrap();
        assert!(!issued
            .restore_unissued_acp_switch(&storage, &bound)
            .unwrap());
        let mut refused = issued.clone();
        assert!(refused
            .restore_failed_acp_establishment(&storage, &bound)
            .unwrap());
        assert!(expected.matches(&refused, &storage).unwrap());
        issued
            .block_acp_establishment(&storage, &bound, EstablishmentBlockReason::OutcomeUnknown)
            .unwrap();
        assert_eq!(issued.agent_name.as_deref(), Some("codex"));
        assert!(issued.require_resolved_acp_selection().is_err());

        row.release_unissued_acp_agent_switch(&storage, &attempt, producer)
            .unwrap();
        assert!(expected.matches(&row, &storage).unwrap());
        assert_eq!(row.agent_model.as_deref(), Some("source-model"));
        assert_eq!(row.acp_effort.as_deref(), Some("high"));
    }

    #[test]
    #[serial_test::serial]
    fn provider_switch_restores_a_definite_refusal_but_blocks_an_unknown_outcome() {
        use super::*;
        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("provider-switch-source", home.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        row.agent_name = Some("claude".into());
        row.agent_provider = Some("vertex".into());
        row.agent_model = Some("source-model".into());
        row.acp_load_session_capable = Some(true);
        row.acp_session_id = Some("source-session".into());
        row.resume_intent = crate::session::ResumeIntent::Use("source-session".into());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: AttemptId(Uuid::new_v4()),
        });
        let source = row.clone();
        let expected = EstablishmentExpected::capture(&row, &storage).unwrap();
        let attempt = row
            .arm_acp_provider_switch(&storage, "api", Some("destination-model"))
            .unwrap();
        let bound = row
            .bind_acp_producer(&storage, &attempt, Uuid::new_v4())
            .unwrap();
        row.claim_acp_dispatch(&storage, &bound, None).unwrap();
        assert!(!row
            .restore_unissued_acp_provider_switch(&storage, &bound)
            .unwrap());
        let mut refused = row.clone();
        assert!(refused
            .restore_failed_acp_establishment(&storage, &bound)
            .unwrap());
        assert!(expected.matches(&refused, &storage).unwrap());
        assert_eq!(refused.agent_model, source.agent_model);
        assert_eq!(
            refused.acp_load_session_capable,
            source.acp_load_session_capable
        );
        row.block_acp_establishment(&storage, &bound, EstablishmentBlockReason::OutcomeUnknown)
            .unwrap();
        assert_eq!(row.agent_provider.as_deref(), Some("api"));
        assert_eq!(row.agent_model.as_deref(), Some("destination-model"));
        assert!(row.require_resolved_acp_selection().is_err());
    }

    #[test]
    #[serial_test::serial]
    fn rejected_live_fresh_restores_the_original_selection_but_not_after_supersession() {
        use super::*;
        use crate::session::{Status, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("rejected-live-fresh", home.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.acp_session_id = Some("original".into());
        row.agent_session_id = Some("terminal-original".into());
        row.resume_intent = crate::session::ResumeIntent::Use("original".into());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: AttemptId(Uuid::new_v4()),
        });
        let expected = EstablishmentExpected::capture(&row, &storage).unwrap();
        let recovery = EstablishmentRecovery {
            expected: expected.clone(),
            action: EstablishmentRecoveryAction::Fresh,
        };
        let mut proposal = row.clone();
        let initial = proposal
            .arm_acp_establishment(&storage, Some(&recovery))
            .unwrap();
        let producer = Uuid::new_v4();
        let mut attempt = proposal
            .bind_acp_producer(&storage, &initial, producer)
            .unwrap();
        attempt.origin = EstablishmentOrigin::LiveFresh;
        row.install_prepared_acp_fresh(&storage, &expected, &attempt, producer)
            .unwrap();
        assert!(row.acp_session_id.is_none());
        assert_eq!(
            row.conversation_target().map(|(id, _, _)| id),
            Some("terminal-original")
        );
        let mut superseded = row.clone();
        superseded.lifecycle_generation += 1;
        assert!(superseded
            .restore_failed_acp_establishment(&storage, &attempt)
            .is_err());
        assert!(superseded.acp_session_id.is_none());

        assert!(row
            .restore_failed_acp_establishment(&storage, &attempt)
            .unwrap());
        assert!(expected.matches(&row, &storage).unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn unissued_selection_survives_stop_rebase_but_cannot_release_another_attempt() {
        use super::{AcpEstablishment, AttemptId, EstablishmentBlockReason};
        use crate::session::{Instance, ResumeIntent, Status, Storage, View};
        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("unissued-stop", home.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.resume_intent = ResumeIntent::Use("retained".into());
        let previous = AttemptId(uuid::Uuid::new_v4());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: previous,
        });
        let original = row.arm_acp_establishment(&storage, None).unwrap();
        let original = row
            .bind_acp_producer(&storage, &original, uuid::Uuid::new_v4())
            .unwrap();

        row.status = Status::Stopped;
        row.lifecycle_generation += 1;
        row.rebase_acp_generation(&storage).unwrap();
        let rebased = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        assert_ne!(rebased.generation, original.generation);
        let mut ambiguous = row.clone();
        ambiguous
            .block_acp_establishment(&storage, &rebased, EstablishmentBlockReason::OutcomeUnknown)
            .unwrap();
        ambiguous
            .release_unissued_acp_selection(&storage, &original)
            .unwrap();
        assert!(ambiguous.require_resolved_acp_selection().is_err());

        let mut not_issued = row.clone();
        not_issued
            .block_acp_establishment(&storage, &rebased, EstablishmentBlockReason::NotIssued)
            .unwrap();
        for candidate in [&mut row, &mut not_issued] {
            candidate
                .release_unissued_acp_selection(&storage, &original)
                .unwrap();
            assert_eq!(
                candidate.acp_establishment,
                Some(AcpEstablishment::Applied {
                    attempt_id: previous
                })
            );
            assert_eq!(candidate.status, Status::Stopped);
            assert_eq!(
                candidate.resume_intent,
                ResumeIntent::Use("retained".into())
            );
        }
        row.status = Status::Idle;
        let replacement = row.arm_acp_establishment(&storage, None).unwrap();
        row.release_unissued_acp_selection(&storage, &original)
            .unwrap();
        assert_eq!(
            row.acp_establishment
                .as_ref()
                .and_then(AcpEstablishment::attempt),
            Some(&replacement)
        );
    }

    #[test]
    #[serial_test::serial]
    fn launch_retries_unissued_fresh_without_replacing_its_consent() {
        use super::*;
        use crate::session::{Status, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("fresh-retry", home.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.acp_session_id = Some("old-conversation".into());
        let recovery = EstablishmentRecovery {
            expected: EstablishmentExpected::capture(&row, &storage).unwrap(),
            action: EstablishmentRecoveryAction::Fresh,
        };
        let initial = row
            .arm_acp_establishment(&storage, Some(&recovery))
            .unwrap();
        let mut after_failed_stop: Instance =
            serde_json::from_slice(&serde_json::to_vec(&row).unwrap()).unwrap();
        assert_eq!(
            after_failed_stop
                .arm_acp_establishment(&storage, None)
                .unwrap(),
            initial
        );

        let original = row
            .bind_acp_producer(&storage, &initial, Uuid::new_v4())
            .unwrap();
        assert!(row.arm_acp_establishment(&storage, None).is_err());
        row.block_acp_establishment(&storage, &original, EstablishmentBlockReason::NotIssued)
            .unwrap();
        row.release_unissued_acp_selection(&storage, &original)
            .unwrap();
        assert!(row.require_resolved_acp_selection().is_err());
        assert_eq!(row.prepared_acp_retry(), Some(&initial));
        let resumed = row.arm_acp_establishment(&storage, None).unwrap();
        assert_eq!(resumed, initial);
        assert!(row.acp_session_id.is_none());
        let replacement = row
            .bind_acp_producer(&storage, &resumed, Uuid::new_v4())
            .unwrap();
        row.release_unissued_acp_selection(&storage, &original)
            .unwrap();
        assert!(replacement.matches_pending(&row, &storage).unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn only_a_durable_unissued_attempt_can_move_to_a_replacement_producer() {
        use super::*;
        use crate::session::{Status, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("durable-launch", home.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.acp_session_id = Some("retained".into());
        let initial = row.arm_acp_establishment(&storage, None).unwrap();
        let original = row
            .bind_acp_producer(&storage, &initial, Uuid::new_v4())
            .unwrap();
        let replacement = Uuid::new_v4();
        storage
            .update_complete(|rows, _| {
                rows.push(row);
                Ok(())
            })
            .unwrap();
        let read = || {
            Storage::open_reference("default")
                .unwrap()
                .load_instances_complete()
                .unwrap()
                .remove(0)
        };

        let mut legacy = read();
        let Some(AcpEstablishment::Pending { dispatch, .. }) = &mut legacy.acp_establishment else {
            unreachable!("saved Pending attempt");
        };
        *dispatch = None;
        let mut legacy: Instance =
            serde_json::from_slice(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(legacy.prepared_acp_retry().is_none());
        assert!(legacy
            .bind_acp_launch_producer(&storage, &original, replacement)
            .is_err());

        let _lifecycle = storage
            .acquire_instance_lifecycle_lock(&original.session_id)
            .unwrap();
        let current = storage
            .update_complete(|rows, _| {
                assert_eq!(rows[0].prepared_acp_retry(), Some(&original));
                rows[0].bind_acp_launch_producer(&storage, &original, replacement)
            })
            .unwrap();
        assert_eq!(current.id, original.id);
        assert_eq!(current.target, original.target);
        assert!(original.persist_dispatch(&storage, None).is_err());
        current.persist_dispatch(&storage, None).unwrap();
        assert!(current.persist_dispatch(&storage, None).is_err());
        let mut reopened = read();
        assert!(reopened.prepared_acp_retry().is_none());
        assert!(reopened
            .bind_acp_launch_producer(&storage, &current, Uuid::new_v4())
            .is_err());
    }

    #[test]
    #[serial_test::serial]
    fn deferred_creation_admits_its_first_original_once_without_replacing_consent() {
        use super::{
            insert_created_instance, AcpEstablishment, CreationStage, EstablishmentBlockReason,
            EstablishmentDispatch, EstablishmentOrigin,
        };
        use crate::session::{Instance, ResumeIntent, Status, Storage, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let mut row = Instance::new("deferred-creation", home.path().to_str().unwrap());
        row.runtime = View::Structured;
        let mut rows = Vec::new();
        row.status = Status::Idle;
        insert_created_instance(&mut rows, &mut row, &storage).unwrap();
        let Some(AcpEstablishment::Pending { attempt, .. }) = row.acp_establishment.as_mut() else {
            unreachable!("absent-row creation owns its initial permission");
        };
        attempt.origin = EstablishmentOrigin::Creation {
            stage: CreationStage::Ready,
        };
        let mut unfinished = row.clone();
        unfinished.status = Status::Creating;
        let before = unfinished.acp_establishment.clone();
        assert!(unfinished.arm_acp_establishment(&storage, None).is_err());
        assert_eq!(unfinished.acp_establishment, before);
        let original = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        for case in [
            "ready",
            "not-finalized",
            "new-generation",
            "different-selection",
            "possibly-issued",
            "preparing",
            "already-admitted",
            "blocked",
            "missing-permission",
        ] {
            let mut candidate = row.clone();
            match case {
                "ready" => {}
                "not-finalized" => candidate.status = Status::Creating,
                "new-generation" => candidate.lifecycle_generation += 1,
                "different-selection" => {
                    candidate.resume_intent = ResumeIntent::Use("another-conversation".into());
                }
                "possibly-issued" => {
                    let Some(AcpEstablishment::Pending { dispatch, .. }) =
                        candidate.acp_establishment.as_mut()
                    else {
                        unreachable!();
                    };
                    *dispatch = Some(EstablishmentDispatch::MayHaveIssued);
                    assert!(candidate.require_resolved_acp_selection().is_err());
                }
                "preparing" | "already-admitted" => {
                    let Some(AcpEstablishment::Pending { attempt, .. }) =
                        candidate.acp_establishment.as_mut()
                    else {
                        unreachable!();
                    };
                    attempt.origin = EstablishmentOrigin::Creation {
                        stage: if case == "preparing" {
                            CreationStage::Preparing
                        } else {
                            CreationStage::Admitted
                        },
                    };
                }
                "blocked" => candidate
                    .block_acp_establishment(
                        &storage,
                        &original,
                        EstablishmentBlockReason::OutcomeUnknown,
                    )
                    .unwrap(),
                "missing-permission" => candidate.acp_establishment = None,
                _ => unreachable!(),
            }
            if case == "ready" {
                candidate.require_resolved_acp_selection().unwrap();
                let admitted = candidate.arm_acp_establishment(&storage, None).unwrap();
                assert_eq!(admitted.id, original.id);
                assert_eq!(admitted.target, EstablishmentTarget::New);
                assert_eq!(admitted.source_context, original.source_context);
                assert!(admitted.allows_effects());
                assert!(candidate.arm_acp_establishment(&storage, None).is_err());
                let producer = uuid::Uuid::new_v4();
                let bound = candidate
                    .bind_acp_producer(&storage, &admitted, producer)
                    .unwrap();
                assert!(candidate
                    .bind_acp_producer(&storage, &bound, uuid::Uuid::new_v4())
                    .is_err());
                assert!(candidate.arm_acp_establishment(&storage, None).is_err());

                candidate
                    .release_unissued_acp_selection(&storage, &bound)
                    .unwrap();
                candidate.require_resolved_acp_selection().unwrap();
                let retry = candidate.arm_acp_establishment(&storage, None).unwrap();
                let replacement = candidate
                    .bind_acp_producer(&storage, &retry, uuid::Uuid::new_v4())
                    .unwrap();
                assert_eq!(replacement.id, bound.id);
                assert_eq!(replacement.target, bound.target);
                assert_ne!(replacement.producer, bound.producer);
            } else {
                let before = candidate.acp_establishment.clone();
                assert!(
                    candidate.arm_acp_establishment(&storage, None).is_err(),
                    "{case}"
                );
                assert_eq!(candidate.acp_establishment, before, "{case}");
            }
        }
    }
}
