//! One ordered SDK event lane, with private original-establishment accounting.

use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{mpsc, oneshot, watch};

use super::control_protocol::NativeReplayDelivery;
use super::establishment::{
    EstablishmentAttempt, EstablishmentBlockReason, EstablishmentPostimage,
    NativeEstablishmentReceipt, NativeReplayClosure,
};
use super::establishment::{NativeRequestContext, NativeRequestScope};
use super::operation_effect::ControlKind;
use super::protocol::{
    AcpEventScope, AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation,
    AcpPromptWindowId,
};
use super::state::{AcpConnectionUnavailability, Event, NativeEventOrigin, NativeEventSubject};

/// The fourth value is private persisted provenance, never a public grant.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum EventScope {
    LegacyUnqualified = 0,
    #[default]
    HistoryOnly = 1,
    SessionCurrent = 2,
    OperationCurrent = 3,
}

impl EventScope {
    pub fn public(self) -> AcpEventScope {
        match self {
            Self::LegacyUnqualified | Self::HistoryOnly => AcpEventScope::HistoryOnly,
            Self::SessionCurrent => AcpEventScope::SessionCurrent,
            Self::OperationCurrent => AcpEventScope::OperationCurrent,
        }
    }

    pub fn from_sql(value: i64) -> anyhow::Result<Self> {
        match value {
            0 => Ok(Self::LegacyUnqualified),
            1 => Ok(Self::HistoryOnly),
            2 => Ok(Self::SessionCurrent),
            3 => Ok(Self::OperationCurrent),
            _ => anyhow::bail!("invalid persisted ACP event scope"),
        }
    }
}

/// Checked physical routing provenance; it never grants root Current authority.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeChildProvenance {
    pub origin: NativeEventOrigin,
    /// The observed root through the parent to the unchanged child target.
    pub ancestry: Arc<[agent_client_protocol::v1::schema::SessionId]>,
}

impl NativeChildProvenance {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.origin
                .owner
                .is_some_and(|owner| owner.birth_fingerprint.is_some())
                && (2..=257).contains(&self.ancestry.len())
                && self
                    .ancestry
                    .iter()
                    .enumerate()
                    .all(|(index, id)| { !self.ancestry[..index].contains(id) }),
            "invalid persisted Native child ancestry"
        );
        Ok(())
    }

    pub fn root(&self) -> &agent_client_protocol::v1::schema::SessionId {
        &self.ancestry[0]
    }

    pub fn parent(&self) -> &agent_client_protocol::v1::schema::SessionId {
        &self.ancestry[self.ancestry.len() - 2]
    }

    pub fn child(&self) -> &agent_client_protocol::v1::schema::SessionId {
        &self.ancestry[self.ancestry.len() - 1]
    }
}
/// Private retained root-lifecycle identity, not an operation or request grant.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAutonomousIdentity {
    pub origin: NativeEventOrigin,
    pub root_session_id: agent_client_protocol::v1::schema::SessionId,
    pub run_id: uuid::Uuid,
    pub ordinal: u64,
    pub source: super::control_protocol::NativeAutonomousSource,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAutonomousMetadata {
    pub identity: Arc<NativeAutonomousIdentity>,
    pub phase: super::control_protocol::NativeAutonomousPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub qualified: bool,
}

/// Quota-only provenance for Claude's pre-autonomous-protocol idle output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyIdleQuota {
    ObservedOutput,
    HostPark,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventMetadata {
    #[serde(skip)]
    pub scope: EventScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_origin: Option<NativeEventOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_prompt_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Exact Native payload SID, not permission or message authorship.
    pub reported_session_id: Option<agent_client_protocol::v1::schema::SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<AcpOperationMetadata>,
    /// An admitted prompt ended by the exact submitted Stop, not an adapter outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_prompt: Option<super::establishment::NativeOperationCorrelation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_observation: Option<AcpPromptObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_uncertainty: Option<AcpPromptWindowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_after_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<uuid::Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_witness: Option<Arc<crate::acp::establishment::NativeResourceWitness>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_provenance: Option<Arc<NativeChildProvenance>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub availability_denial: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_action: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_autonomous: Option<Arc<NativeAutonomousMetadata>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomous_rate_limit: Option<Arc<NativeAutonomousIdentity>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_idle_quota: Option<LegacyIdleQuota>,
}

impl EventMetadata {
    pub const fn history() -> Self {
        Self {
            scope: EventScope::HistoryOnly,
            native_origin: None,
            native_prompt_id: None,
            reported_session_id: None,
            operation: None,
            stopped_prompt: None,
            prompt_observation: None,
            output_uncertainty: None,
            clear_after_seq: None,
            resource_ref: None,
            resource_witness: None,
            child_provenance: None,
            availability_denial: false,
            host_action: false,
            native_autonomous: None,
            autonomous_rate_limit: None,
            legacy_idle_quota: None,
        }
    }

    pub fn host(event: &Event) -> Self {
        let mut metadata = Self {
            host_action: true,
            ..Self::history()
        };
        if matches!(event, Event::AgentSwitched { .. }) {
            metadata.scope = EventScope::SessionCurrent;
        }
        metadata
    }

    pub(super) fn observes_native_idle_boundary(&self) -> bool {
        self.scope == EventScope::SessionCurrent
            && self.prompt_observation == Some(AcpPromptObservation::NoWrittenPrompt)
            && self.operation.is_none()
            && self.native_prompt_id.is_none()
            && self.native_origin.is_some_and(|origin| {
                origin
                    .owner
                    .is_some_and(|owner| owner.birth_fingerprint.is_some())
            })
            && self.reported_session_id.is_some()
            && self.native_autonomous.is_none()
    }

    pub fn historical(mut self) -> Self {
        self.make_historical();
        self
    }

    pub fn make_historical(&mut self) {
        if self.scope != EventScope::LegacyUnqualified {
            self.scope = EventScope::HistoryOnly;
        }
        if let Some(autonomous) = self.native_autonomous.as_mut() {
            Arc::make_mut(autonomous).qualified = false;
        }
        self.stopped_prompt = None;
        self.availability_denial = false;
    }

    fn is_unqualified(&self) -> bool {
        self.native_origin.is_none()
            && self.native_prompt_id.is_none()
            && self.reported_session_id.is_none()
            && self.operation.is_none()
            && self.stopped_prompt.is_none()
            && self.prompt_observation.is_none()
            && self.output_uncertainty.is_none()
            && self.clear_after_seq.is_none()
            && self.resource_ref.is_none()
            && self.resource_witness.is_none()
            && self.child_provenance.is_none()
            && self.native_autonomous.is_none()
            && self.autonomous_rate_limit.is_none()
            && self.legacy_idle_quota.is_none()
            && !self.availability_denial
            && !self.host_action
    }

    pub fn validate_for_event(&self, event: &Event) -> anyhow::Result<()> {
        if let Some(child) = self.child_provenance.as_deref() {
            child.validate()?;
            anyhow::ensure!(
                self.native_origin == Some(child.origin)
                    && self.reported_session_id.as_ref().is_some_and(|reported| {
                        reported == child.parent() || reported == child.child()
                    })
                    && (self.scope == EventScope::HistoryOnly
                        || self.reported_session_id.as_ref() == Some(child.root())),
                "Native child provenance differs from its original frame"
            );
            if let Event::SubagentUpdated { subagent, .. } = event {
                anyhow::ensure!(
                    subagent.session_id == child.child().0.as_ref()
                        && subagent.parent_session_id == child.parent().0.as_ref(),
                    "Native child snapshot differs from its routing provenance"
                );
            }
        }
        let resource_matches =
            self.resource_witness
                .as_deref()
                .is_some_and(|witness| match event {
                    Event::BackgroundAgentLaunched {
                        agent_id,
                        tool_call_id,
                        output_file,
                        workflow,
                        ..
                    } => witness.matches_agent_launch(
                        agent_id,
                        tool_call_id,
                        output_file,
                        workflow.as_ref().map(|workflow| workflow.run_id.as_str()),
                    ),
                    Event::BackgroundTaskStarted {
                        task_id,
                        tool_call_id,
                        workflow,
                        ..
                    } => witness.matches_task_launch(
                        task_id,
                        tool_call_id.as_deref(),
                        workflow.as_ref(),
                    ),
                    Event::MonitorTaskStarted {
                        task_id,
                        tool_call_id,
                        ..
                    } => witness.matches_task_launch(task_id, Some(tool_call_id.as_str()), None),
                    _ => false,
                });
        let unavailable = match event {
            Event::AcpConnectionUnavailable {
                source,
                cause,
                phase,
                native_subject,
            } => Some((
                AcpConnectionUnavailability {
                    source: *source,
                    cause: *cause,
                    phase: *phase,
                },
                *native_subject,
            )),
            _ => None,
        };
        self.validate_shape(
            ControlKind::from_event(event),
            unavailable,
            resource_matches,
        )
    }

    pub fn validate_control(
        &self,
        kind: ControlKind<'_>,
        unavailable: Option<(AcpConnectionUnavailability, Option<NativeEventSubject>)>,
    ) -> anyhow::Result<()> {
        self.validate_shape(kind, unavailable, false)
    }

    fn validate_shape(
        &self,
        kind: ControlKind<'_>,
        unavailable: Option<(AcpConnectionUnavailability, Option<NativeEventSubject>)>,
        resource_matches: bool,
    ) -> anyhow::Result<()> {
        if let Some(prompt) = self.stopped_prompt {
            anyhow::ensure!(
                kind.is_submitted_stop_terminal()
                    && self.scope == EventScope::OperationCurrent
                    && self.operation.is_some_and(|stop| {
                        stop.correlation != prompt && stop.outcome.is_none()
                    })
                    && self.native_origin.is_some_and(|origin| {
                        origin
                            .owner
                            .is_some_and(|owner| owner.birth_fingerprint.is_some())
                    })
                    && self.native_prompt_id.is_none()
                    && self.output_uncertainty.is_none()
                    && matches!(
                        self.prompt_observation,
                        None | Some(AcpPromptObservation::Written { .. })
                    )
                    && !self.host_action
                    && !self.availability_denial
                    && self.native_autonomous.is_none(),
                "invalid admitted prompt settlement by a submitted Stop"
            );
        }
        anyhow::ensure!(
            self.autonomous_rate_limit.is_none()
                || (self.host_action
                    && self.native_autonomous.is_none()
                    && matches!(kind, ControlKind::Quota)),
            "autonomous quota repair requires a host quota event"
        );
        if let Some(legacy) = self.legacy_idle_quota {
            anyhow::ensure!(
                self.operation.is_none()
                    && self.native_prompt_id.is_none()
                    && self.native_autonomous.is_none()
                    && self.autonomous_rate_limit.is_none()
                    && self.child_provenance.is_none()
                    && match legacy {
                        LegacyIdleQuota::ObservedOutput => {
                            !self.host_action
                                && matches!(kind, ControlKind::AgentWork | ControlKind::Other)
                                && self.prompt_observation
                                    == Some(AcpPromptObservation::NoWrittenPrompt)
                                && self.native_origin.is_some_and(|origin| {
                                    origin
                                        .owner
                                        .is_some_and(|owner| owner.birth_fingerprint.is_some())
                                })
                                && self.reported_session_id.is_some()
                        }
                        LegacyIdleQuota::HostPark => {
                            self.host_action
                                && self.native_origin.is_none()
                                && matches!(kind, ControlKind::Quota)
                        }
                    },
                "legacy idle quota has conflicting or incomplete provenance"
            );
        }
        if let Some(autonomous) = self.native_autonomous.as_deref() {
            use super::control_protocol::NativeAutonomousPhase;
            anyhow::ensure!(
                self.scope == EventScope::HistoryOnly
                    && self.native_origin == Some(autonomous.identity.origin)
                    && self.reported_session_id.as_ref()
                        == Some(&autonomous.identity.root_session_id)
                    && autonomous.identity.ordinal > 0
                    && !autonomous.identity.run_id.is_nil()
                    && autonomous
                        .identity
                        .origin
                        .owner
                        .is_some_and(|owner| owner.birth_fingerprint.is_some())
                    && self.operation.is_none()
                    && self.native_prompt_id.is_none()
                    && self.clear_after_seq.is_none()
                    && self.output_uncertainty.is_none()
                    && self.resource_ref.is_none()
                    && self.resource_witness.is_none()
                    && self.child_provenance.is_none()
                    && !self.host_action
                    && !self.availability_denial
                    && match autonomous.phase {
                        NativeAutonomousPhase::Started =>
                            matches!(kind, ControlKind::Admission)
                                && autonomous.stop_reason.is_none(),
                        NativeAutonomousPhase::Ended => matches!(kind, ControlKind::Stopped(reason)
                        if reason == match autonomous.stop_reason.as_deref() {
                            Some("end_turn") => "agent_idle",
                            Some(reason) => reason,
                            None => "native_autonomous_ended",
                        }),
                    },
                "Native autonomous lifecycle has conflicting or incomplete private provenance"
            );
        }
        anyhow::ensure!(
            self.clear_after_seq.is_none()
                || (matches!(kind, ControlKind::Cleared)
                    && self.native_origin.is_some()
                    && !self.host_action),
            "conversation display cut requires a qualified clear"
        );
        if let Some(id) = self.native_prompt_id {
            let Some(AcpPromptObservation::Written { window_id }) = self.prompt_observation else {
                anyhow::bail!("Native prompt identity has no actual Written window");
            };
            anyhow::ensure!(
                id > 0
                    && self.native_origin.is_some_and(|origin| origin
                        .owner
                        .is_some_and(|owner| owner.birth_fingerprint.is_some()))
                    && self
                        .operation
                        .is_some_and(|operation| operation.outcome.is_some())
                    && self
                        .output_uncertainty
                        .is_none_or(|known| known == window_id)
                    && !self.host_action
                    && !self.availability_denial
                    && self.resource_ref.is_none()
                    && self.resource_witness.is_none(),
                "Native prompt identity has no qualified original outcome"
            );
        }
        anyhow::ensure!(
            !self.host_action
                || ((self.scope == EventScope::HistoryOnly
                    || (self.scope == EventScope::SessionCurrent
                        && matches!(kind, ControlKind::Switched)))
                    && self.native_origin.is_none()
                    && self.reported_session_id.is_none()
                    && self.operation.is_none()
                    && self.prompt_observation.is_none()
                    && self.output_uncertainty.is_none()
                    && (self.resource_ref.is_none()
                        || matches!(kind, ControlKind::ResourceTrackingEnd))
                    && self.resource_witness.is_none()
                    && !self.availability_denial),
            "host action cannot claim Native qualification"
        );
        anyhow::ensure!(
            self.resource_ref.is_none() || self.scope == EventScope::HistoryOnly,
            "resource history cannot grant current state"
        );
        if let Some(witness) = self.resource_witness.as_deref() {
            anyhow::ensure!(
                resource_matches
                    && self.resource_ref == Some(witness.allocation)
                    && self.native_origin == Some(witness.origin),
                "resource witness does not match its launch"
            );
        } else {
            anyhow::ensure!(
                self.resource_ref.is_none() || !matches!(kind, ControlKind::ResourceLaunch),
                "qualified resource launch has no first-I/O witness"
            );
        }
        let current = matches!(
            self.scope,
            EventScope::SessionCurrent | EventScope::OperationCurrent
        );
        anyhow::ensure!(
            !current
                || !matches!(kind, ControlKind::Unavailable { .. })
                || self.availability_denial,
            "current ACP unavailability requires a qualified denial"
        );
        if !self.availability_denial {
            return Ok(());
        }
        anyhow::ensure!(
            self.scope == EventScope::SessionCurrent
                && self.operation.is_none()
                && self.prompt_observation.is_none()
                && self.output_uncertainty.is_none()
                && self.resource_ref.is_none()
                && self.resource_witness.is_none(),
            "availability denial cannot carry positive operation or resource qualification"
        );
        let (observed, subject) = match (kind, unavailable) {
            (ControlKind::Unavailable { .. }, Some((observed, Some(subject)))) => {
                (observed, subject)
            }
            _ => anyhow::bail!("availability denial has no private control observation"),
        };
        let consistent = match subject.kind {
            crate::acp::state::NativeSubjectEvent::ChannelUnavailable(known) => known == observed,
            crate::acp::state::NativeSubjectEvent::AdmissionRefusal(refusal) => {
                refusal.observation() == observed
            }
            _ => false,
        };
        anyhow::ensure!(
            consistent,
            "availability denial differs from its private source"
        );
        Ok(())
    }

    pub fn encode_private(&self) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            !matches!(
                self.scope,
                EventScope::SessionCurrent | EventScope::OperationCurrent
            ) || self.native_origin.is_some()
                || self.availability_denial
                || self.host_action,
            "current ACP event has no Native source"
        );
        anyhow::ensure!(
            self.scope != EventScope::LegacyUnqualified || self.is_unqualified(),
            "legacy ACP event cannot carry qualification"
        );
        if self.is_unqualified() {
            anyhow::ensure!(
                matches!(
                    self.scope,
                    EventScope::LegacyUnqualified | EventScope::HistoryOnly
                ),
                "current ACP event has no qualification"
            );
            return Ok(None);
        }
        Ok(Some(serde_json::to_string(self)?))
    }

    pub fn decode_private(scope: i64, json: Option<&str>) -> anyhow::Result<Self> {
        let scope = EventScope::from_sql(scope)?;
        anyhow::ensure!(
            scope != EventScope::LegacyUnqualified || json.is_none(),
            "legacy ACP event cannot carry persisted qualification"
        );
        let mut metadata = match json {
            Some(json) => serde_json::from_str::<Self>(json)?,
            None => {
                anyhow::ensure!(
                    matches!(
                        scope,
                        EventScope::LegacyUnqualified | EventScope::HistoryOnly
                    ),
                    "current ACP event has no persisted qualification"
                );
                Self::history()
            }
        };
        metadata.scope = scope;
        anyhow::ensure!(
            matches!(
                scope,
                EventScope::LegacyUnqualified | EventScope::HistoryOnly
            ) || metadata.native_origin.is_some()
                || metadata.availability_denial
                || metadata.host_action,
            "current ACP event has no persisted qualification"
        );
        anyhow::ensure!(
            metadata.resource_ref.is_none() || scope == EventScope::HistoryOnly,
            "resource history cannot grant current state"
        );
        if let Some(witness) = metadata.resource_witness.as_deref() {
            anyhow::ensure!(
                metadata.resource_ref == Some(witness.allocation)
                    && metadata.native_origin == Some(witness.origin),
                "ACP resource witness differs from its event source"
            );
        }
        if let Some(child) = metadata.child_provenance.as_deref() {
            child.validate()?;
            anyhow::ensure!(
                metadata.native_origin == Some(child.origin)
                    && metadata
                        .reported_session_id
                        .as_ref()
                        .is_some_and(|reported| {
                            reported == child.parent() || reported == child.child()
                        })
                    && (scope == EventScope::HistoryOnly
                        || metadata.reported_session_id.as_ref() == Some(child.root())),
                "Native child provenance differs from its original frame"
            );
        }
        Ok(metadata)
    }
}

/// One payload allocation is shared by the drain, sink and public frame.
/// Frozen qualification travels in the channel, never in a parallel ledger.
#[derive(Debug)]
pub struct AcpEventData {
    pub event: Arc<Event>,
    pub metadata: EventMetadata,
    pub current_scope: Option<Arc<NativeRequestContext>>,
    pub constructor_scope: Option<Arc<crate::acp::establishment::NativeConstructorObservation>>,
    pub journal_publication: Option<oneshot::Sender<bool>>,
    pub pending_request: Option<Arc<super::acp_client::pending::PendingRequestPublication>>,
}

impl AcpEventData {
    pub fn from_host(event: Event) -> Self {
        let metadata = EventMetadata::host(&event);
        Self {
            event: Arc::new(event),
            metadata,
            current_scope: None,
            constructor_scope: None,
            journal_publication: None,
            pending_request: None,
        }
    }

    pub fn from_history(event: Event) -> Self {
        Self {
            event: Arc::new(event),
            metadata: EventMetadata::history(),
            current_scope: None,
            constructor_scope: None,
            journal_publication: None,
            pending_request: None,
        }
    }
}

/// Private SDK barriers do not allocate or masquerade as public Event payloads.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "The common SDK event must remain allocation-free"
)]
pub enum SdkEvent {
    Data(AcpEventData),
    EstablishmentClosed {
        delivery: Arc<EstablishmentDelivery>,
    },
    ControlPlaneLoss(ControlPlaneLoss),
}

pub struct ControlPlaneLoss {
    pub connection: Arc<crate::acp::acp_client::ConnectionState>,
    pub observation: crate::acp::state::AcpConnectionUnavailability,
    pub origin: Option<NativeEventOrigin>,
}

impl std::fmt::Debug for ControlPlaneLoss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlPlaneLoss")
            .field("observation", &self.observation)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub enum EstablishmentResolution {
    Pending,
    Applied(Arc<EstablishmentPostimage>),
    Retiring,
    Blocked,
    Superseded,
    Unconfirmed,
}

/// Never serialized as a public event. The drain handles this before any
/// retirement filtering, publication, or sequence allocation.
pub struct EstablishmentDelivery {
    pub attempt: Arc<EstablishmentAttempt>,
    pub receipt: Option<Arc<NativeEstablishmentReceipt>>,
    pub failure: Option<EstablishmentBlockReason>,
    pub first: u64,
    pub through: u64,
    pub original: bool,
    pub complete: bool,
    sealed_unissued: bool,
    resolution: watch::Sender<EstablishmentResolution>,
}

impl std::fmt::Debug for EstablishmentDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EstablishmentDelivery")
            .finish_non_exhaustive()
    }
}

impl EstablishmentDelivery {
    pub(super) fn definitive_failure(&self) -> bool {
        use super::establishment::NativeEstablishmentOutcome;

        match self.receipt.as_deref() {
            Some(receipt) => matches!(
                receipt.outcome,
                NativeEstablishmentOutcome::Failed {
                    reason: EstablishmentBlockReason::Rejected
                        | EstablishmentBlockReason::Unsupported
                        | EstablishmentBlockReason::NotIssued,
                }
            ),
            None => self.sealed_unissued,
        }
    }

    pub(in crate::acp) fn unissued_live_fresh(&self) -> bool {
        self.sealed_unissued
            && self.attempt.origin == super::establishment::EstablishmentOrigin::LiveFresh
    }

    pub fn resolve(&self, result: EstablishmentResolution) {
        self.resolution.send_replace(result);
    }

    pub async fn settled(&self) -> EstablishmentResolution {
        let mut result = self.resolution.subscribe();
        loop {
            let value = result.borrow().clone();
            if !matches!(value, EstablishmentResolution::Pending) {
                return value;
            }
            if result.changed().await.is_err() {
                return EstablishmentResolution::Unconfirmed;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RetirementCheckpoint {
    Native,
    PermanentForget(uuid::Uuid),
}

struct ProjectionWindow {
    attempt: Arc<EstablishmentAttempt>,
    receipt: Option<Arc<NativeEstablishmentReceipt>>,
    first: u64,
    original: bool,
    rpc_possible: bool,
    raw_first: Option<u64>,
    wire_range: Option<NativeReplayDelivery>,
    raw_seen: u64,
    wire_closed: bool,
    wire_forwarded: bool,
    lost: bool,
    delivery: Option<Arc<EstablishmentDelivery>>,
    sealed: bool,
    retirement_checkpoint: Option<RetirementCheckpoint>,
    clear_after_seq: Option<u64>,
}

impl ProjectionWindow {
    fn new(attempt: Arc<EstablishmentAttempt>, first: u64, original: bool) -> Self {
        Self {
            attempt,
            receipt: None,
            first,
            original,
            rpc_possible: !original,
            raw_first: None,
            wire_range: None,
            raw_seen: 0,
            wire_closed: false,
            wire_forwarded: false,
            lost: false,
            delivery: None,
            sealed: false,
            retirement_checkpoint: None,
            clear_after_seq: None,
        }
    }
}

#[derive(Default)]
struct Emissions {
    next: u64,
    verified_proxy: bool,
    window: Option<ProjectionWindow>,
    fresh_predecessor: Option<(
        ProjectionWindow,
        Option<crate::acp::event_store::ReplayCommit>,
    )>,
}

#[derive(Default)]
pub struct ProjectionState {
    /// What this worker makes its conversation with, recorded when its receipt is committed.
    origin: Mutex<WorkerOrigin>,
    emissions: Mutex<Emissions>,
    changed: tokio::sync::Notify,
    received: std::sync::atomic::AtomicU64,
    replay: Mutex<Option<crate::acp::event_store::ReplayCommit>>,
    #[cfg(test)]
    origin_observer: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Clone, Default)]
struct WorkerOrigin {
    adapter: Option<String>,
    store: Option<std::path::PathBuf>,
    store_agent: String,
    sandbox_roots: Option<crate::session::fork::SandboxStoreRoots>,
}

#[derive(Clone)]
struct ObservedOrigin {
    origin: crate::session::AcpOrigin,
    saw_transcript: bool,
}

impl ObservedOrigin {
    fn record(self, row: &mut crate::session::Instance) -> anyhow::Result<()> {
        anyhow::ensure!(
            row.acp_session_id.as_deref() == Some(self.origin.session_id.as_str()),
            super::establishment::EstablishmentRefusal::Superseded
        );
        row.acp_origin = Some(
            self.origin
                .keeping(row.acp_origin.as_ref(), || self.saw_transcript),
        );
        Ok(())
    }
}

impl std::fmt::Debug for ProjectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectionState").finish_non_exhaustive()
    }
}

impl ProjectionState {
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn for_applied_test(
        receipt: Arc<NativeEstablishmentReceipt>,
        postimage: EstablishmentPostimage,
    ) -> Self {
        let state = Self::default();
        let mut window = ProjectionWindow::new(Arc::clone(&receipt.attempt), 0, false);
        window.receipt = Some(Arc::clone(&receipt));
        window.delivery = Some(Arc::new(EstablishmentDelivery {
            attempt: Arc::clone(&receipt.attempt),
            receipt: Some(receipt),
            failure: None,
            first: 0,
            through: 0,
            original: false,
            complete: true,
            sealed_unissued: false,
            resolution: watch::channel(EstablishmentResolution::Applied(Arc::new(postimage))).0,
        }));
        state.emissions.lock().unwrap().window = Some(window);
        state
    }

    pub fn new(attempt: Option<Arc<EstablishmentAttempt>>) -> Self {
        let state = Self::default();
        if let Some(attempt) = attempt {
            state.emissions.lock().expect("SDK projection lock").window =
                Some(ProjectionWindow::new(attempt, 0, true));
        }
        state
    }

    pub fn read_only(attempt: Option<Arc<EstablishmentAttempt>>) -> Self {
        let state = Self::default();
        if let Some(attempt) = attempt {
            state.emissions.lock().expect("SDK projection lock").window =
                Some(ProjectionWindow::new(attempt, 0, false));
        }
        state
    }

    /// Observe the receipt's conversation before entering metadata publication guards.
    fn observe_origin(
        &self,
        source_id: &str,
        session_id: &str,
        attempt_id: super::establishment::AttemptId,
    ) -> Option<ObservedOrigin> {
        use crate::session::capture::store::{holds_transcript, transcript_layout, DirId};
        let observed = self.origin.lock().expect("worker origin lock").clone();
        if observed.adapter.is_none()
            && observed.store.is_none()
            && observed.sandbox_roots.is_none()
        {
            return None;
        }
        #[cfg(test)]
        if let Some(observer) = self.origin_observer.lock().unwrap().take() {
            observer();
        }
        let stored = observed
            .store
            .as_deref()
            .zip(transcript_layout(&observed.store_agent));
        let proved = observed
            .sandbox_roots
            .filter(|(store, root)| store.is_at(store.path()) && root.is_at(root.path()));
        let (store, transcript_root, sandbox_store) = if let Some((store, root)) = proved {
            let proof = crate::session::fork::AttestedSandboxStore {
                source_id: source_id.into(),
                attempt_id,
                native_agent: crate::acp::agent_profiles::resolve(&observed.store_agent)
                    .native_config_agent
                    .unwrap_or(&observed.store_agent)
                    .into(),
                store_root: store,
            };
            (
                Some(proof.store_root.path().into()),
                Some(root),
                Some(Box::new(proof)),
            )
        } else {
            let root =
                stored.and_then(|(store, layout)| DirId::leading_to(&store.join(layout.directory)));
            (observed.store.clone(), root, None)
        };
        let saw_transcript = sandbox_store.is_some()
            || stored.is_some_and(|(store, layout)| holds_transcript(layout, store, session_id));
        Some(ObservedOrigin {
            origin: crate::session::AcpOrigin {
                session_id: session_id.to_owned(),
                adapter: observed.adapter,
                store,
                transcript_root,
                sandbox_store,
                other_stores: Vec::new(),
            },
            saw_transcript,
        })
    }

    /// The canonical native store this launch writes its conversation to.
    pub(super) fn observe_conversation_store(
        &self,
        store: Option<std::path::PathBuf>,
        store_agent: &str,
        sandbox_roots: Option<crate::session::fork::SandboxStoreRoots>,
    ) {
        let mut origin = self.origin.lock().expect("worker origin lock");
        origin.store = store;
        origin.store_agent = store_agent.to_owned();
        origin.sandbox_roots = sandbox_roots;
    }

    /// The name the adapter reported at `initialize`.
    pub fn observe_adapter(&self, adapter: Option<String>) {
        self.origin.lock().expect("worker origin lock").adapter = adapter;
    }

    pub fn observe_verified_proxy(&self) {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .verified_proxy = true;
    }

    /// Freeze a failed, pre-hello constructor without discarding native evidence.
    pub fn seal_unissued_proxy_failure(&self) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if emissions.verified_proxy {
            return false;
        }
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if !window.original
            || window.rpc_possible
            || window.sealed
            || window.receipt.is_some()
            || window.delivery.is_some()
        {
            return false;
        }
        window.sealed = true;
        true
    }

    /// Initialize may close the window with NotIssued before sending any establishment RPC.
    pub fn seal_unissued_establishment(
        &self,
        attempt: &EstablishmentAttempt,
        producer: uuid::Uuid,
    ) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if !window.original
            || window.rpc_possible
            || !window.attempt.same_attempt(attempt)
            || window.attempt.producer != Some(producer)
            || window.receipt.is_some()
            || window.delivery.as_ref().is_some_and(|delivery| {
                delivery.failure != Some(EstablishmentBlockReason::NotIssued)
            })
        {
            return false;
        }
        window.sealed = true;
        true
    }

    pub fn observe_original_invocation(&self, attempt: Arc<EstablishmentAttempt>) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let first = emissions.next;
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if window.sealed
            || window.lost
            || window.raw_first.is_some()
            || window.delivery.is_some()
            || window.receipt.is_some()
            || !window.attempt.same_source(&attempt)
        {
            return false;
        }
        if !window.original {
            window.first = first;
        }
        window.attempt = attempt;
        window.original = true;
        window.rpc_possible = true;
        self.changed.notify_waiters();
        true
    }

    pub fn rpc_may_be_issued(&self, id: super::establishment::AttemptId) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if window.sealed || window.attempt.id != id {
            return false;
        }
        window.rpc_possible = true;
        true
    }

    /// Replace only a positively committed predecessor, never an unknown replay.
    /// The caller has already durably armed this exact Fresh attempt.
    pub fn begin(
        &self,
        attempt: Arc<EstablishmentAttempt>,
        predecessor: &Arc<EstablishmentDelivery>,
        postimage: &Arc<EstablishmentPostimage>,
        seal: &crate::acp::event_store::EstablishmentSeal,
    ) -> bool {
        use super::establishment::{EstablishmentOrigin, EstablishmentTarget};
        use std::sync::atomic::Ordering;
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_ref() else {
            return false;
        };
        let (Some(receipt), Some(delivery)) = (&window.receipt, &window.delivery) else {
            return false;
        };
        let applied = matches!(&*delivery.resolution.borrow(),
            EstablishmentResolution::Applied(current) if Arc::ptr_eq(current, postimage));
        if window.lost
            || window.sealed
            || !window.wire_closed
            || !window.wire_forwarded
            || !delivery.complete
            || delivery.failure.is_some()
            || !applied
            || !Arc::ptr_eq(delivery, predecessor)
            || !delivery
                .receipt
                .as_ref()
                .is_some_and(|original| Arc::ptr_eq(original, receipt))
            || delivery.attempt.as_ref() != window.attempt.as_ref()
            || receipt.attempt.as_ref() != window.attempt.as_ref()
            || !receipt.replay.closed
            || receipt.replay.lost
            || receipt.session_id().is_none()
            || !seal.matches(receipt)
            || postimage.attempt_id != window.attempt.id
            || self.received.load(Ordering::Acquire) != emissions.next
            || attempt.id == window.attempt.id
            || attempt.origin != EstablishmentOrigin::LiveFresh
            || attempt.target != EstablishmentTarget::New
            || attempt.preimage != postimage.choice
            || attempt.source_context != postimage.context
            || attempt.context != postimage.context
            || attempt.profile != window.attempt.profile
            || attempt.session_id != window.attempt.session_id
            || attempt.created_at != window.attempt.created_at
            || attempt.producer.is_none()
        {
            return false;
        }
        let first = emissions.next;
        let previous = emissions
            .window
            .replace(ProjectionWindow::new(attempt, first, true));
        emissions.fresh_predecessor = previous.map(|window| {
            (
                window,
                self.replay.lock().expect("original replay progress").take(),
            )
        });
        drop(emissions);
        self.changed.notify_waiters();
        true
    }

    /// The caller holds native row exclusion and has proved the exact Applied
    /// predecessor is again the lease's current scope.
    pub(super) fn restore_failed_live_fresh(
        &self,
        failed: &Arc<EstablishmentDelivery>,
        predecessor: &Arc<EstablishmentDelivery>,
    ) -> bool {
        use super::establishment::{EstablishmentOrigin, NativeEstablishmentOutcome};
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let matches = emissions.window.as_ref().is_some_and(|window| {
            window.attempt.origin == EstablishmentOrigin::LiveFresh
                && !window.lost
                && window
                    .delivery
                    .as_ref()
                    .is_some_and(|delivery| Arc::ptr_eq(delivery, failed))
                && failed.complete
                && matches!(
                    &*failed.resolution.borrow(),
                    EstablishmentResolution::Blocked
                )
                && if failed.unissued_live_fresh() {
                    window.sealed && !window.rpc_possible && window.receipt.is_none()
                } else {
                    !window.sealed
                        && failed.receipt.as_ref().is_some_and(|rejected| {
                            window.receipt.as_deref() == Some(rejected.as_ref())
                                && matches!(
                                    rejected.outcome,
                                    NativeEstablishmentOutcome::Failed {
                                        reason: EstablishmentBlockReason::Rejected
                                            | EstablishmentBlockReason::Unsupported
                                            | EstablishmentBlockReason::NotIssued,
                                    }
                                )
                                && rejected.replay.closed
                                && !rejected.replay.lost
                        })
                }
        }) && emissions
            .fresh_predecessor
            .as_ref()
            .is_some_and(|(window, _)| {
                window
                    .delivery
                    .as_ref()
                    .is_some_and(|delivery| Arc::ptr_eq(delivery, predecessor))
                    && matches!(
                        &*predecessor.resolution.borrow(),
                        EstablishmentResolution::Applied(_)
                    )
            });
        if !matches {
            return false;
        }
        let (previous, replay) = emissions
            .fresh_predecessor
            .take()
            .expect("matched predecessor");
        emissions.window = Some(previous);
        *self.replay.lock().expect("original replay progress") = replay;
        drop(emissions);
        self.changed.notify_waiters();
        true
    }

    pub fn emission_cut(&self) -> u64 {
        self.emissions.lock().expect("SDK projection lock").next
    }

    /// A processed frontier is not itself a native establishment permission.
    pub async fn processed_through(&self, cut: u64, deadline: tokio::time::Instant) -> bool {
        use std::sync::atomic::Ordering;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            if self.received.load(Ordering::Acquire) >= cut {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return false;
            }
        }
    }

    pub fn attempt(&self) -> Option<Arc<EstablishmentAttempt>> {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .map(|window| Arc::clone(&window.attempt))
    }

    pub fn receipt_snapshot(&self) -> Option<Arc<NativeEstablishmentReceipt>> {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .and_then(|window| window.receipt.clone())
    }

    pub fn autonomous_receipt(
        &self,
        origin: NativeEventOrigin,
        root_session_id: &str,
    ) -> Option<Arc<NativeEstablishmentReceipt>> {
        let emissions = self.emissions.lock().expect("SDK projection lock");
        let window = emissions.window.as_ref()?;
        let receipt = window.receipt.as_ref()?;
        (!window.lost
            && window.wire_closed
            && window.wire_forwarded
            && receipt.replay.closed
            && !receipt.replay.lost
            && receipt.session_id() == Some(root_session_id)
            && NativeEventOrigin::owned_attempt(&receipt.attempt, Some(receipt.owner))
                == Some(origin))
        .then(|| Arc::clone(receipt))
    }

    pub fn applied_clear_after_seq(
        &self,
        receipt: &NativeEstablishmentReceipt,
    ) -> anyhow::Result<u64> {
        use super::establishment::EstablishmentRefusal;
        let emissions = self.emissions.lock().expect("SDK projection lock");
        let window = emissions
            .window
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let delivery = window
            .delivery
            .as_ref()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        anyhow::ensure!(
            !window.lost
                && window.wire_closed
                && window.wire_forwarded
                && delivery.complete
                && delivery.failure.is_none()
                && window.receipt.as_deref() == Some(receipt)
                && window.receipt.as_ref().and_then(|known| known
                    .store
                    .as_ref()
                    .and_then(|store| store.exported_default_store.as_ref()))
                    == receipt
                        .store
                        .as_ref()
                        .and_then(|store| store.exported_default_store.as_ref())
                && matches!(&*delivery.resolution.borrow(),
                    EstablishmentResolution::Applied(postimage)
                        if postimage.attempt_id == receipt.attempt.id),
            EstablishmentRefusal::Unconfirmed
        );
        window
            .clear_after_seq
            .ok_or_else(|| EstablishmentRefusal::Unconfirmed.into())
    }

    pub fn failure_reason(&self) -> Option<EstablishmentBlockReason> {
        let emissions = self.emissions.lock().expect("SDK projection lock");
        match &emissions.window.as_ref()?.receipt.as_ref()?.outcome {
            super::establishment::NativeEstablishmentOutcome::Failed { reason } => Some(*reason),
            super::establishment::NativeEstablishmentOutcome::Succeeded { .. } => None,
        }
    }

    pub fn original_window(&self) -> Option<(Arc<EstablishmentAttempt>, u64)> {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .filter(|window| window.original)
            .map(|window| (Arc::clone(&window.attempt), window.first))
    }

    pub fn receipt(
        &self,
        receipt: Arc<NativeEstablishmentReceipt>,
        original_delivery: bool,
        range: NativeReplayDelivery,
    ) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if emissions.window.is_none() {
            let first = emissions.next;
            emissions.window = Some(ProjectionWindow::new(
                Arc::clone(&receipt.attempt),
                first,
                false,
            ));
        }
        let window = emissions.window.as_mut().expect("projection window exists");
        if window.sealed || window.delivery.is_some() {
            return false;
        }
        if !window.attempt.same_source(&receipt.attempt) {
            window.lost = true;
            return false;
        }
        if let Some(original) = &window.receipt {
            let same = original.as_ref() == receipt.as_ref()
                && original
                    .store
                    .as_ref()
                    .and_then(|store| store.exported_default_store.as_ref())
                    == receipt
                        .store
                        .as_ref()
                        .and_then(|store| store.exported_default_store.as_ref())
                && window.wire_range == Some(range);
            window.lost |= !same;
            return same;
        }
        window.attempt = Arc::clone(&receipt.attempt);
        window.original &= original_delivery;
        window.receipt = Some(receipt);
        window.lost |= !range.matches(window.receipt.as_ref().expect("captured receipt").replay);
        window.wire_range = Some(range);
        self.changed.notify_waiters();
        true
    }

    pub fn frame(&self, frame: &super::control_protocol::NativeReplayFrame) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if window.sealed || window.delivery.is_some() {
            return false;
        }
        if frame.attempt_id != window.attempt.id {
            window.lost = true;
            return false;
        }
        if window.raw_first.is_some() {
            window.lost |= window.raw_seen.checked_add(1) != Some(frame.ordinal);
        } else {
            window.raw_first = Some(frame.ordinal);
            window.lost |= frame.ordinal == 0;
        }
        window.lost |= window
            .wire_range
            .is_some_and(|range| frame.ordinal > range.through);
        window.raw_seen = frame.ordinal;
        !window.lost
    }

    pub fn close_wire(
        &self,
        attempt_id: super::establishment::AttemptId,
        closure: NativeReplayClosure,
        range: NativeReplayDelivery,
    ) {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_mut() else {
            return;
        };
        if window.sealed || window.delivery.is_some() {
            return;
        }
        let covered = match window.raw_first {
            Some(first) => {
                first <= range.after.saturating_add(1) && window.raw_seen == range.through
            }
            None => range.after == range.through,
        };
        let matches = window.attempt.id == attempt_id
            && range.matches(closure)
            && window.wire_range == Some(range)
            && covered
            && window
                .receipt
                .as_ref()
                .is_some_and(|receipt| receipt.replay == closure);
        window.lost |= !matches;
        window.wire_closed = matches;
        // Full current-tail delivery cannot manufacture a missing original prefix.
        window.original &= if closure.notifications == 0 {
            window.raw_first.is_none()
        } else {
            window.raw_first == Some(1) && window.raw_seen == closure.notifications
        };
        self.changed.notify_waiters();
    }

    pub fn lost(&self) {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if let Some(window) = emissions
            .window
            .as_mut()
            .filter(|window| window.delivery.is_none())
        {
            window.lost = true;
        }
        self.changed.notify_waiters();
    }

    fn processing_lost(&self) {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if let Some(window) = emissions.window.as_mut() {
            window.lost = true;
        }
    }

    pub fn wire_forwarded(&self, marker: &super::control_protocol::SessionReplayed) {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if let Some(window) = emissions.window.as_mut() {
            let matches = marker.attempt_id == window.attempt.id
                && window.wire_range == Some(marker.delivery)
                && window
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.replay == marker.closure);
            window.lost |= !matches;
            window.wire_forwarded = matches;
        }
        self.changed.notify_waiters();
    }

    pub fn control_ended(&self) {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        if let Some(window) = emissions
            .window
            .as_mut()
            .filter(|window| window.delivery.is_none() && !window.wire_forwarded)
        {
            window.lost = true;
        }
        self.changed.notify_waiters();
    }

    pub async fn wait_wire(&self) -> bool {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let emissions = self.emissions.lock().expect("SDK projection lock");
                match emissions.window.as_ref() {
                    Some(window) if window.wire_closed && window.wire_forwarded => {
                        return !window.lost
                    }
                    Some(window)
                        if !window.lost
                            && window
                                .receipt
                                .as_ref()
                                .is_some_and(|receipt| receipt.replay.closed) => {}
                    _ => return false,
                }
            }
            changed.await;
        }
    }

    pub fn retirement_checkpoint_pending(&self) -> bool {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .is_some_and(|window| {
                window.delivery.is_some() && window.retirement_checkpoint.is_none()
            })
    }

    pub fn finish_retirement_checkpoint(&self, delivery: &Arc<EstablishmentDelivery>) -> bool {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let Some(window) = emissions.window.as_mut() else {
            return false;
        };
        if !window.sealed
            || matches!(
                window.retirement_checkpoint,
                Some(RetirementCheckpoint::PermanentForget(_))
            )
            || !window
                .delivery
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, delivery))
        {
            return false;
        }
        window.retirement_checkpoint = Some(RetirementCheckpoint::Native);
        true
    }

    /// A committed permanent purge retires its exact stopped source, not a
    /// Native result or a checkpoint against the row that purge removed.
    pub(crate) fn finish_permanent_forget(
        &self,
        delivery: &Arc<EstablishmentDelivery>,
        proof: &crate::session::purge_owners::PermanentEstablishmentRetirement<'_>,
    ) -> anyhow::Result<()> {
        use super::establishment::EstablishmentRefusal;
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let window = emissions
            .window
            .as_mut()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        anyhow::ensure!(
            window.sealed
                && window
                    .delivery
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, delivery))
                && proof.matches(&window.attempt, window.receipt.as_deref())
                && proof.matches(&delivery.attempt, delivery.receipt.as_deref()),
            EstablishmentRefusal::Superseded
        );
        match window.retirement_checkpoint {
            Some(RetirementCheckpoint::Native) => return Ok(()),
            Some(RetirementCheckpoint::PermanentForget(token)) => {
                anyhow::ensure!(token == proof.token(), EstablishmentRefusal::Superseded);
            }
            None => {
                window.retirement_checkpoint =
                    Some(RetirementCheckpoint::PermanentForget(proof.token()));
            }
        }
        delivery.resolve(EstablishmentResolution::Retiring);
        drop(emissions);
        self.changed.notify_waiters();
        Ok(())
    }

    pub fn seal_retirement(&self) -> Option<Arc<EstablishmentDelivery>> {
        let mut emissions = self.emissions.lock().expect("SDK projection lock");
        let through = emissions.next;
        let window = emissions.window.as_mut()?;
        window.sealed = true;
        if let Some(delivery) = &window.delivery {
            return Some(Arc::clone(delivery));
        }
        let receipt = window.receipt.clone();
        let failure = match receipt.as_deref().map(|receipt| &receipt.outcome) {
            Some(super::establishment::NativeEstablishmentOutcome::Failed { reason }) => {
                Some(*reason)
            }
            Some(super::establishment::NativeEstablishmentOutcome::Succeeded { .. }) => None,
            None if window.original && !window.rpc_possible => {
                Some(EstablishmentBlockReason::NotIssued)
            }
            None => return None,
        };
        let sealed_unissued =
            receipt.is_none() && failure == Some(EstablishmentBlockReason::NotIssued);
        let (resolution, _) = watch::channel(EstablishmentResolution::Pending);
        let delivery = Arc::new(EstablishmentDelivery {
            attempt: Arc::clone(&window.attempt),
            receipt,
            failure,
            first: window.first,
            through,
            original: window.original,
            complete: false,
            sealed_unissued,
            resolution,
        });
        window.delivery = Some(Arc::clone(&delivery));
        self.changed.notify_waiters();
        Some(delivery)
    }

    pub fn has_unsettled_completion(&self) -> bool {
        let emissions = self.emissions.lock().expect("SDK projection lock");
        emissions
            .window
            .as_ref()
            .is_some_and(|window| match &window.delivery {
                Some(delivery) => matches!(
                    &*delivery.resolution.borrow(),
                    EstablishmentResolution::Pending
                ),
                None => window
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.replay.closed),
            })
    }

    pub fn has_completed_original(&self) -> bool {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .is_some_and(|window| {
                window.delivery.is_none()
                    && window
                        .receipt
                        .as_ref()
                        .is_some_and(|receipt| receipt.replay.closed)
            })
    }

    pub async fn original_delivered(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.has_completed_original() {
                return;
            }
            changed.await;
        }
    }

    pub async fn settled(&self) -> EstablishmentResolution {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let delivery = {
                let emissions = self.emissions.lock().expect("SDK projection lock");
                match emissions.window.as_ref() {
                    Some(window) if window.delivery.is_some() => window.delivery.clone(),
                    Some(window) if window.lost => return EstablishmentResolution::Unconfirmed,
                    _ => None,
                }
            };
            if let Some(delivery) = delivery {
                return delivery.settled().await;
            }
            changed.await;
        }
    }

    pub fn checkpoint_under_native_lock(
        &self,
        store: &dyn crate::session::SessionStore,
        sink: &dyn crate::acp::supervisor::BroadcastSink,
        destination: &crate::acp::state::NativeObservationScope,
    ) -> anyhow::Result<(
        EstablishmentResolution,
        crate::acp::state::NativeObservationScope,
        u64,
    )> {
        self.checkpoint(store, sink, destination, false)
    }

    pub fn retirement_checkpoint_under_native_lock(
        &self,
        store: &dyn crate::session::SessionStore,
        sink: &dyn crate::acp::supervisor::BroadcastSink,
        destination: &crate::acp::state::NativeObservationScope,
    ) -> anyhow::Result<(
        EstablishmentResolution,
        crate::acp::state::NativeObservationScope,
        u64,
    )> {
        self.checkpoint(store, sink, destination, true)
    }

    fn checkpoint(
        &self,
        store: &dyn crate::session::SessionStore,
        sink: &dyn crate::acp::supervisor::BroadcastSink,
        destination: &crate::acp::state::NativeObservationScope,
        retiring: bool,
    ) -> anyhow::Result<(
        EstablishmentResolution,
        crate::acp::state::NativeObservationScope,
        u64,
    )> {
        use super::establishment::{
            AcpEstablishment, EstablishmentRefusal, NativeEstablishmentOutcome,
        };
        let delivery = self.delivery().ok_or(EstablishmentRefusal::Unconfirmed)?;
        let id = &delivery.attempt.session_id;
        let mut replay = self.take_replay().unwrap_or_else(|| {
            crate::acp::event_store::ReplayCommit::new(
                Arc::clone(&delivery.attempt),
                delivery.first,
            )
        });
        if !delivery.complete {
            replay.reject();
        }
        let reason = delivery
            .failure
            .or_else(|| match &delivery.receipt.as_deref()?.outcome {
                NativeEstablishmentOutcome::Failed { reason } => Some(*reason),
                NativeEstablishmentOutcome::Succeeded { .. } => None,
            });
        let receipt = delivery.receipt.as_deref();
        let definitely_failed = delivery.definitive_failure();
        let blocked_reason = reason.unwrap_or(EstablishmentBlockReason::ReplayUnconfirmed);
        let mut observed_origin = receipt
            .filter(|_| reason.is_none())
            .and_then(|receipt| self.observe_origin(id, receipt.session_id()?, receipt.attempt.id));
        let mut resolved = None;
        let mut certified_clear_after_seq = None;
        let mut apply = |rows: &mut Vec<crate::session::Instance>,
                         _: &mut Vec<crate::session::Group>| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == *id)
                .ok_or(crate::session::SessionGone)?;
            anyhow::ensure!(
                self.emissions
                    .lock()
                    .expect("SDK projection lock")
                    .window
                    .as_ref()
                    .is_some_and(|window| {
                        window
                            .delivery
                            .as_ref()
                            .is_some_and(|known| Arc::ptr_eq(known, &delivery))
                            && window.receipt.as_deref() == receipt
                    }),
                EstablishmentRefusal::Superseded
            );
            anyhow::ensure!(
                destination.context
                    == crate::acp::state::NativeEventContext::capture(row, store.storage())?
                    && delivery
                        .attempt
                        .matches_physical_source(row, store.storage())?,
                EstablishmentRefusal::Superseded
            );
            let already_applied = receipt.is_some_and(|receipt| {
                row.acp_establishment
                    == Some(AcpEstablishment::Applied {
                        attempt_id: receipt.attempt.id,
                    })
            });
            let already_blocked = matches!(&row.acp_establishment,
                Some(AcpEstablishment::Blocked { attempt, reason, .. })
                    if attempt.same_source(&delivery.attempt)
                        && *reason == blocked_reason
                        && attempt.context == destination.context
                        && attempt.destination.matches(row));
            let already_restored = definitely_failed
                && delivery.attempt.generation == row.lifecycle_generation
                && row.matches_restored_acp_establishment(&delivery.attempt);
            let pending_matches = matches!(&row.acp_establishment,
                Some(AcpEstablishment::Pending { attempt, .. })
                    if attempt.same_source(&delivery.attempt)
                        && attempt.context == destination.context
                        && attempt.generation == row.lifecycle_generation
                        && attempt.destination == delivery.attempt.destination
                        && attempt.destination.matches(row));
            anyhow::ensure!(
                pending_matches || already_applied || already_blocked || already_restored,
                EstablishmentRefusal::Superseded
            );
            anyhow::ensure!(
                destination.choice.as_ref().is_some_and(|choice| {
                    choice.matches(row) || (already_blocked && choice.selection_matches(row))
                }) || already_applied
                    || already_restored
                    || (delivery.unissued_live_fresh()
                        && destination.choice.as_deref() == Some(&delivery.attempt.preimage)),
                EstablishmentRefusal::Superseded
            );
            if retiring && already_applied {
                let postimage = receipt
                    .ok_or(EstablishmentRefusal::Unconfirmed)?
                    .postimage(destination.context)?;
                anyhow::ensure!(
                    postimage.matches(row, store.storage())?,
                    EstablishmentRefusal::Superseded
                );
                // Existing Applied authority needs no new replay or readiness grant.
                resolved = Some((
                    EstablishmentResolution::Retiring,
                    crate::acp::state::NativeObservationScope::capture(row, store.storage())?,
                    row.lifecycle_generation,
                ));
                return Ok(());
            }
            let seal = if reason.is_none() && !already_blocked {
                if let (Some(receipt), Some(journal)) = (receipt, sink.establishment_store()) {
                    match journal.establishment_seal(receipt) {
                        Ok(seal) => Some(seal),
                        Err(error) if error.is::<EstablishmentRefusal>() => {
                            if delivery.original && !already_applied {
                                match journal.seal_establishment(&replay, &delivery) {
                                    Ok(seal) => Some(seal),
                                    Err(error) if error.is::<EstablishmentRefusal>() => None,
                                    Err(error) => return Err(error),
                                }
                            } else {
                                None
                            }
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                }
            } else {
                None
            };
            anyhow::ensure!(
                !already_applied || seal.is_some(),
                EstablishmentRefusal::Unconfirmed
            );
            certified_clear_after_seq = seal.as_ref().and_then(|seal| seal.clear_after_seq().ok());
            let resolution = if let (Some(receipt), Some(seal)) = (receipt, seal.as_ref()) {
                let postimage = row.commit_acp_establishment(
                    store.storage(),
                    receipt,
                    seal,
                    destination.context,
                )?;
                if !already_applied {
                    if let Some(observed) = observed_origin.take() {
                        observed.record(row)?;
                    }
                }
                EstablishmentResolution::Applied(Arc::new(postimage))
            } else if already_blocked || already_restored {
                EstablishmentResolution::Blocked
            } else {
                let current = match &row.acp_establishment {
                    Some(AcpEstablishment::Pending { attempt, .. })
                        if attempt.same_source(&delivery.attempt) =>
                    {
                        attempt.as_ref().clone()
                    }
                    _ => anyhow::bail!(EstablishmentRefusal::Superseded),
                };
                if !definitely_failed
                    || !row.restore_failed_acp_establishment(
                        store.storage(),
                        &current,
                        blocked_reason,
                    )?
                {
                    row.block_acp_establishment(store.storage(), &current, blocked_reason)?;
                }
                EstablishmentResolution::Blocked
            };
            if retiring
                && definitely_failed
                && blocked_reason == EstablishmentBlockReason::NotIssued
                && delivery.attempt.can_retry_unissued()
            {
                row.release_unissued_acp_selection(store.storage(), &delivery.attempt)?;
            }
            let scope = crate::acp::state::NativeObservationScope::capture(row, store.storage())?;
            resolved = Some((resolution, scope, row.lifecycle_generation));
            Ok(())
        };
        let committed = store.commit_metadata_checkpoint(&mut apply);
        self.retain_replay(Some(replay));
        match committed {
            Ok(()) => {
                let resolved = resolved.ok_or(EstablishmentRefusal::Unconfirmed)?;
                if matches!(&resolved.0, EstablishmentResolution::Applied(_)) {
                    let mut emissions = self.emissions.lock().expect("SDK projection lock");
                    let window = emissions
                        .window
                        .as_mut()
                        .ok_or(EstablishmentRefusal::Unconfirmed)?;
                    anyhow::ensure!(
                        window
                            .delivery
                            .as_ref()
                            .is_some_and(|known| Arc::ptr_eq(known, &delivery))
                            && window.receipt.as_deref() == receipt,
                        EstablishmentRefusal::Superseded
                    );
                    window.clear_after_seq = certified_clear_after_seq;
                    emissions.fresh_predecessor = None;
                }
                Ok(resolved)
            }
            Err(error) if error.is::<crate::session::SessionCommitApplied>() => {
                let (_, scope, _) = resolved.ok_or(EstablishmentRefusal::Unconfirmed)?;
                let rows = store.storage().load_instances_complete()?;
                let row = rows
                    .iter()
                    .find(|row| row.id == *id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    scope.context
                        == crate::acp::state::NativeEventContext::capture(row, store.storage())?
                        && scope
                            .choice
                            .as_ref()
                            .is_some_and(|choice| choice.matches(row)),
                    EstablishmentRefusal::Superseded
                );
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    pub fn delivery(&self) -> Option<Arc<EstablishmentDelivery>> {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .and_then(|window| window.delivery.clone())
    }

    pub fn original_range_contains(&self, ordinal: u64) -> bool {
        self.emissions
            .lock()
            .expect("SDK projection lock")
            .window
            .as_ref()
            .is_some_and(|window| {
                window.original
                    && ordinal >= window.first
                    && window
                        .delivery
                        .as_ref()
                        .is_none_or(|delivery| ordinal < delivery.through)
            })
    }

    pub fn received_event(&self) -> Option<ProcessedEvent<'_>> {
        let ordinal = self.received.load(std::sync::atomic::Ordering::Acquire);
        if ordinal == u64::MAX {
            self.lost();
            return None;
        }
        Some(ProcessedEvent {
            state: self,
            ordinal,
            complete: false,
        })
    }

    pub fn take_replay(&self) -> Option<crate::acp::event_store::ReplayCommit> {
        self.replay.lock().expect("original replay progress").take()
    }

    pub fn retain_replay(&self, replay: Option<crate::acp::event_store::ReplayCommit>) {
        *self.replay.lock().expect("original replay progress") = replay;
    }

    pub fn applied(&self) -> Option<Arc<EstablishmentPostimage>> {
        let delivery = {
            let emissions = self.emissions.lock().expect("SDK projection lock");
            let window = emissions.window.as_ref()?;
            if window.lost {
                return None;
            }
            window.delivery.clone()?
        };
        let resolution = delivery.resolution.borrow();
        match &*resolution {
            EstablishmentResolution::Applied(postimage) => Some(Arc::clone(postimage)),
            _ => None,
        }
    }
}

/// One consumer owns the SDK receiver. Dropping an interrupted publication
/// rejects its projection before advancing the processed frontier.
pub struct ProcessedEvent<'a> {
    state: &'a ProjectionState,
    ordinal: u64,
    complete: bool,
}

impl ProcessedEvent<'_> {
    pub fn ordinal(&self) -> u64 {
        self.ordinal
    }

    pub fn complete(&mut self) {
        self.complete = true;
    }
}

impl Drop for ProcessedEvent<'_> {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        if !self.complete {
            self.state.processing_lost();
        }
        if self
            .state
            .received
            .compare_exchange(
                self.ordinal,
                self.ordinal + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            self.state.processing_lost();
        }
        self.state.changed.notify_waiters();
    }
}

#[derive(Clone, Debug)]
pub struct EventSender {
    inner: mpsc::Sender<SdkEvent>,
    projection: Option<Arc<ProjectionState>>,
    metadata: EventMetadata,
    current_scope: Option<Arc<NativeRequestContext>>,
    constructor_scope: Option<Arc<crate::acp::establishment::NativeConstructorObservation>>,
}

impl From<mpsc::Sender<SdkEvent>> for EventSender {
    fn from(inner: mpsc::Sender<SdkEvent>) -> Self {
        Self {
            inner,
            projection: None,
            metadata: EventMetadata::history(),
            current_scope: None,
            constructor_scope: None,
        }
    }
}

impl EventSender {
    pub fn tracked(
        inner: mpsc::Sender<SdkEvent>,
        projection: Arc<ProjectionState>,
        owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    ) -> Self {
        let mut metadata = EventMetadata::history();
        if let Some(origin) = projection
            .attempt()
            .and_then(|attempt| NativeEventOrigin::owned_attempt(&attempt, owner))
        {
            metadata.native_origin = Some(origin);
        }
        Self {
            inner,
            projection: Some(projection),
            metadata,
            current_scope: None,
            constructor_scope: None,
        }
    }

    pub fn projection(&self) -> Option<&Arc<ProjectionState>> {
        self.projection.as_ref()
    }

    pub fn with_context(&self, context: Option<Arc<NativeRequestContext>>) -> Self {
        let Some(context) = context else {
            return self.with_metadata(EventMetadata::history());
        };
        let mut sender = self.clone();
        let origin = context.origin();
        let scope = if origin.is_none() {
            EventScope::HistoryOnly
        } else {
            match &context.scope {
                NativeRequestScope::Observation if context.has_current_callback() => {
                    EventScope::SessionCurrent
                }
                NativeRequestScope::Session { .. } => EventScope::SessionCurrent,
                NativeRequestScope::Observation => EventScope::HistoryOnly,
                _ => EventScope::OperationCurrent,
            }
        };
        sender.metadata = EventMetadata {
            scope,
            native_origin: origin,
            native_prompt_id: None,
            reported_session_id: None,
            operation: context
                .correlation()
                .map(|correlation| AcpOperationMetadata {
                    correlation,
                    outcome: None,
                }),
            stopped_prompt: None,
            prompt_observation: None,
            output_uncertainty: None,
            clear_after_seq: None,
            resource_ref: None,
            resource_witness: None,
            child_provenance: None,
            availability_denial: false,
            host_action: false,
            native_autonomous: None,
            autonomous_rate_limit: None,
            legacy_idle_quota: None,
        };
        sender.current_scope = Some(context);
        sender.constructor_scope = None;
        sender
    }

    pub fn with_clear_after_seq(&self, seq: u64) -> Self {
        let mut sender = self.clone();
        sender.metadata.clear_after_seq = Some(seq);
        sender
    }

    pub fn with_resource_witness(
        &self,
        witness: Arc<crate::acp::establishment::NativeResourceWitness>,
    ) -> Self {
        let mut sender = self.with_resource_reference(&witness);
        sender.metadata.resource_witness = Some(witness);
        sender
    }

    pub fn with_resource_reference(
        &self,
        witness: &crate::acp::establishment::NativeResourceWitness,
    ) -> Self {
        let mut metadata = EventMetadata::history();
        metadata.native_origin = Some(witness.origin);
        metadata.resource_ref = Some(witness.allocation);
        self.with_metadata(metadata)
    }

    pub fn with_constructor(
        &self,
        context: Arc<crate::acp::establishment::NativeConstructorObservation>,
    ) -> Self {
        let mut sender = self.with_metadata(EventMetadata::history());
        sender.metadata.scope = EventScope::SessionCurrent;
        sender.metadata.native_origin = Some(context.origin());
        sender.constructor_scope = Some(context);
        sender
    }

    pub fn with_autonomous(
        &self,
        metadata: EventMetadata,
        constructor: Option<Arc<crate::acp::establishment::NativeConstructorObservation>>,
    ) -> Self {
        let mut sender = self.with_metadata(metadata);
        sender.constructor_scope = constructor;
        sender
    }

    pub fn with_metadata(&self, metadata: EventMetadata) -> Self {
        let mut sender = self.clone();
        sender.metadata = metadata;
        sender.current_scope = None;
        sender.constructor_scope = None;
        sender
    }

    pub fn with_scoped_metadata(
        &self,
        metadata: EventMetadata,
        context: Option<Arc<NativeRequestContext>>,
    ) -> Self {
        let mut sender = self.clone();
        sender.metadata = metadata;
        sender.current_scope = context;
        sender.constructor_scope = None;
        sender
    }

    pub fn set_native_completion(
        &mut self,
        evidence: &super::control_protocol::NativePromptCompletionEvidence,
    ) {
        self.metadata.native_prompt_id = Some(evidence.prompt_req_id);
        self.metadata.prompt_observation = Some(AcpPromptObservation::Written {
            window_id: evidence.window_id,
        });
        self.metadata.output_uncertainty = evidence.uncertain_output.then_some(evidence.window_id);
    }

    /// Retain the written window for visual tool settlement without claiming a Native result.
    pub(super) fn set_native_stop_window(&mut self, window_id: AcpPromptWindowId) {
        self.metadata
            .prompt_observation
            .get_or_insert(AcpPromptObservation::Written { window_id });
    }

    pub fn historical(&self) -> Self {
        self.with_metadata(self.metadata.clone().historical())
    }

    pub fn with_outcome(&self, outcome: AcpOriginalRequestResult) -> Self {
        let mut sender = self.clone();
        if let Some(operation) = sender.metadata.operation.as_mut() {
            operation.outcome = Some(outcome);
        }
        sender
    }

    pub async fn send(&self, event: Event) -> Result<(), mpsc::error::SendError<()>> {
        let permit = self.reserve().await?;
        let current = self
            .current_scope
            .as_deref()
            .map(NativeRequestContext::try_effect_guard)
            .transpose();
        let constructor = self
            .constructor_scope
            .as_deref()
            .map(|context| context.try_publication_guard())
            .transpose();
        let stale = current
            .as_ref()
            .is_err_and(|error| !error.is::<crate::process::worker_registry::RegistryBusy>())
            || constructor
                .as_ref()
                .is_err_and(|error| !error.is::<crate::process::worker_registry::RegistryBusy>());
        let permit = if stale { permit.historical() } else { permit };
        permit.send(event);
        Ok(())
    }

    pub async fn reserve(&self) -> Result<EventPermit<'_>, mpsc::error::SendError<()>> {
        let permit = self.inner.reserve().await.inspect_err(|_| {
            if let Some(state) = &self.projection {
                state.lost()
            }
        })?;
        Ok(EventPermit {
            permit,
            projection: self.projection.as_deref(),
            metadata: self.metadata.clone(),
            current_scope: self.current_scope.as_ref(),
            constructor_scope: self.constructor_scope.as_ref(),
        })
    }

    pub async fn reserve_many(
        &self,
        count: usize,
    ) -> Result<impl Iterator<Item = EventPermit<'_>>, mpsc::error::SendError<()>> {
        let permits = self.inner.reserve_many(count).await.inspect_err(|_| {
            if let Some(state) = &self.projection {
                state.lost()
            }
        })?;
        Ok(permits.map(|permit| EventPermit {
            permit,
            projection: self.projection.as_deref(),
            metadata: self.metadata.clone(),
            current_scope: self.current_scope.as_ref(),
            constructor_scope: self.constructor_scope.as_ref(),
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }
    pub async fn closed(&self) {
        self.inner.closed().await
    }

    pub fn downgrade(&self) -> WeakEventSender {
        WeakEventSender {
            inner: self.inner.downgrade(),
            projection: self.projection.as_ref().map(Arc::downgrade),
            metadata: self.metadata.clone(),
            current_scope: self.current_scope.clone(),
            constructor_scope: self.constructor_scope.clone(),
        }
    }

    /// The permit and short emission mutex linearize the closure behind every
    /// required projected value; neither is held across another await.
    pub async fn send_control_plane_loss(
        &self,
        connection: Arc<crate::acp::acp_client::ConnectionState>,
        observation: crate::acp::state::AcpConnectionUnavailability,
    ) -> Result<(), mpsc::error::SendError<()>> {
        let origin = connection
            .observed_native_origin()
            .or(self.metadata.native_origin);
        let permit = self.inner.reserve().await?;
        permit.send(SdkEvent::ControlPlaneLoss(ControlPlaneLoss {
            connection,
            observation,
            origin,
        }));
        Ok(())
    }

    pub async fn close_establishment(
        &self,
        failure: Option<EstablishmentBlockReason>,
    ) -> Option<Arc<EstablishmentDelivery>> {
        let state = self.projection.as_ref()?;
        let permit = self.inner.reserve().await.ok();
        let mut emissions = state.emissions.lock().expect("SDK projection lock");
        let through = emissions.next;
        let window = emissions.window.as_mut()?;
        if let Some(delivery) = &window.delivery {
            return Some(Arc::clone(delivery));
        }
        let sealed_unissued = failure == Some(EstablishmentBlockReason::NotIssued)
            && window.original
            && !window.rpc_possible
            && window.receipt.is_none();
        if sealed_unissued {
            window.sealed = true;
        }
        window.lost |= permit.is_none();
        let (resolution, _) = watch::channel(EstablishmentResolution::Pending);
        let delivery = Arc::new(EstablishmentDelivery {
            attempt: Arc::clone(&window.attempt),
            receipt: window.receipt.clone(),
            failure,
            first: window.first,
            through,
            original: window.original,
            // A sealed Live Fresh never entered the wire, so there is no wire
            // replay boundary to wait for. The drain still checks the SDK cut.
            complete: !window.lost
                && (window.wire_closed
                    || (sealed_unissued
                        && window.attempt.origin
                            == super::establishment::EstablishmentOrigin::LiveFresh)),
            sealed_unissued,
            resolution,
        });
        window.delivery = Some(Arc::clone(&delivery));
        if let Some(permit) = permit {
            permit.send(SdkEvent::EstablishmentClosed {
                delivery: Arc::clone(&delivery),
            });
        } else {
            delivery.resolve(EstablishmentResolution::Unconfirmed);
        }
        state.changed.notify_waiters();
        Some(delivery)
    }
}

pub struct EventPermit<'a> {
    permit: mpsc::Permit<'a, SdkEvent>,
    projection: Option<&'a ProjectionState>,
    metadata: EventMetadata,
    current_scope: Option<&'a Arc<NativeRequestContext>>,
    constructor_scope: Option<&'a Arc<crate::acp::establishment::NativeConstructorObservation>>,
}

impl EventPermit<'_> {
    pub fn with_metadata(mut self, metadata: EventMetadata) -> Self {
        self.metadata = metadata;
        self.current_scope = None;
        self.constructor_scope = None;
        self
    }

    pub fn historical(mut self) -> Self {
        self.metadata = self.metadata.historical();
        self.current_scope = None;
        self.constructor_scope = None;
        self
    }

    pub fn send(self, event: Event) {
        self.send_data(event, None);
    }

    pub fn send_logical_admission(self, journal_publication: oneshot::Sender<bool>) {
        self.send_data(Event::ThinkingStarted, Some(journal_publication));
    }

    pub(super) fn send_data(
        self,
        mut event: Event,
        journal_publication: Option<oneshot::Sender<bool>>,
    ) {
        if event.native_subject().is_none() {
            if let Some(origin) = self.metadata.native_origin {
                event.set_native_subject(crate::acp::state::NativeEventSubject::channel(
                    origin.context,
                    origin.owner,
                    &event,
                ));
            }
        }
        let data = AcpEventData {
            event: Arc::new(event),
            metadata: self.metadata,
            current_scope: self.current_scope.cloned(),
            constructor_scope: self.constructor_scope.cloned(),
            journal_publication,
            pending_request: None,
        };
        Self::send_frame(self.permit, self.projection, data);
    }

    pub fn send_pending_request(
        self,
        publication: Arc<super::acp_client::pending::PendingRequestPublication>,
    ) {
        let data = AcpEventData {
            event: Arc::clone(publication.event()),
            metadata: publication.metadata(),
            current_scope: None,
            constructor_scope: None,
            journal_publication: None,
            pending_request: Some(publication),
        };
        Self::send_frame(self.permit, self.projection, data);
    }

    fn send_frame(
        permit: mpsc::Permit<'_, SdkEvent>,
        projection: Option<&ProjectionState>,
        data: AcpEventData,
    ) {
        let data = SdkEvent::Data(data);
        if let Some(state) = projection {
            let mut emissions = state.emissions.lock().expect("SDK projection lock");
            if let Some(next) = emissions.next.checked_add(1) {
                emissions.next = next;
            } else if let Some(window) = &mut emissions.window {
                window.lost = true;
            }
            permit.send(data);
        } else {
            permit.send(data);
        }
    }
}

#[derive(Clone, Debug)]
pub struct WeakEventSender {
    inner: mpsc::WeakSender<SdkEvent>,
    projection: Option<Weak<ProjectionState>>,
    metadata: EventMetadata,
    current_scope: Option<Arc<NativeRequestContext>>,
    constructor_scope: Option<Arc<crate::acp::establishment::NativeConstructorObservation>>,
}

impl From<mpsc::WeakSender<SdkEvent>> for WeakEventSender {
    fn from(inner: mpsc::WeakSender<SdkEvent>) -> Self {
        Self {
            inner,
            projection: None,
            metadata: EventMetadata::history(),
            current_scope: None,
            constructor_scope: None,
        }
    }
}

impl WeakEventSender {
    pub fn upgrade(&self) -> Option<EventSender> {
        let inner = self.inner.upgrade()?;
        let projection = match &self.projection {
            Some(state) => Some(state.upgrade()?),
            None => None,
        };
        Some(EventSender {
            inner,
            projection,
            metadata: self.metadata.clone(),
            current_scope: self.current_scope.clone(),
            constructor_scope: self.constructor_scope.clone(),
        })
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::acp::state::BackgroundAgentStatus;
    use crate::session::SessionStore;

    struct OriginStore {
        storage: crate::session::Storage,
        rows: Mutex<Vec<crate::session::Instance>>,
    }

    impl SessionStore for OriginStore {
        fn storage(&self) -> &crate::session::Storage {
            &self.storage
        }

        fn load(&self) -> anyhow::Result<Vec<crate::session::Instance>> {
            Ok(self.rows.lock().unwrap().clone())
        }

        fn try_load(&self) -> anyhow::Result<Option<Vec<crate::session::Instance>>> {
            match self.rows.try_lock() {
                Ok(rows) => Ok(Some(rows.clone())),
                Err(std::sync::TryLockError::WouldBlock) => Ok(None),
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    anyhow::bail!("origin store lock is poisoned")
                }
            }
        }

        fn check_available(&self) -> anyhow::Result<()> {
            self.storage.check_available()
        }

        fn configuration(&self, profile: Option<&str>) -> anyhow::Result<crate::session::Config> {
            self.storage.configuration(profile)
        }

        fn managed_capture_store_is_exclusive(
            &self,
            current: &crate::session::Instance,
            backend: crate::agents::SessionCaptureBackend,
            current_store: &std::path::Path,
        ) -> anyhow::Result<bool> {
            self.storage
                .managed_capture_store_is_exclusive(current, backend, current_store)
        }

        fn commit_sandbox_checkpoint(
            &self,
            checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
        ) -> anyhow::Result<()> {
            self.storage.commit_sandbox_checkpoint(checkpoint)
        }

        fn migrate_sandbox_store(
            &self,
            id: &str,
            runtime: &crate::containers::ContainerRuntime,
        ) -> anyhow::Result<()> {
            self.storage.migrate_sandbox_store(id, runtime)
        }

        fn commit(&self, mutation: &mut crate::session::SessionMutation<'_>) -> anyhow::Result<()> {
            let mut rows = self.rows.lock().unwrap();
            let mut next = rows.clone();
            mutation(&mut next, &mut Vec::new())?;
            *rows = next;
            Ok(())
        }
    }

    struct OriginSink(Arc<crate::acp::event_store::EventStore>);

    impl crate::acp::supervisor::BroadcastSink for OriginSink {
        fn publish(&self, _: &str, _: u64, _: &AcpEventData) {}

        fn establishment_store(&self) -> Option<Arc<crate::acp::event_store::EventStore>> {
            Some(Arc::clone(&self.0))
        }
    }

    async fn origin_checkpoint_fixture(
        configure: impl FnOnce(
            &mut crate::session::Instance,
        ) -> Option<crate::session::ExecutionBinding>,
    ) -> (
        Arc<OriginStore>,
        Arc<ProjectionState>,
        crate::acp::state::NativeObservationScope,
        OriginSink,
    ) {
        use crate::acp::establishment::{
            AcpEstablishment, AuthorityKey, AuthorityPhase, EstablishmentOrigin,
            EstablishmentTarget, NativeEstablishmentOutcome,
        };
        use crate::acp::state::{NativeBindingState, NativeEventContext, NativeObservationScope};

        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = crate::session::Instance::new("origin", "/tmp");
        row.source_profile = storage.profile().to_owned();
        let execution = configure(&mut row);
        let context = NativeEventContext::capture(&row, &storage).unwrap();
        let id = uuid::Uuid::new_v4().to_string().parse().unwrap();
        let preimage = NativeBindingState::capture(&row);
        let mut destination = preimage.clone();
        destination.authority = Some(AuthorityKey {
            id,
            phase: AuthorityPhase::Pending,
        });
        let attempt = Arc::new(EstablishmentAttempt {
            id,
            profile: storage.profile().to_owned(),
            session_id: row.id.clone(),
            created_at: row.created_at,
            source_context: context,
            context,
            generation: row.lifecycle_generation,
            preimage,
            destination,
            target: EstablishmentTarget::New,
            origin: EstablishmentOrigin::Fresh,
            producer: Some(uuid::Uuid::new_v4()),
            switch_source: None,
        });
        row.acp_establishment = Some(AcpEstablishment::Pending {
            attempt: Box::new(attempt.as_ref().clone()),
            dispatch: None,
        });
        let scope = NativeObservationScope::capture(&row, &storage).unwrap();
        let receipt = Arc::new(NativeEstablishmentReceipt {
            attempt: Arc::clone(&attempt),
            owner: crate::acp::supervisor::test_support::attested_test_identity(1234, 1),
            store: execution,
            transcript_shared_with_cli: Some(false),
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: "selected".into(),
            },
            replay: NativeReplayClosure {
                notifications: 0,
                closed: true,
                lost: false,
            },
        });
        let projection = Arc::new(ProjectionState::new(Some(attempt)));
        projection.observe_adapter(Some("recorded-adapter".into()));
        deliver_origin_receipt(&projection, receipt, true).await;
        (
            Arc::new(OriginStore {
                storage,
                rows: Mutex::new(vec![row, crate::session::Instance::new("other", "/tmp")]),
            }),
            projection,
            scope,
            OriginSink(Arc::new(
                crate::acp::event_store::EventStore::temporary_for_test(100).unwrap(),
            )),
        )
    }

    // Start at the projection's decoded receipt boundary, not the runner socket.
    async fn deliver_origin_receipt(
        projection: &Arc<ProjectionState>,
        receipt: Arc<NativeEstablishmentReceipt>,
        original: bool,
    ) -> Arc<EstablishmentDelivery> {
        let marker = super::super::control_protocol::SessionReplayed {
            attempt_id: receipt.attempt.id,
            closure: receipt.replay,
            delivery: NativeReplayDelivery::original(receipt.replay),
        };
        let owner = receipt.owner;
        assert!(projection.receipt(receipt, original, marker.delivery));
        projection.close_wire(marker.attempt_id, marker.closure, marker.delivery);
        projection.wire_forwarded(&marker);
        let (tx, mut rx) = mpsc::channel(1);
        let sender = EventSender::tracked(tx, Arc::clone(projection), Some(owner));
        let closed = sender.close_establishment(None).await.unwrap();
        let SdkEvent::EstablishmentClosed { delivery } = rx.try_recv().unwrap() else {
            panic!("expected the SDK establishment barrier");
        };
        assert!(Arc::ptr_eq(&closed, &delivery));
        assert!(delivery.complete);
        assert_eq!(delivery.original, original);
        delivery
    }

    fn checkpoint_origin(
        store: &OriginStore,
        sink: &OriginSink,
        projection: &ProjectionState,
        scope: &crate::acp::state::NativeObservationScope,
        delivery: &EstablishmentDelivery,
    ) -> Arc<EstablishmentPostimage> {
        let _native = store
            .storage()
            .acquire_instance_lifecycle_lock(&delivery.attempt.session_id)
            .unwrap();
        let (resolution, _, _) = projection
            .checkpoint_under_native_lock(store, sink, scope)
            .unwrap();
        let EstablishmentResolution::Applied(postimage) = &resolution else {
            panic!("expected Applied after the row checkpoint, got {resolution:?}");
        };
        let postimage = Arc::clone(postimage);
        delivery.resolve(resolution);
        postimage
    }

    fn gate_origin(
        projection: &ProjectionState,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, observed) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        *projection.origin_observer.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            resume.recv().unwrap();
        }));
        (observed, release)
    }

    #[tokio::test]
    async fn blocked_origin_lookup_does_not_hold_publication_or_launch_metadata_locks() {
        let (_home, _temp) = crate::acp::supervisor::test_support::isolate_home();
        let (store, projection, scope, sink) = origin_checkpoint_fixture(|_| None).await;
        let (observed, release) = gate_origin(&projection);
        std::thread::scope(|threads| {
            let checkpoint = threads
                .spawn(|| projection.checkpoint_under_native_lock(store.as_ref(), &sink, &scope));
            observed
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let (published, publication) = std::sync::mpsc::channel();
            let store = &store;
            let projection = &projection;
            threads.spawn(move || {
                projection.observe_adapter(Some("new-adapter".into()));
                store
                    .commit_metadata_checkpoint(&mut |rows, _| {
                        rows[1].title = "published".into();
                        Ok(())
                    })
                    .unwrap();
                published.send(()).unwrap();
            });
            let result = publication.recv_timeout(std::time::Duration::from_secs(5));
            release.send(()).unwrap();
            let committed = checkpoint.join().unwrap().unwrap();
            result.unwrap();
            assert!(matches!(committed.0, EstablishmentResolution::Applied(_)));
        });
        let rows = store.load().unwrap();
        assert_eq!(rows[1].title, "published");
        let origin = rows[0].acp_origin.as_ref().unwrap();
        assert_eq!(origin.session_id, "selected");
        assert_eq!(origin.adapter.as_deref(), Some("recorded-adapter"));
    }

    #[tokio::test]
    async fn origin_observation_cannot_commit_after_generation_changes() {
        let (_home, _temp) = crate::acp::supervisor::test_support::isolate_home();
        let (store, projection, scope, sink) = origin_checkpoint_fixture(|_| None).await;
        let (observed, release) = gate_origin(&projection);
        std::thread::scope(|threads| {
            let checkpoint = threads
                .spawn(|| projection.checkpoint_under_native_lock(store.as_ref(), &sink, &scope));
            observed
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let (changed, change) = std::sync::mpsc::channel();
            let store = &store;
            threads.spawn(move || {
                store
                    .commit(&mut |rows, _| {
                        rows[0].lifecycle_generation += 1;
                        Ok(())
                    })
                    .unwrap();
                changed.send(()).unwrap();
            });
            let result = change.recv_timeout(std::time::Duration::from_secs(5));
            release.send(()).unwrap();
            let checkpoint = checkpoint.join().unwrap();
            result.unwrap();
            let error = checkpoint.unwrap_err();
            assert!(matches!(
                error.downcast_ref(),
                Some(super::super::establishment::EstablishmentRefusal::Superseded)
            ));
        });
        let rows = store.load().unwrap();
        assert!(rows[0].acp_origin.is_none());
        assert!(rows[0].acp_session_id.is_none());
    }

    #[tokio::test]
    async fn sandbox_origin_remains_a_fork_source_after_reattach_and_live_clear() {
        use crate::acp::establishment::{
            AcpEstablishment, EstablishmentExpected, EstablishmentOrigin, EstablishmentRecovery,
            EstablishmentRecoveryAction, EstablishmentRefusal, NativeEstablishmentOutcome,
        };
        use crate::acp::state::NativeObservationScope;
        use crate::acp::supervisor::test_support::{
            attested_test_birth, isolate_home, worker_record,
        };
        use crate::migrations::v033_isolate_sandbox_content::{
            certify_test_content, instance_roots,
        };
        use crate::session::capture::store::DirId;
        use crate::session::conversation_carry::{fork_source_origin, fork_store};
        use crate::session::{ExecutionBinding, SandboxInfo, View};

        let (_home, temp) = isolate_home();
        let effective = temp.path().join("effective-store");
        std::fs::create_dir_all(effective.join("projects")).unwrap();
        let effective_roots = (
            DirId::leading_to(&effective).unwrap(),
            DirId::leading_to(&effective.join("projects")).unwrap(),
        );
        let (store, initial, pending, sink) = origin_checkpoint_fixture(|row| {
            row.project_path = temp.path().to_str().unwrap().into();
            row.runtime = View::Structured;
            row.sandbox_info = Some(SandboxInfo {
                enabled: true,
                container_id: None,
                image: "alpine:latest".into(),
                container_name: "aoe-origin-test".into(),
                extra_env: None,
                custom_instruction: None,
                container_workdir: Some("/workspace".into()),
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                provider: None,
                workspace_root_identity: None,
            });
            let app = crate::session::get_app_dir().unwrap();
            for root in instance_roots(row).unwrap() {
                std::fs::create_dir_all(&root.path).unwrap();
                let roles: Vec<_> = root.roles.iter().map(String::as_str).collect();
                certify_test_content(&app, &row.id, &root.path, &roles).unwrap();
            }
            Some(ExecutionBinding {
                agent: "claude".into(),
                stores: vec![effective_roots.0.path().into()],
                configuration: Vec::new(),
                cwd: "/workspace".into(),
                cwd_filesystem: "container".into(),
                filesystem: "container".into(),
                exported_default_store: None,
            })
        })
        .await;
        initial.observe_conversation_store(
            Some(effective_roots.0.path().into()),
            "claude",
            Some(effective_roots.clone()),
        );
        checkpoint_origin(
            &store,
            &sink,
            &initial,
            &pending,
            &initial.delivery().unwrap(),
        );
        let first = store.load().unwrap().remove(0);
        let original = initial.receipt_snapshot().unwrap();
        let old_origin = fork_source_origin(&first).unwrap();
        assert_eq!(old_origin.session_id, "selected");
        assert_eq!(
            old_origin.sandbox_store.as_ref().unwrap().attempt_id,
            original.attempt.id
        );
        let (_, configured_store) = fork_store(&first).unwrap();
        assert_ne!(configured_store.as_path(), effective_roots.0.path());

        let owner = original.owner;
        let mut record = worker_record(&first.id, owner.pid, temp.path().join("runner.sock"))
            .with_generation(owner.generation);
        record.runner_identity = Some(attested_test_birth(owner.pid, owner.generation));
        record.conversation_store = Some(effective_roots.0.path().into());
        record.store_agent = Some("claude".into());
        let certify =
            |row: &crate::session::Instance,
             record: &crate::process::worker_registry::WorkerRecord| {
                sink.0
                    .certified_reattach_store(row, store.storage(), record)
            };
        let (binding, roots) = certify(&first, &record).unwrap();
        assert_eq!(binding.as_ref(), original.store.as_ref());
        assert_eq!(roots.as_ref(), Some(&effective_roots));

        // A different birth with the same PID and generation cannot borrow the seal.
        let mut wrong_owner = record.clone();
        wrong_owner.runner_identity = Some(attested_test_birth(owner.pid, owner.generation + 1));
        assert!(matches!(
            certify(&first, &wrong_owner).unwrap_err().downcast_ref(),
            Some(EstablishmentRefusal::Unconfirmed)
        ));
        // A valid receipt still supplies the binding, but neither a different route
        // nor a legacy origin without proof supplies the sandbox roots.
        let mut wrong_route = record.clone();
        wrong_route.conversation_store = Some(configured_store);
        let mut legacy = first.clone();
        legacy.acp_origin.as_mut().unwrap().sandbox_store = None;
        for (row, record) in [(&first, &wrong_route), (&legacy, &record)] {
            let (binding, roots) = certify(row, record).unwrap();
            assert_eq!(binding.as_ref(), original.store.as_ref());
            assert!(roots.is_none());
        }

        let projection = Arc::new(ProjectionState::read_only(Some(Arc::clone(
            &original.attempt,
        ))));
        crate::acp::acp_client::AcpClient::restore_conversation_store(
            &projection,
            record.clone(),
            owner,
            roots.as_ref(),
        );
        let predecessor = deliver_origin_receipt(&projection, Arc::clone(&original), false).await;
        let applied = NativeObservationScope::capture(&first, store.storage()).unwrap();
        let postimage = checkpoint_origin(&store, &sink, &projection, &applied, &predecessor);
        let seal = sink.0.establishment_seal(&original).unwrap();
        let old_history_seq = 1;
        sink.0
            .record(
                &first.id,
                old_history_seq,
                &Event::SessionTitleSuggested {
                    title: "before Clear".into(),
                },
                &EventMetadata::history(),
            )
            .unwrap();

        // Arm Clear from the certified current selection, just as a live Fresh proposal does.
        let expected = EstablishmentExpected::capture(&first, store.storage()).unwrap();
        let mut proposal = first.clone();
        let initial_attempt = proposal
            .arm_acp_establishment(
                store.storage(),
                Some(&EstablishmentRecovery {
                    expected: expected.clone(),
                    action: EstablishmentRecoveryAction::Fresh,
                }),
            )
            .unwrap();
        let producer = original.attempt.producer.unwrap();
        let mut fresh = proposal
            .bind_acp_producer(store.storage(), &initial_attempt, producer)
            .unwrap();
        fresh.origin = EstablishmentOrigin::LiveFresh;
        let fresh = Arc::new(fresh);
        store
            .commit(&mut |rows, _| {
                rows[0].install_prepared_acp_fresh(store.storage(), &expected, &fresh, producer)
            })
            .unwrap();
        let pending = store.load().unwrap().remove(0);
        assert!(pending.acp_session_id.is_none());
        assert!(projection.begin(Arc::clone(&fresh), &predecessor, &postimage, &seal));
        assert!(projection.observe_original_invocation(Arc::clone(&fresh)));
        let receipt = Arc::new(NativeEstablishmentReceipt {
            attempt: Arc::clone(&fresh),
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: "selected-after-clear".into(),
            },
            ..original.as_ref().clone()
        });
        let delivery = deliver_origin_receipt(&projection, Arc::clone(&receipt), true).await;
        let scope = NativeObservationScope::capture(&pending, store.storage()).unwrap();
        checkpoint_origin(&store, &sink, &projection, &scope, &delivery);
        let seal = sink.0.establishment_seal(&receipt).unwrap();
        assert_eq!(seal.clear_after_seq().unwrap(), old_history_seq);
        assert_eq!(
            projection.applied_clear_after_seq(&receipt).unwrap(),
            old_history_seq
        );

        let cleared = store.load().unwrap().remove(0);
        assert_eq!(
            cleared.acp_establishment,
            Some(AcpEstablishment::Applied {
                attempt_id: fresh.id
            })
        );
        assert_eq!(
            cleared.acp_session_id.as_deref(),
            Some("selected-after-clear")
        );
        let source = fork_source_origin(&cleared).unwrap();
        assert_eq!(source.session_id, "selected-after-clear");
        let proof = source.sandbox_store.as_ref().unwrap();
        assert_eq!(proof.attempt_id, fresh.id);
        assert_eq!(proof.source_id, cleared.id);
        assert_eq!(
            source.attested_sandbox_roots("claude", effective_roots.0.path()),
            Some((&effective_roots.0, &effective_roots.1))
        );

        let mut stale = cleared;
        stale.acp_origin.as_mut().unwrap().sandbox_store = old_origin.sandbox_store;
        assert!(certify(&stale, &record).unwrap().1.is_none());
        assert!(fork_source_origin(&stale).is_err());
    }

    #[test]
    fn sandbox_origin_keeps_the_verified_pair_for_the_applied_selection() {
        use crate::session::capture::store::DirId;
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        std::fs::create_dir(&projects).unwrap();
        let store = DirId::leading_to(temp.path()).unwrap();
        let root = DirId::leading_to(&projects).unwrap();
        let state = ProjectionState::default();
        state.observe_conversation_store(
            Some(store.path().into()),
            "claude",
            Some((store.clone(), root.clone())),
        );
        let attempt = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let observed = state
            .observe_origin("parent-row", "selected", attempt)
            .unwrap();
        let mut row = crate::session::Instance::new("origin", "/tmp");
        row.acp_session_id = Some("selected".into());
        row.acp_origin = Some(crate::session::AcpOrigin {
            store: Some("/historical".into()),
            transcript_root: None,
            sandbox_store: None,
            ..observed.origin.clone()
        });
        observed.record(&mut row).unwrap();
        let origin = row.acp_origin.unwrap();
        assert_eq!(
            origin.attested_sandbox_roots("claude", store.path()),
            Some((&store, &root))
        );
        assert_eq!(origin.sandbox_store.unwrap().attempt_id, attempt);
    }

    #[test]
    fn observed_origin_keeps_unseen_root_and_rejects_another_selected_conversation() {
        use crate::session::capture::store::DirId;
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let old_root = DirId::leading_to(old.path()).unwrap();
        let new_root = DirId::leading_to(new.path()).unwrap();
        let mut row = crate::session::Instance::new("origin", "/tmp");
        row.acp_session_id = Some("selected".into());
        let observed = ObservedOrigin {
            origin: crate::session::AcpOrigin {
                session_id: "selected".into(),
                adapter: None,
                store: Some(new.path().into()),
                transcript_root: Some(new_root.clone()),
                sandbox_store: None,
                other_stores: Vec::new(),
            },
            saw_transcript: false,
        };
        row.acp_origin = Some(crate::session::AcpOrigin {
            adapter: Some("retained-adapter".into()),
            transcript_root: Some(old_root.clone()),
            ..observed.origin.clone()
        });
        observed.clone().record(&mut row).unwrap();
        assert_eq!(
            row.acp_origin.as_ref().unwrap().transcript_root,
            Some(old_root)
        );
        assert_eq!(
            row.acp_origin.as_ref().unwrap().adapter.as_deref(),
            Some("retained-adapter")
        );
        let observed = ObservedOrigin {
            saw_transcript: true,
            ..observed
        };
        observed.clone().record(&mut row).unwrap();
        assert_eq!(
            row.acp_origin.as_ref().unwrap().transcript_root,
            Some(new_root)
        );
        row.acp_session_id = Some("other-conversation".into());
        let previous = row.acp_origin.clone();
        assert!(observed.record(&mut row).is_err());
        assert_eq!(row.acp_origin, previous);
    }

    fn projection_attempt(producer: uuid::Uuid) -> Arc<EstablishmentAttempt> {
        use crate::acp::establishment::{EstablishmentOrigin, EstablishmentTarget};
        use crate::acp::state::{NativeBindingState, NativeEventContext};

        let row = crate::session::Instance::new("fallback", "/tmp");
        let binding = NativeBindingState::capture(&row);
        let context: NativeEventContext =
            serde_json::from_value(serde_json::to_value([0_u8; 32]).unwrap()).unwrap();
        Arc::new(EstablishmentAttempt {
            id: uuid::Uuid::new_v4().to_string().parse().unwrap(),
            profile: "default".into(),
            session_id: row.id.clone(),
            created_at: row.created_at,
            source_context: context,
            context,
            generation: 1,
            preimage: binding.clone(),
            destination: binding,
            target: EstablishmentTarget::New,
            origin: EstablishmentOrigin::Fresh,
            producer: Some(producer),
            switch_source: None,
        })
    }

    #[tokio::test]
    async fn replay_wait_requires_forwarded_marker_after_sdk_closure() {
        use crate::acp::establishment::NativeEstablishmentOutcome;
        use crate::acp::runner_lifecycle::RunnerIdentity;

        let attempt = projection_attempt(uuid::Uuid::new_v4());
        let projection = ProjectionState::new(Some(Arc::clone(&attempt)));
        let closure = NativeReplayClosure {
            notifications: 0,
            closed: true,
            lost: false,
        };
        let marker = super::super::control_protocol::SessionReplayed {
            attempt_id: attempt.id,
            closure,
            delivery: NativeReplayDelivery::original(closure),
        };
        assert!(projection.receipt(
            Arc::new(NativeEstablishmentReceipt {
                attempt,
                owner: RunnerIdentity::unattested(1, 1),
                outcome: NativeEstablishmentOutcome::Succeeded {
                    session_id: "original-native".into(),
                },
                store: None,
                transcript_shared_with_cli: None,
                replay: closure,
            }),
            true,
            marker.delivery,
        ));
        projection.close_wire(marker.attempt_id, marker.closure, marker.delivery);
        let wait = projection.wait_wire();
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        projection.wire_forwarded(&marker);
        assert!(wait.await);
    }

    #[tokio::test]
    async fn proxy_fallback_seals_only_an_unissued_unverified_original_attempt() {
        let producer = uuid::Uuid::new_v4();
        let attempt = projection_attempt(producer);

        let unissued = ProjectionState::new(Some(Arc::clone(&attempt)));
        assert!(unissued.seal_unissued_proxy_failure());
        assert!(!unissued.rpc_may_be_issued(attempt.id));

        let possibly_issued = ProjectionState::new(Some(Arc::clone(&attempt)));
        assert!(possibly_issued.rpc_may_be_issued(attempt.id));
        assert!(!possibly_issued.seal_unissued_proxy_failure());
        assert!(!possibly_issued.seal_unissued_establishment(&attempt, producer));

        let verified = ProjectionState::new(Some(Arc::clone(&attempt)));
        verified.observe_verified_proxy();
        assert!(!verified.seal_unissued_proxy_failure());
        assert!(!verified.seal_unissued_establishment(&attempt, uuid::Uuid::nil()));
        assert!(verified.seal_unissued_establishment(&attempt, producer));

        for issued in [false, true] {
            let projection = Arc::new(ProjectionState::new(Some(Arc::clone(&attempt))));
            if issued {
                assert!(projection.rpc_may_be_issued(attempt.id));
            }
            let (tx, _rx) = mpsc::channel(1);
            let delivery = EventSender::tracked(tx, Arc::clone(&projection), None)
                .close_establishment(Some(EstablishmentBlockReason::NotIssued))
                .await
                .unwrap();
            assert!(delivery.receipt.is_none());
            assert_eq!(delivery.definitive_failure(), !issued);
            if !issued {
                assert!(!projection.rpc_may_be_issued(attempt.id));
            }
        }

        assert!(!ProjectionState::read_only(Some(attempt)).seal_unissued_proxy_failure());
    }

    #[test]
    fn host_tracking_end_keeps_allocation_without_claiming_native_outcome() {
        let allocation = uuid::Uuid::new_v4();
        for event in [
            Event::BackgroundTaskFinished {
                task_id: "task".into(),
                status: None,
                exit_code: None,
                ended_at: Some(crate::time::Timestamp::now()),
            },
            Event::BackgroundAgentCompleted {
                agent_id: "agent".into(),
                status: BackgroundAgentStatus::Detached,
                tools: Vec::new(),
                result: None,
                warning: None,
                ended_at: crate::time::Timestamp::now(),
            },
        ] {
            let mut metadata = EventMetadata::host(&event);
            metadata.resource_ref = Some(allocation);
            metadata.validate_for_event(&event).unwrap();
            assert_eq!(metadata.scope, EventScope::HistoryOnly);
            assert!(metadata.native_origin.is_none());
            assert!(metadata.resource_witness.is_none());
            let encoded = metadata.encode_private().unwrap().unwrap();
            assert_eq!(
                EventMetadata::decode_private(EventScope::HistoryOnly as i64, Some(&encoded))
                    .unwrap(),
                metadata
            );
            metadata.scope = EventScope::SessionCurrent;
            assert!(metadata.validate_for_event(&event).is_err());
        }
    }

    #[test]
    fn host_resource_reference_cannot_claim_native_success_or_prompt_authority() {
        let allocation = uuid::Uuid::new_v4();
        let prompt = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "input".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut metadata = EventMetadata::host(&prompt);
        metadata.resource_ref = Some(allocation);
        assert!(metadata.validate_for_event(&prompt).is_err());
        for status in [
            BackgroundAgentStatus::Completed,
            BackgroundAgentStatus::Error,
        ] {
            let event = Event::BackgroundAgentCompleted {
                agent_id: "agent".into(),
                status,
                tools: Vec::new(),
                result: None,
                warning: None,
                ended_at: crate::time::Timestamp::now(),
            };
            assert!(metadata.validate_for_event(&event).is_err());
        }
        let fabricated_result = Event::BackgroundAgentCompleted {
            agent_id: "agent".into(),
            status: BackgroundAgentStatus::Detached,
            tools: Vec::new(),
            result: Some("claimed Native output".into()),
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        };
        assert!(metadata.validate_for_event(&fabricated_result).is_err());
    }
}
