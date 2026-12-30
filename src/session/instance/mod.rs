//! A session row: the persisted record of one agent session plus the
//! behavior that launches, polls, and tears it down.
//!
//! The struct lives here; every slice of its behavior lives in a submodule
//! and adds its own `impl Instance` block.

use crate::session::CaptureStorage;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::time::Timestamp;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::containers::{self, DockerContainer};
use crate::session::config::container_config;
use crate::session::conversation_carry::ConversationCarry;
use crate::session::environment::{
    build_docker_env_args_with_managed_codex_home, shell_escape, shell_escape_script_word,
};
use crate::session::poller::SessionPoller;
use crate::tmux;

use crate::session::capture::{
    codex_poll_fn_sandboxed_store, gemini_poll_fn_sandboxed_store, generate_session_uuid,
    hermes_poll_fn_sandboxed_store, is_valid_session_id, kimi_poll_fn_sandboxed_store,
    omp_host_routing_environment, omp_sandbox_launch_marker, prime_agent_poll_fn_sandboxed,
    reject_omp_secret_args, validated_session_id, OmpCaptureMetadata, OmpCapturePlan,
    OmpCliCaptureOptions, PrimeRootPublication,
};
mod accessors;
pub use accessors::generate_id;
mod capture_slot;
mod container;
#[cfg(any(test, debug_assertions))]
pub use container::before_start_slot_waiters;
pub use container::{
    forget_before_start_resolution, BeforeStartHook, BeforeStartHookError,
    DestinationContainerDeferred, Releasing,
};
mod execution;
pub use capture_slot::{Held, Unserved};
pub use execution::{
    ActiveExecution, CaptureContext, ConversationKey, ConversationState, MintedLaunch,
    SandboxLaunch, UnwrittenPin,
};
pub use execution::{
    ConversationBinding, ConversationProvenance, ExecutionBinding, ExecutionLocation,
};
mod flags;
mod hooks;
pub use hooks::HostHookApprovalRequired;
pub use status_update::{ModeEvidence, CAPTURE_FAILED_RULE, PANE_UNREADABLE_RULE};
mod identity_sidecar;
mod kill;
mod last_error;
mod launch_command;
#[cfg(test)]
pub(crate) mod persisted_sample;
mod prime_capture;

/// Identity extension shared by supported agents. AoE writes it to the app
/// directory for host launches and into the agent's private sandbox bind for
/// container launches.
pub(crate) const SESSION_IDENTITY_EXTENSION: &str =
    include_str!("../../../assets/session/aoe-session-id.js");
mod lifecycle;
#[cfg(test)]
mod managed_argv_parity;
mod merge;
pub use merge::tool_names_agent;
mod omp;
mod pane_status;
mod polling;
mod ready;
mod reconcile;
mod resume;
mod retroactive_capture;
mod session_id;
mod sid_persist;
pub(crate) use sid_persist::fork_capture_gate;
mod start;
mod status;
mod status_update;
mod terminal;
#[cfg(any(test, debug_assertions))]
pub mod test_helpers;
mod tmux_session;
mod types;

pub use accessors::{resolved_agent_for, UNBOUND_STORE_HINT};
pub use flags::{
    sandbox_login_command, SandboxConfigUnreadable, SandboxLoginRequired, SandboxLoginUnsupported,
    SessionBucket, StartBlocked,
};
pub use lifecycle::lifecycle_in_progress_reason;
pub use lifecycle::{LifecycleOperation, LifecycleReservation, LifecycleReservationError};

#[cfg(test)]
pub(crate) use identity_sidecar::FAIL_PI_PATH_WRITES;
pub use kill::RevivalStateChangedBeforeRemoval;
pub use last_error::LastError;
pub use last_error::TmuxAbsence;
pub use polling::PollerStart;
pub use ready::{EnsureReadyError, EnsureReadyOutcome, SessionGone};
pub use resume::{
    LaunchFinalizationPending, LaunchReservation, ManagedResumeRefused, PinnedLaunchExited,
    ResumeAttemptPolicy, ResumeLaunchOptions,
};
pub use resume::{LaunchIndeterminateCause, ManagedResumeCause};
pub use sid_persist::{
    persist_session_guarded, persist_session_to_storage, persist_session_with_storage,
    CaptureCommit, SidPersistOutcome, SidWrite,
};
pub use start::{LaunchSidOutcome, StartOutcome};
pub use status::PassiveStatusPatch;
pub use status::{
    is_terminated, reports_tmux_session_gone, REFUSED_RESTART, TMUX_SERVER_UNREACHABLE_LEAD,
    TMUX_SESSION_GONE_LEAD,
};
pub use status::{
    ErrorBlockingScope, ErrorEvidenceGeneration, ErrorEvidenceSource, ErrorOperation, ErrorOrigin,
    OperationErrorEvidence, RuntimeEvidence, Status, TMUX_SERVER_UNREACHABLE_ERROR,
    TMUX_SESSION_GONE_ERROR,
};
pub use terminal::{PaneNotRunning, ToolLaunchUnavailable};
#[cfg(any(test, debug_assertions))]
pub use test_helpers::install_aliases;
pub use tmux_session::{duplicate_session_error, is_duplicate_session, AgentSeed};
/// Why a session can never resume, decided from the registry alone and
/// before any runtime probe. `Agent` covers both an unresolved tool and one
/// with no verified native resume contract; `Sandbox` and `Command` name the
/// environment and the launch shape that put an otherwise capable agent out
/// of reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeStaticUnavailable {
    Agent,
    Sandbox,
    Command,
}

/// A profile's config as the resume check reads it. When resolution failed,
/// `config` is the warn fallback, which answers legacy selectors but no native agent.
pub struct ResumeProfileConfig {
    config: crate::session::Config,
    resolved: bool,
}

impl ResumeProfileConfig {
    pub fn session(&self) -> &crate::session::config::SessionConfig {
        &self.config.session
    }
}

/// Resolve `source_profile` for [`Instance::terminal_context_resume_cached_with`].
pub fn resume_profile_config(source_profile: &str) -> ResumeProfileConfig {
    let profile = crate::session::config::effective_profile(source_profile);
    match crate::session::config::profile_config::resolve_config(&profile) {
        Ok(config) => ResumeProfileConfig {
            config,
            resolved: true,
        },
        Err(_) => ResumeProfileConfig {
            config: crate::session::config::profile_config::resolve_config_or_warn(&profile),
            resolved: false,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalContextResume {
    Available,
    RuntimeCheckRequired,
    NoTarget,
    AgentUnsupported,
    SandboxUnsupported,
    CommandUnsupported,
    ForcedFresh,
    InvalidTarget,
    ForkPending,
    PreviousFailure,
}
pub use types::{
    compose_initial_prompt, initial_prompt_title_text, AuxiliaryObservation, AuxiliaryTarget,
    DirectoryIdentity, LegacyToolAdoption, LegacyToolIdentity, LegacyToolObservation,
    PaneObservation, PanePresence, PluginCreateIdempotency, SandboxInfo, SuggestionOrigin,
    TerminalInfo, TmuxServerIdentity, View, WorkspaceInfo, WorkspaceRepo, WorktreeInfo,
    MAX_INITIAL_PROMPT_BYTES,
};
pub use types::{
    PrimeAgentCapturePlan, PriorToolSession, ResumeIntent, SandboxPin, SandboxStoreTransitionPath,
    SessionSidecarSource,
};

// Sibling items the submodules reach through `use super::*`.
use hooks::host_launch_env_prefix;
pub use hooks::{
    host_hook_agent, host_hook_declared_agent, host_hook_disclosure,
    host_hook_disclosure_config_with_repo, host_hook_post_install_notes,
    sidecar_host_config_path_for, HostHookDisclosure,
};
use launch_command::{
    append_resume_flags, build_fork_flags, parse_launch_command, shell_stdin_command,
    splice_subcommand_or_append, PreparedLaunch,
};
use omp::{gate_omp_launch, wrap_omp_host_launch, wrap_omp_launch};
use pane_status::{pane_error_line, resolve_detected_status, summarize_error_from_pane};

use status::{
    HANDOFF_ENDED, UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT, UNKNOWN_ERROR_WINDOW_NEVER_PRESENT,
};
use tmux_session::tmux_env_session_name_for_instance_id;
use types::{deserialize_session_id, is_zero_u64, is_zero_u8};

/// The hook file as the last capture saw it. A later poll that finds the same
/// status and mtime, with no age bound crossed since `read_at`, and the same
/// detector, has no new hook evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookStamp {
    pub status: Status,
    pub modified: std::time::SystemTime,
    pub read_at: std::time::SystemTime,
    pub detector: Option<usize>,
}

/// Runtime bookkeeping that one pane detection leaves for the next.
///
/// Not persisted, and no poller owns the row it decides on: the TUI polls a
/// clone and the daemon rebuilds every row from disk each tick. Each of those
/// boundaries has to carry this back onto the live row, or every poll starts
/// from `default()`, a `pending` proposal never meets the poll that agrees
/// with it, and a hookless manifest agent stays Running for the life of the
/// session (#3642).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetectionState {
    /// tmux's last-output timestamp at the last capture.
    pub activity: Option<i64>,
    /// The wall-clock second in which the last capture was taken, stamped
    /// before it rather than after. `activity` has one-second granularity, so
    /// a capture taken inside the second it names can have read the screen
    /// before a later frame in that same second (#3624): the stamp is only
    /// proof of "nothing drawn since" once a capture has been taken past the
    /// end of that second. A clock that never satisfies that degrades to
    /// capturing every poll, which is the pre-gate behavior.
    pub captured_at: Option<i64>,
    /// Whether the pane was dead at the last capture.
    pub pane_dead: bool,
    /// The manifest rule that decided the last detection, for the
    /// status-change log. Names why a session is in the state it is in, which
    /// is what a wrong-state report needs and what a fingerprint of pane
    /// markers could only hint at.
    pub rule: Option<&'static str>,
    /// A status proposed by a rule that did not read it off the agent's own
    /// live chrome. It is published once a second poll agrees. Mid-redraw
    /// frames are otherwise indistinguishable from real transitions, and they
    /// flipped parked sessions between Idle and Running every few seconds.
    pub pending: Option<Status>,
    pub observation_key: Option<tmux::ObservationKey>,
    /// `status_rules::generation` at the last capture.
    pub rules_generation: u64,
    /// The hook file at the last capture; `None` when there was none or its mtime was unreadable.
    pub hook: Option<HookStamp>,
    /// Whether the last verdict was an Error for a pane that ended, so a poll that reuses it can
    /// still reconcile the remedy a refused restart needs.
    pub ended: bool,
}

/// The auto-start slot's claim while a Session's first turn is in delivery or running.
/// Armed before the turn reaches the agent so a completion event can clear it, and
/// cleared when delivery fails, the turn completes, the Session is stopped, or a
/// terminal poll cannot classify the turn within [`FirstTurnHandoff::MAX_AGE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstTurnHandoff {
    /// Identity of the delivered `PendingInitialTurn`.
    pub turn_key: String,
    /// The turn reached the agent's publish/typing point.
    pub delivered: bool,
    /// The agent was observed working on the turn (`Running` or `Waiting`).
    pub started: bool,
    /// When delivery was recorded, used to bound a terminal turn the status poll
    /// cannot classify.
    pub delivered_at: Option<std::time::Instant>,
}

impl FirstTurnHandoff {
    /// Bound for a delivered terminal turn whose completion polling cannot see.
    pub const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);

    pub fn expired(&self) -> bool {
        self.delivered_at
            .is_some_and(|at| at.elapsed() >= Self::MAX_AGE)
    }
}

/// A turn queued for delivery once the (resumed) worker is live. See
/// `Instance::pending_initial_turn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingInitialTurn {
    pub text: String,
    /// Attachment refs for a rate-limit resume continuation replaying a
    /// prompt that carried images/files (#3028). Metadata only; bytes stay in
    /// the acp_attachments store and are reloaded at drain time. Empty for
    /// create-time initial turns (those are text-only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::daemon::PromptAttachmentRef>,
    /// True when the daemon queued this turn itself (a rate-limit resume
    /// continuation) rather than the user typing it at session-create time.
    /// Carried onto the resulting `Event::UserPromptSent` so the transcript
    /// model skips rendering a row for it: the user already saw this text
    /// once, before the park.
    #[serde(default)]
    pub synthesized: bool,
    /// Why the initial prompt was not delivered. An errored turn is not
    /// retried; the user's next send discards it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Stable machine-readable form of `error`, for the causes a client can act
    /// on (`agent_folder_not_trusted`, `agent_folder_trust_refused`,
    /// `agent_bypass_not_accepted`, `agent_waiting`, `input_line_busy`, `mode_not_applied`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Identifies this turn across reloads, so state kept for one turn never
    /// applies to a later turn with the same text. Empty on rows written before
    /// it existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Carried onto the resulting `Event::UserPromptSent`.
    #[serde(
        default,
        skip_serializing_if = "crate::daemon::PromptOrigin::is_unknown"
    )]
    pub origin: crate::daemon::PromptOrigin,
    /// The session that created this one over MCP, recorded as the turn's sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<String>,
}

impl PendingInitialTurn {
    // IDs are opaque to delivery. The prefix lets a committed Stop recognize
    // restart-owned work without discarding other synthesized turns.
    const ACP_RESTART_PREFIX: &str = "acp-restart:";

    pub fn continuation(
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin: crate::daemon::PromptOrigin,
    ) -> Self {
        Self::continuation_with_id(text, attachments, origin, Self::fresh_id())
    }

    pub fn acp_restart_continuation(
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        limit_at_ms: Option<i64>,
    ) -> Self {
        let nonce = uuid::Uuid::new_v4();
        let id = match limit_at_ms {
            Some(at) => format!("{}{at}:{nonce}", Self::ACP_RESTART_PREFIX),
            None => format!("{}{nonce}", Self::ACP_RESTART_PREFIX),
        };
        Self::continuation_with_id(text, attachments, crate::daemon::PromptOrigin::Aoe, id)
    }

    /// A newer queue entry supersedes the restart's replay only for a dated limit.
    pub fn acp_restart_limit_at_ms(&self) -> Option<i64> {
        let tag = self.id.strip_prefix(Self::ACP_RESTART_PREFIX)?;
        let (at, _) = tag.split_once(':')?;
        at.parse().ok().filter(|_| self.synthesized)
    }

    pub fn is_acp_restart_continuation(&self) -> bool {
        self.synthesized && self.id.starts_with(Self::ACP_RESTART_PREFIX)
    }

    fn continuation_with_id(
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        origin: crate::daemon::PromptOrigin,
        id: String,
    ) -> Self {
        Self {
            text,
            attachments,
            synthesized: true,
            error: None,
            error_code: None,
            id,
            origin,
            origin_session: None,
        }
    }

    pub fn fresh_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    /// A queued turn with nothing attached and no error. Tests build the record
    /// through this, so a new field costs one line here and nothing elsewhere.
    #[cfg(any(test, debug_assertions))]
    pub fn for_test(text: &str) -> Self {
        Self {
            text: text.to_string(),
            attachments: Vec::new(),
            synthesized: false,
            error: None,
            error_code: None,
            id: Self::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
        }
    }

    /// Stable across reloads: `id`, or for a row written before it existed, a key
    /// built from the turn's content.
    pub fn key(&self) -> String {
        if self.id.is_empty() {
            format!("legacy:{}:{}", self.synthesized, self.text)
        } else {
            self.id.clone()
        }
    }

    /// A create-time prompt typed by the user. The terminal drain delivers only
    /// these: a rate-limit continuation is ACP-only and carries attachments the
    /// terminal cannot send.
    pub fn is_creation_prompt(&self) -> bool {
        !self.synthesized && self.attachments.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedPurge {
    lifecycle_generation: u64,
    trashed_at: Timestamp,
    trash_lifecycle_id: String,
    forced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalHandoffStage {
    RetirementPending,
    TerminalCommitOwed,
    TerminalLaunchOwed,
    ProjectionCleanupOwed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TerminalHandoffContext {
    Keep { native_store: ExecutionBinding },
    Discard,
}

/// What a handoff does with the conversation it retires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalHandoffOutcome {
    Continue,
    Fresh,
}

impl TerminalHandoffOutcome {
    /// A `Discard` continues only when its target resumes.
    pub fn of(context: &TerminalHandoffContext, terminal: Option<&ConversationState>) -> Self {
        match (context, terminal) {
            (TerminalHandoffContext::Keep { .. }, _) => Self::Continue,
            (TerminalHandoffContext::Discard, Some(target)) if target.resumes() => Self::Continue,
            (TerminalHandoffContext::Discard, _) => Self::Fresh,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalHandoffLaunch {
    pub generation: u64,
    pub(crate) prior: ConversationState,
    pub(crate) launched: ConversationState,
    pub(crate) capture_started_at: Option<SystemTime>,
    pub(crate) omp_capture_metadata: Option<OmpCaptureMetadata>,
    pub(crate) confirm_desired_conversation: bool,
    pub receipt: Option<std::sync::Arc<LegacyToolObservation>>,
    /// Negative evidence only; never substitutes for the launch's birth receipt.
    #[serde(default)]
    pub birth_inventory: Option<crate::tmux::utils::PaneBirthInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) launch_declaration: Option<LaunchDeclaration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeBirthCheckpoint {
    generation: u64,
    session_name: String,
    receipt: std::sync::Arc<LegacyToolObservation>,
    prior: ConversationState,
    launched: ConversationState,
    capture_started_at: Option<SystemTime>,
    launch_executable: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch_declaration: Option<LaunchDeclaration>,
    omp_capture_metadata: Option<OmpCaptureMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalHandoffUnbornFence {
    pub producer_epoch: u64,
    pub producer_id: uuid::Uuid,
    pub source_generation: u64,
    pub fence_generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalHandoffIntent {
    pub id: uuid::Uuid,
    pub profile: String,
    pub profile_identity: (u64, u64),
    pub generation: u64,
    pub target_generation: u64,
    pub stage: TerminalHandoffStage,
    pub context: TerminalHandoffContext,
    pub source_acp_session_id: Option<String>,
    pub source_event_seq: u64,
    pub final_event_seq: Option<u64>,
    pub source_conversation: ConversationState,
    pub runner: crate::session::purge_owners::RunnerCapture,
    pub unborn_fence: Option<TerminalHandoffUnbornFence>,
    pub terminal: Option<ConversationState>,
    pub outcome: TerminalHandoffOutcome,
    pub launch_required: bool,
    pub launch_started: bool,
    pub launch: Option<TerminalHandoffLaunch>,
    /// The owed launch was refused for the command's own session selector, so the switch ended
    /// without a pane. Missing on rows from before the refusal, which never ended this way.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub selector_ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalHandoffKey {
    pub id: uuid::Uuid,
    pub generation: u64,
}

impl TerminalHandoffIntent {
    /// Replace the launch target; the outcome follows it.
    pub fn set_terminal(&mut self, terminal: Option<ConversationState>) {
        self.outcome = TerminalHandoffOutcome::of(&self.context, terminal.as_ref());
        self.terminal = terminal;
    }

    pub(crate) fn validate_relationships(&self) -> Result<()> {
        anyhow::ensure!(
            self.target_generation <= self.generation,
            "terminal handoff target generation exceeds ownership generation"
        );
        anyhow::ensure!(
            self.launch
                .as_ref()
                .is_none_or(|launch| launch.generation <= self.generation),
            "terminal handoff attempt generation exceeds ownership generation"
        );
        if self.unborn_fence.is_some() {
            self.validate_unborn_fence()?;
        }
        Ok(())
    }

    pub(crate) fn validate_unborn_fence(&self) -> Result<&TerminalHandoffUnbornFence> {
        let fence = self
            .unborn_fence
            .as_ref()
            .context("unborn handoff has no durable birth fence")?;
        anyhow::ensure!(
            fence.source_generation.checked_add(1) == Some(fence.fence_generation)
                && fence.fence_generation <= self.generation,
            "unborn handoff generation fence is malformed"
        );
        match &self.runner {
            crate::session::purge_owners::RunnerCapture::Uncaptured {
                producer_epoch: Some(epoch),
                producer_id: Some(id),
                scopes,
                ..
            } if *epoch == fence.producer_epoch
                && *id == fence.producer_id
                && scopes.is_empty() => {}
            _ => anyhow::bail!("unborn fence does not match its captured original producer"),
        }
        Ok(fence)
    }

    fn ensure_unborn_routes_absent(&self, session_id: &str) -> Result<()> {
        self.validate_unborn_fence()?;
        match crate::session::purge_owners::capture_runner(session_id) {
            crate::session::purge_owners::RunnerCapture::Uncaptured {
                producer_epoch: None, producer_id: None, scopes,
                prime: crate::acp::runner_lifecycle::PrimeOwnership::NotPrime,
            } if scopes.is_empty() => Ok(()),
            _ => anyhow::bail!("a runner route appeared after the original unborn admission was fenced; replacement retained"),
        }
    }

    pub fn ensure_retirement_target(
        &self,
        session_id: &str,
        target: &mut crate::acp::supervisor::RetirementTarget,
    ) -> Result<()> {
        if self.unborn_fence.is_none() {
            return self.runner.ensure_retirement_target(target);
        }
        let fence = self.validate_unborn_fence()?;
        self.ensure_unborn_routes_absent(session_id)?;
        anyhow::ensure!(
            target.identity.is_none() && target.scopes.is_empty(),
            "unborn handoff encountered a physical replacement"
        );
        if let Some(lease) = &target.lease {
            anyhow::ensure!(
                lease.session_id() == session_id
                    && lease.epoch() == fence.producer_epoch
                    && lease.producer_id() == fence.producer_id
                    && lease.previous_runner().is_none(),
                "unborn handoff producer was replaced"
            );
        } else {
            target.prime = crate::acp::runner_lifecycle::PrimeOwnership::NotPrime;
        }
        target.journalled = true;
        Ok(())
    }

    pub fn completed_runner(
        &self,
        session_id: &str,
        target: &crate::acp::supervisor::RetirementTarget,
    ) -> Result<crate::session::purge_owners::RunnerCapture> {
        if self.unborn_fence.is_none() {
            return self.runner.completed(target);
        }
        let fence = self.validate_unborn_fence()?;
        self.ensure_unborn_routes_absent(session_id)?;
        if let Some(lease) = &target.lease {
            let (identity, prime) = lease.constructed_ownership();
            anyhow::ensure!(
                lease.session_id() == session_id
                    && lease.epoch() == fence.producer_epoch
                    && lease.producer_id() == fence.producer_id
                    && lease.was_cancelled_before_birth()
                    && identity.is_none()
                    && prime == crate::acp::runner_lifecycle::PrimeOwnership::NotPrime,
                "original fenced producer completion is not proven"
            );
        }
        Ok(self.runner.clone())
    }

    pub fn ensure_original_stopped(&self, session_id: &str) -> Result<()> {
        if self.unborn_fence.is_some() {
            self.ensure_unborn_routes_absent(session_id)
        } else {
            self.runner.ensure_stopped(Some(session_id))
        }
    }
}
/// A follow-up held outside the ordinary prompt queue.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ScheduledPrompt {
    pub id: String,
    pub text: String,
    pub due_at: Option<crate::time::Timestamp>,
    /// Persisted before dispatch. An interrupted dispatch requires manual review.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_attempt: Option<uuid::Uuid>,
}

/// The reserved-namespace plugin and declared command that launched a Session, so its declared
/// pane rules can read it (ADR 0008).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchDeclaration {
    pub plugin: String,
    pub command: String,
}

/// What an agent switch overwrote. The row keeps it until an agent session is established, so a
/// switch back to `agent` resumes the conversation even after the Daemon died mid-switch.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentSwitchUndo {
    /// The agent these picks belong to, resolved: `agent_name` may be unset.
    pub agent: String,
    pub agent_name: Option<String>,
    pub acp_session_id: Option<String>,
    pub import_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_pending: Option<String>,
    pub acp_effort: Option<String>,
    pub acp_mode_id: Option<String>,
    #[serde(default)]
    pub acp_model_config: std::collections::BTreeMap<String, String>,
    pub agent_model: Option<String>,
    #[serde(default)]
    pub terminal_rebind_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_binding: Option<ConversationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_session_path: Option<String>,
    #[serde(default, skip_serializing_if = "ResumeIntent::is_default")]
    pub resume_intent: ResumeIntent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_binding: Option<ConversationBinding>,
}

impl AgentSwitchUndo {
    pub fn capture(row: &Instance, agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            agent_name: row.agent_name.clone(),
            acp_session_id: row.acp_session_id.clone(),
            import_pending: row.import_pending,
            fork_pending: row.fork_pending.clone(),
            acp_effort: row.acp_effort.clone(),
            acp_mode_id: row.acp_mode_id.clone(),
            acp_model_config: row.acp_model_config.clone(),
            agent_model: row.agent_model.clone(),
            terminal_rebind_pending: row.terminal_rebind_pending,
            agent_session_id: row.agent_session_id.clone(),
            agent_session_binding: row.agent_session_binding.clone(),
            pi_session_path: row.pi_session_path.clone(),
            resume_intent: row.resume_intent.clone(),
            resume_binding: row.resume_binding.clone(),
        }
    }

    pub fn apply(&self, row: &mut Instance) {
        row.agent_name = self.agent_name.clone();
        row.acp_session_id = self.acp_session_id.clone();
        row.import_pending = self.import_pending;
        row.fork_pending = self.fork_pending.clone();
        row.acp_effort = self.acp_effort.clone();
        row.acp_mode_id = self.acp_mode_id.clone();
        row.acp_model_config = self.acp_model_config.clone();
        row.agent_model = self.agent_model.clone();
        row.terminal_rebind_pending = self.terminal_rebind_pending;
        row.agent_session_id = self.agent_session_id.clone();
        row.agent_session_binding = self.agent_session_binding.clone();
        row.pi_session_path = self.pi_session_path.clone();
        row.resume_intent = self.resume_intent.clone();
        row.resume_binding = self.resume_binding.clone();
    }

    /// The native conversations [`Self::apply`] would name that a row other than `id` holds in
    /// the same store.
    pub fn native_ids_held_elsewhere<'a>(
        &'a self,
        rows: &'a [Instance],
        id: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let live = self
            .agent_session_id
            .as_deref()
            .map(|sid| (sid, self.agent_session_binding.as_ref()));
        let pinned = match &self.resume_intent {
            ResumeIntent::Use(sid) => Some((sid.as_str(), self.resume_binding.as_ref())),
            _ => None,
        };
        let held = move |(sid, binding): (&'a str, Option<&'a ConversationBinding>)| {
            let source = binding
                .filter(|binding| binding.provenance != ConversationProvenance::Unknown)
                .and_then(|binding| binding.execution.as_ref());
            rows.iter()
                .filter(|peer| peer.id != id)
                .any(|peer| {
                    let own = (
                        peer.agent_session_id.as_deref(),
                        peer.agent_session_binding.as_ref(),
                    );
                    std::iter::once(own)
                        .chain(peer.held_native_ids())
                        .any(|(other, owner)| {
                            other == Some(sid)
                                && crate::session::capture::owner_excludes(source, owner, sid)
                        })
                })
                .then_some(sid)
        };
        live.into_iter().chain(pinned).filter_map(held)
    }

    /// Drop native conversation `sid`, which another session owns now.
    pub fn forget_native(&mut self, sid: &str) {
        if self.agent_session_id.as_deref() == Some(sid) {
            self.agent_session_id = None;
            self.agent_session_binding = None;
            self.pi_session_path = None;
        }
        if matches!(&self.resume_intent, ResumeIntent::Use(pinned) if pinned == sid) {
            self.resume_intent = ResumeIntent::Default;
            self.resume_binding = None;
        }
    }
}

impl Instance {
    /// Every native conversation id this row holds, live or not.
    pub fn named_native_ids(&self) -> impl Iterator<Item = &str> {
        let held = self.held_native_ids().filter_map(|(id, _)| id);
        self.agent_session_id.as_deref().into_iter().chain(held)
    }

    /// Native conversation ids this row owns off its live fields: parked by a tool swap, or
    /// kept by an unfinished agent switch.
    pub(crate) fn held_native_ids(
        &self,
    ) -> impl Iterator<Item = (Option<&str>, Option<&ConversationBinding>)> {
        let parked = self.prior_tool_session_ids.values().map(|parked| {
            (
                parked.agent_session_id.as_deref(),
                parked.agent_session_binding.as_ref(),
            )
        });
        let linked = self.agent_switch_undo.iter().map(|link| {
            (
                link.agent_session_id.as_deref(),
                link.agent_session_binding.as_ref(),
            )
        });
        parked.chain(linked)
    }

    /// Every session id an import must not offer back. A fresh switch target holds none of
    /// the outgoing conversation, but the row still owns it through `agent_switch_undo`.
    pub fn owned_session_ids(&self) -> impl Iterator<Item = &str> {
        let link = self.agent_switch_undo.as_deref();
        [
            self.acp_session_id.as_ref(),
            self.agent_session_id.as_ref(),
            link.and_then(|link| link.acp_session_id.as_ref()),
            link.and_then(|link| link.agent_session_id.as_ref()),
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub title: String,
    /// Exact terminal launch units retained until physical retirement; None is unresolved legacy authority.
    #[serde(default)]
    pub terminal_scopes: Option<Vec<crate::process::worker_registry::ScopeOwnership>>,
    /// The last title written by the `smart_rename` automatic renamer.
    /// An auto-rename overwrites `title` only while `title` is still a
    /// default civ name or still equals this value, so a forced retry can
    /// replace an automatic title while a manual rename (which changes `title`
    /// but not this) is left untouched.
    /// `None` on legacy records and freshly created sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_title: Option<String>,
    /// The title was typed in the New Session dialog, so the first launch gives it to the agent
    /// as its own session name and clears this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_launch_names_agent: bool,
    /// The session's first prompt of any kind has decided whether it gets
    /// `session.default_instructions`; never reset, so event retention cannot
    /// make a later prompt look first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_instructions_sent: bool,
    /// Set once a terminal (non-ACP) smart-rename one-shot has produced output
    /// for this session, so the poller-driven trigger never respawns a title
    /// generator on every later turn. Set only after the one-shot returns
    /// stdout (usable or sanitizer-rejected), never on a transient spawn/timeout
    /// failure, so a slow first turn can still be renamed by a later turn. ACP
    /// sessions use the in-memory `AppState` attempted set instead and never
    /// touch this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub smart_rename_attempted: bool,
    pub project_path: String,
    #[serde(default)]
    pub group_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// This session's own `mcp.access` level; `inherit` asks its project, profile and
    /// the global setting.
    #[serde(
        default,
        skip_serializing_if = "aoe_daemon_client::McpAccess::is_inherit"
    )]
    pub mcp_access: aoe_daemon_client::McpAccess,
    /// Sessions the user linked to this one, so `tree` reach covers them without a shared
    /// parent. Both sides hold the link; either side dropping it ends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_links: Vec<String>,
    #[serde(default)]
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub extra_args: String,
    #[serde(default)]
    pub tool: String,
    /// Built-in agent name used for status detection, resolved at build time from
    /// config's agent_detect_as map. Avoids loading config during the polling hot path.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detect_as: String,
    #[serde(default)]
    pub yolo_mode: bool,
    #[serde(default)]
    pub status: Status,
    pub created_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accessed_at: Option<Timestamp>,
    /// Wall-clock time of the most recent transition into `Idle`. Used by
    /// the TUI and web dashboard to highlight a freshly-stopped session
    /// for the duration of the configured idle-decay window
    /// (`Config.theme.idle_decay_minutes`); past the window the row drops
    /// back to the regular static idle look. Distinct from
    /// `last_accessed_at`, which is also bumped on user interaction (a
    /// viewed session stays "fresh" by design). `None` for non-Idle
    /// sessions or those that transitioned before this field existed.
    ///
    /// Named `idle_entered_at` rather than `idle_since` to avoid collision
    /// with `DwellState::idle_since` in `src/server/push.rs`, which is an
    /// in-process `Instant` for push-notification dwell timing, a
    /// different concept with a different type and lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_entered_at: Option<Timestamp>,
    /// The latest transition into `Idle`, kept after the session leaves Idle. Only moves
    /// forward; the Last activity sort reads it where `idle_entered_at` would reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_idle_at: Option<Timestamp>,
    /// The absolute agent program the last host launch ran, when native launch resolved it. It is
    /// a path only; hook output is never recorded here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_executable: Option<std::path::PathBuf>,
    /// The startup turns the last OMP-argv launch sent, classified under the declaration it ran
    /// with. A restart reads the outgoing launch from this, not from its text under the live
    /// declaration. Absent on rows that predate it, which fall back to classifying the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_startup_turns: Option<crate::session::capture::LaunchedTurns>,
    /// The plugin declaration that took over a bundled fallback's tool for the last launch.
    /// `None` for a native, fallback or legacy launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_declaration: Option<LaunchDeclaration>,
    /// The plugin eligible to reclaim this session on restart, subject to current consent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_terminal_takeover_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<Timestamp>,

    /// Managed-session ignore marker. A session driven by another session may
    /// be ignored without being archived or trashed. Ignore is a sink state:
    /// pin, archive and snooze clear it, and direct user engagement
    /// (`touch_last_accessed`) wakes it. MCP routine access and sends refuse
    /// an ignored managed session instead of quietly clearing the marker.
    /// Additive: absent in older `sessions.json` rows, so no migration is
    /// needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_at: Option<Timestamp>,

    /// Hide marker: the session is listed in the folded Hidden section, keeps
    /// running and takes every send, but goes quiet (CONTEXT.md **Hidden**).
    /// Only `hide`, `unhide` and pin change it, not use. Additive: no
    /// migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_at: Option<Timestamp>,

    /// Snooze marker, a "temporary archive." When `snoozed_until` is in the
    /// future, the session sorts to tier 99 alongside archived rows and
    /// renders italic+dim with a `z ` prefix plus a remaining-time readout
    /// in the age column. When the timestamp falls into the past, the
    /// `is_snoozed()` predicate returns false and the row naturally rejoins
    /// the active rows (the stale timestamp stays on disk until
    /// the next mutation rewrites it, which is harmless).
    /// Archive wins over snooze (archiving a snoozed session clears nothing
    /// but renders as archive since is_archived() is checked first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<Timestamp>,

    /// The unused count (`session::unused`) starts here when this is later than the last use. Set
    /// by Unarchive, Restore, a pin and the end of a Snooze, and by the Daemon for a Session that
    /// is opened, at work or kept. Additive: no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused_reset_at: Option<Timestamp>,

    /// Unread marker: a session that needs attention. Set automatically when a
    /// turn finishes (`Running -> Idle`) and also by the manual `u` toggle;
    /// cleared by engaging with the session (open/attach, enter live-send,
    /// click, or dwell on it in the list) or the manual toggle. Surfaced as a
    /// non-intrusive `theme.unread` row color and an Attention-sort promoter
    /// ranked just below Waiting. The whole feature is gated behind
    /// `unread_enabled()` (the `session.unread_indicator` config toggle, on by
    /// default); when off, the field is never written and changes nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,

    /// Internal structured view idle-dormancy marker. Set by the reconciler's
    /// idle-reap pass when a structured view worker is shut down for inactivity
    /// (`acp.auto_stop_idle_secs`); while set, the reconciler skips
    /// respawning the worker, so the session stays stopped until the
    /// user comes back. Cleared by `touch_last_accessed()` (the same
    /// wake path that clears archive/snooze), so the next prompt revives
    /// the worker on the following reconciler tick. Distinct from
    /// `snoozed_until` (user-facing, deadline-based, sorts to tier 99)
    /// and `archived_at` (user-facing hide): dormancy is invisible to
    /// the UI sort and exists only to suppress auto-respawn. See #1689.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_dormant_since: Option<Timestamp>,

    /// Pin marker: every Client lifts a pinned row to the top of its header under
    /// every sort. Mutually exclusive with the sink states (`archived_at`,
    /// `ignored_at`, `snoozed_until`) and `hidden_at` via `pin()` and the inverse clear
    /// in `archive()`, `ignore()`, `snooze()` and `hide()`. Not cleared by
    /// `touch_last_accessed`: it is an explicit surfacing signal, not a sink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<Timestamp>,

    /// The user named this account, so `acp.rate_limit_prefer_first_account` leaves the
    /// session on it. Choosing the pool's plain agent clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_pinned: bool,

    /// Trash marker: the session is soft-deleted. A trashed row is hidden
    /// from every normal and archived view (trash is its own bucket, see
    /// `effective_bucket()`), its live processes are stopped, but its
    /// durable state (structured-view transcript, event rows, worktree,
    /// branch, container) is kept on disk so `restore` is faithful.
    /// Permanent teardown happens only at purge (the historical delete
    /// path) or when the configured retention window
    /// (`session.trash_retention_days`) elapses from `trashed_at`.
    ///
    /// Unlike `archive()`, `trash()` does NOT clear the sibling triage
    /// timestamps (`archived_at`, `snoozed_until`, `pinned_at`): trash takes
    /// precedence in bucketing while those are preserved, so a restored pin
    /// comes back pinned. Additive:
    /// absent in older `sessions.json` rows, so no migration is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trashed_at: Option<Timestamp>,
    /// UUID of the current trash lifecycle. Unlike the timestamp, it cannot
    /// collide across restore/retrash; v037 and v043 initialize older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_lifecycle_id: Option<String>,
    /// Failed cleanup scoped to this exact trash UUID and reservation generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_purge: Option<FailedPurge>,

    /// The `project_path` a managed-worktree session had before it was
    /// trashed, captured when the trash flow relocates the worktree into the
    /// `.aoe-trash` holding area (see `src/session/trash.rs`). `project_path`
    /// is repointed to the trash location while trashed so the structured-view
    /// preview, diff, and purge keep reading the worktree at its real spot;
    /// restore moves the worktree back here and clears this field. `None` for
    /// sessions that were never relocated (plain / non-managed worktrees, or
    /// rows trashed before relocation existed). Additive: absent in older
    /// `sessions.json` rows, so no migration is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_trash_project_path: Option<String>,

    /// Current-generation lifecycle owner. Only that generation may perform
    /// irreversible effects, commit, or release this reservation. A pending
    /// terminal handoff retains recovery debt after its reservation releases.
    /// Status is presentation state; the per-instance flock protects final
    /// effects and commits.
    /// The terminal-handoff driver additionally retains exclusion through hooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_reservation: Option<LifecycleReservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_handoff: Option<Box<TerminalHandoffIntent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_attach_move: Option<Box<super::attach_project::PendingAttachMove>>,

    /// Namespaced per-session plugin data, keyed by plugin id. Each plugin
    /// owns only its own slot (`plugin_meta["<id>"]`), an opaque JSON value it
    /// reads and writes through the host API that lands with the Tier 1 host
    /// (#2095). Data for an uninstalled plugin is retained, since it is cheap
    /// and reinstalling restores the session's state. Additive: absent in
    /// older `sessions.json` rows, so no migration is needed.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub plugin_meta: std::collections::BTreeMap<String, serde_json::Value>,

    /// Id of the plugin that created this session through the host session
    /// service (#2897). `None` for user-created sessions, including every row
    /// that predates the field. Turn delivery from a plugin is restricted to
    /// sessions whose `created_by_plugin` matches the calling plugin.
    /// Additive: absent in older `sessions.json` rows, so no migration is
    /// needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_plugin: Option<String>,

    /// The client that created this session. Its launches start with that client's theme.
    #[serde(
        default,
        skip_serializing_if = "crate::daemon::PromptOrigin::is_unknown"
    )]
    pub created_from: crate::daemon::PromptOrigin,

    /// Create-idempotency record for a plugin-created session, persisted
    /// atomically with the row itself (same `Storage::update`). Scoped to
    /// `created_by_plugin`; retention equals the lifetime of this session
    /// record, so archive/snooze/trash keep deduplicating and a hard delete
    /// releases the key. Additive: absent in older rows, no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_create_idempotency: Option<PluginCreateIdempotency>,

    /// Suggestion this session was started from. Additive: absent in older
    /// rows, so no migration is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<SuggestionOrigin>,

    /// Set by a plugin's `sessions.turn.send` right before waking a resting session, under the
    /// same `instances` write lock that decides to revive it, so the plugin active-session cap
    /// treats it as occupying a slot immediately rather than waiting for a status to land.
    /// Cleared by the next real status transition this session gets, whatever it turns out to
    /// be (`Running`, `Error`, ...); never persisted.
    #[serde(skip)]
    pub plugin_revival_pending: bool,

    /// The first turn delivered to the agent, held until its completion is observed.
    #[serde(skip)]
    pub first_turn_handoff: Option<FirstTurnHandoff>,
    /// Snapshot of `first_turn_handoff` seeded before a poll, so the merge accepts
    /// poll updates only for the same claim.
    #[serde(skip)]
    pub first_turn_handoff_baseline: Option<FirstTurnHandoff>,

    /// A turn persisted with the session and not yet delivered to the agent:
    /// either the initial prompt from session create (#2897), or a
    /// rate-limit resume continuation replaying an interrupted prompt
    /// (#3028). Written in the same `Storage::update` that creates the row
    /// (create case) or by `SessionService::set_pending_initial_turn`
    /// (continuation case), so the write and its first turn are accepted
    /// atomically; the session service drains it once the ACP worker is live
    /// (create fast path, and the reconciler tick after a crash or restart)
    /// and clears it after a successful publish + forward. Delivery is
    /// at-least-once: a crash between the forward and this field's clear
    /// re-delivers on the next drain. v029 folded this from two flat fields
    /// (`pending_initial_turn: Option<String>` plus a companion
    /// `pending_initial_turn_attachments`) into one typed record once a third
    /// piece of turn state (`synthesized`) needed to ride along.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_initial_turn: Option<PendingInitialTurn>,

    /// Server-owned follow-ups, ordered by `QueuedPromptEntry::seq`. Persisted
    /// here so the daemon can drain them without a connected client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_prompts: Vec<crate::daemon::QueuedPromptEntry>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scheduled_prompts: Vec<ScheduledPrompt>,

    /// Monotonic counter for `QueuedPromptEntry::seq`, so ordering is stable
    /// even after rows drain or are removed. Never reused within a session.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub queued_prompt_next_seq: u64,

    /// Digests of submission IDs that left the queue or began a worker handoff, oldest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_receipts: Option<indexmap::IndexMap<String, crate::acp::dispatch::PromptReceipt>>,

    /// Explicit ACP approval-mode id this session should run under (#2897),
    /// applied via `session/set_mode` after every worker (re)spawn, taking
    /// precedence over the legacy `yolo_mode` bool (which stays authoritative
    /// for sessions without an explicit mode; unification is a follow-up).
    /// Set by the plugin host session-create path after the host classified
    /// the mode; also re-asserted before each plugin-delivered turn so a
    /// mode-application failure blocks unattended prompt delivery. Additive:
    /// absent in older rows, no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_mode_id: Option<String>,

    /// Scratch-session marker. When true, `project_path` points at an
    /// auto-provisioned directory under `<app_dir>/scratch/<id>/` that the
    /// deletion path removes on `aoe rm` (unless the user opts in to keeping
    /// the directory). Mutually exclusive with worktree/workspace.
    /// See `src/session/scratch.rs`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scratch: bool,
    /// Created with its `on_create` hooks skipped (`skip_on_create`), so their setup never ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_without_setup: bool,

    // Git worktree integration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_info: Option<WorktreeInfo>,

    // Multi-repo workspace integration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_info: Option<WorkspaceInfo>,

    // Docker sandbox integration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_info: Option<SandboxInfo>,
    /// Target of the last container this row built or adopted; absent on older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_pin: Option<SandboxPin>,
    /// Filesystem generation used by this container's private agent stores.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub sandbox_store_generation: u8,
    /// Immutable source and destination pairs while a v027 transition is pending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox_store_transition_paths: Vec<SandboxStoreTransitionPath>,
    /// Scheduling cache only; host-owned physical-root receipts authorize use.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub(crate) sandbox_content_policy: u8,
    /// Retired native contexts and their transaction-owned fresh-start notices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sandbox_content_resets:
        Vec<crate::migrations::v033_isolate_sandbox_content::SandboxContentReset>,

    // Paired terminal session
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_info: Option<TerminalInfo>,

    // Agent session ID for conversation persistence
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_session_id"
    )]
    pub agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_binding: Option<ConversationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_binding: Option<ConversationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_execution: Option<ActiveExecution>,
    /// Set in place of `active_execution` by a sandboxed launch that resolved no execution. A row
    /// without it is unmarked: a restart stops nothing in its container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sandbox_launch: Option<SandboxLaunch>,
    /// The launch that minted the stored unconfirmed id; gates a capture owner's absence report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) minted_launch: Option<MintedLaunch>,
    /// Set by a capture owner's absence report; consumed by the next launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unwritten_pin: Option<UnwrittenPin>,
    /// Poller observations must carry this through the storage CAS to update the sid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omp_capture_generation: Option<String>,
    /// Monotone token for pane lifecycle commits. Async/CLI result merges may
    /// update lifecycle-owned fields only when they are at least this recent.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub lifecycle_generation: u64,

    /// Session ids this row used under a *previous* `tool`, keyed by that
    /// tool's name, so an engine swap back (`claude` -> `pi` -> `claude`)
    /// resumes the original conversation instead of starting a third one.
    /// Written and read only by [`Self::swap_tool`], which parks the outgoing
    /// agent's ids and consumes the incoming agent's entry, so the map holds at
    /// most one entry per tool the row has ever run under.
    ///
    /// `resume_probe_failed_sid` is not parked: restoring a conversation after
    /// an engine swap permits one new resume probe.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub prior_tool_session_ids: HashMap<String, PriorToolSession>,

    /// Durable loop-breaker for ambiguous resume-probe failures. When this
    /// equals `agent_session_id`, the next default resume cascade starts fresh
    /// instead of repeating the failed probe. Explicit pins and direct starts
    /// may retry after shared native-context validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_probe_failed_sid: Option<String>,

    /// User intent gating `acquire_session_id`. See `ResumeIntent` for
    /// semantics. Non-`Default` values (`Use`, `Cleared`) are written only
    /// by user-initiated CLI commands; daemon-internal paths demote to
    /// `Default` only (one-shot `Cleared` auto-promote, cascade Tier-1
    /// `Use(stale_sid)` downgrade), both CAS-guarded, so a daemon restart
    /// cannot silently undo a user-set pin.
    #[serde(default, skip_serializing_if = "ResumeIntent::is_default")]
    pub resume_intent: ResumeIntent,

    /// Runtime-only, one-shot: set by `start_with_resume_fallback` right
    /// before calling `start_with_size_opts` to force this single launch
    /// through the `ResumeIntent::Cleared` path (no `--resume` flag, fresh
    /// sid) without persisting a real `Cleared` write ahead of time. Not
    /// serialized; `reconcile_from_disk` explicitly carries it across the
    /// `*self = disk` reload since it otherwise has no disk representation.
    /// Consumed (reset to `false`) at the top of `start_with_size_opts`. See
    /// #2609.
    #[serde(skip)]
    pub(crate) force_fresh_next_launch: bool,

    /// Runtime-only, launch-scoped: the leading positional words of `extra_args` the
    /// outgoing launch already delivered. `None` strips every positional word;
    /// `Some(words)` drops only those. Set by the restart handler; never serialized.
    #[serde(skip)]
    pub extra_args_delivered_turns: Option<Vec<String>>,

    /// Runtime-only, launch-scoped: the `extra_args` the restart replaced, so a launch
    /// that never started can put them back and keep the prompt undelivered.
    #[serde(skip)]
    pub replaced_extra_args: Option<String>,

    /// Runtime-only, launch-scoped: the same as `extra_args_delivered_turns`, for the
    /// stored command.
    #[serde(skip)]
    pub command_delivered_turns: Option<Vec<String>>,

    /// Runtime-only, launch-scoped: the command the restart replaced, kept for the same
    /// reason as `replaced_extra_args`.
    #[serde(skip)]
    pub replaced_command: Option<String>,

    /// Runtime-only, launch-scoped: this launch created the pane that runs its command, so
    /// its startup prompt may have been read already.
    #[serde(skip)]
    pub launch_created_pane: bool,

    /// Runtime-only: the child sid that settled a pending fork before the
    /// launch capture ran, so the resume policy does not drop it.
    #[serde(skip)]
    pub(crate) recovered_fork_child: Option<String>,

    /// Runtime-only: which profile this instance was loaded from. Not persisted to disk.
    #[serde(default, skip_serializing)]
    pub source_profile: String,

    // Push-notification per-session overrides. None means "inherit the
    // server-wide default for this event type" (WebConfig.notify_on_*).
    // Some(true)/Some(false) is an explicit user toggle and takes
    // precedence over the global. Because the overrides are per-event-
    // type, a session can opt INTO an event that is globally off (e.g.,
    // Running to Idle), not just opt out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_waiting: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_idle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_error: Option<bool>,

    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mcp_toggles: crate::session::mcp::mcp_toggle::McpToggles,

    /// External work-queue dispatcher completion callback: an HTTP POST
    /// fires here when this session transitions to Idle, Waiting, or Error.
    /// Set only at session-create time via `CreateSessionBody.callback_url`;
    /// never exposed in `SessionResponse` (list/get) since URLs commonly
    /// embed bearer tokens. See #3156.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
    /// Caller-supplied idempotency key from `POST /api/sessions`, persisted
    /// so a retry (even across a daemon restart) can be matched back to this
    /// instance instead of creating a duplicate. See #3156.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,

    /// Per-session override for the diff base ref. Takes precedence
    /// over `DiffConfig.default_branch` and the auto-detected default
    /// branch. Set when the eventual PR target differs from the project
    /// default (e.g. stacked PRs, hotfix off `release/*`). See #970.
    ///
    /// Accepts either a short branch name (`"main"`, `"release-1.2"`)
    /// or a remote-qualified ref (`"upstream/main"`); the diff resolver
    /// hands it straight to `compute_changed_files`, whose
    /// `get_commit_from_ref` resolves both forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch_override: Option<String>,
    /// Bumped on every accepted write to `base_branch_override`, so a client can
    /// make the write conditional. Used when the session has no workspace repos.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub diff_base_generation: u64,

    /// Place in the shared Custom order, derived by the Daemon from its workspace's
    /// position in `workspace-ordering.json` and carried by the runtime snapshot. Never
    /// stored on the row. `None` sorts first, newest first.
    #[serde(skip)]
    pub sort_index: Option<u32>,
    /// How this session is rendered: `Structured` (ACP native rendering) or
    /// `Terminal` (raw tmux pane). When `Structured`, aoe spawns an ACP agent
    /// subprocess and renders structured events natively; tmux integration is
    /// bypassed for this session.
    #[serde(default, skip_serializing_if = "View::is_terminal")]
    pub view: View,
    /// Optional structured view agent name (e.g., "claude-code", "pi",
    /// "gemini"). When None, the structured view picks the default for the
    /// session's tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Optional model id, passed at spawn as `AOE_AGENT_MODEL` (e.g.,
    /// "claude-opus-4-7", "gpt-5"). The value is forwarded to the agent and
    /// also applied through the adapter's advertised ACP model option.
    /// Accepted model ids depend on the agent and its adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    /// LLM backend this session is pinned to, one of
    /// `session::environment::AGENT_PROVIDERS`. `None` lets the host
    /// environment decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_provider: Option<String>,
    /// Reasoning effort ("thought level") this session was explicitly pinned
    /// to, applied through the agent's `category:"thought_level"` config
    /// option after every worker (re)spawn. `None` means the session inherits
    /// whatever the per-agent configured default resolves to at spawn time, so
    /// only an explicit pick (structured view picker, or an explicit effort on
    /// create) is stored here. Cleared on an agent switch: effort vocabularies
    /// are adapter-specific, so the old agent's value is meaningless to the
    /// new one. Additive: absent in older rows, no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_effort: Option<String>,
    /// Picks on `category:"model_config"` on/off options (Fast mode,
    /// Ultracode), keyed by option id and re-applied after the model and
    /// effort on every worker (re)spawn. An option the current model does not
    /// advertise is skipped, not dropped. Cleared on an agent switch. Additive:
    /// absent in older rows, no migration.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub acp_model_config: std::collections::BTreeMap<String, String>,
    /// Agent-assigned ACP session id captured from `session/new`. When
    /// the agent advertises `agent_capabilities.load_session = true`
    /// (claude-agent-acp does), the next spawn calls `session/load`
    /// with this id so the agent reloads its on-disk transcript and
    /// the model retains context across `aoe serve` restarts. Cleared
    /// on acp_disable, session delete, or `session/load` failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,

    /// Set when this session was imported from an existing Claude Code
    /// session on disk, or switched to Structured view with its terminal
    /// conversation. While true, the next structured spawn seeds the
    /// event store from the agent's `session/load` history replay (instead
    /// of suppressing it like a normal reattach does) so the imported
    /// transcript renders. Cleared once the load completes and the history
    /// is durably stored. See #2276.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_pending: Option<bool>,

    /// One-shot structured-fork seed: the parent ACP session id to fork from
    /// on first connect. Set at creation, consumed when the adapter assigns
    /// the forked child id (see `apply_acp_session_change`). `None` for
    /// non-fork sessions. Skipped in serialization when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_pending: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_source_store: Option<PathBuf>,

    /// Set by a structured view agent switch. The next terminal handoff then
    /// runs the new agent's tool with a fresh conversation, and refuses when
    /// the agent has no terminal tool.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_rebind_pending: bool,

    /// Set until an agent switch's target establishes its session.
    /// Boxed: rows sit in futures that run near the thread stack limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_switch_undo: Option<Box<AgentSwitchUndo>>,

    // Live process state and durable capture-generation guards.
    /// Latest ACP initialize result for session/load. A daemon restart returns
    /// this to unknown until the worker reconnects.
    #[serde(skip)]
    pub acp_load_session_capable: Option<bool>,
    #[serde(skip)]
    pub last_error_check: Option<std::time::Instant>,
    #[serde(skip)]
    pub last_start_time: Option<std::time::Instant>,
    /// Last status a caller has actually observed live, as distinct from
    /// the disk-loaded `status` field. `None` means no live observation
    /// exists yet for this in-memory object, so
    /// [`Self::update_status_with_metadata`] seeds the baseline on its
    /// first call without restamping. Every fresh disk load (TUI
    /// relaunch, daemon tick) starts with `None` because of
    /// `#[serde(skip)]`, and [`Instance::new`] also starts with `None` so
    /// in-memory and disk-loaded paths have the same first-check
    /// semantics. See #2690.
    ///
    /// The `#[serde(skip)]` + `Instance::new`-time `None` seed rely on
    /// construction-ordering: [`Instance::new`] is called before the
    /// instance enters any shared state (`state.instances`, `Storage`),
    /// so a poll thread cannot observe it mid-construction. Safety here
    /// is by construction-ordering, not by synchronization.
    #[serde(skip)]
    pub live_status_baseline: Option<Status>,
    /// Whether this in-memory `Instance` has ever observed
    /// `tmux::SessionExistence::Present` since being loaded. `#[serde(skip)]`
    /// like `live_status_baseline`, so it starts `false` on every fresh disk
    /// load / daemon boot. Gates how long `update_status_with_metadata_inner`
    /// tolerates a sustained `SessionExistence::Unknown` before latching
    /// `Status::Error`: a session that was confirmed alive can be riding out
    /// a transient tmux-server blip, but a session that has never once been
    /// confirmed alive has nothing to "blip" from, so `Unknown` escalates
    /// much sooner for it. See `UNKNOWN_ERROR_WINDOW_NEVER_PRESENT` and
    /// `UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT`.
    #[serde(skip)]
    pub ever_confirmed_present: bool,
    /// Instant this instance most recently entered a continuous streak of
    /// `tmux::SessionExistence::Unknown`. `None` while the last known
    /// existence was `Present`/`Absent`; set on the first `Unknown`
    /// observation of a streak and cleared the moment a `Present` or
    /// confirmed `Absent` reading breaks it. Compared against
    /// `UNKNOWN_ERROR_WINDOW_NEVER_PRESENT` /
    /// `UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT` to decide whether a
    /// sustained-`Unknown` session should latch `Status::Error`.
    #[serde(skip)]
    pub unknown_since: Option<std::time::Instant>,

    /// What the last detection left behind, for the next one to read. See
    /// [`DetectionState`]: every poller decides on a copy of this row, so
    /// each one has to carry this field back or the confirming poll never
    /// arrives (#3642).
    #[serde(skip)]
    pub detection: DetectionState,
    /// The agent's mode as the last capture read it from the mode line under its input box. Carried
    /// with `detection`, but outside it, so a change reaches the projection fingerprint.
    #[serde(skip)]
    pub agent_mode: Option<String>,

    /// Runtime-only `KEY=VALUE` pairs minted by
    /// `host_hooks.before_session` for the host launch currently being
    /// assembled. They are appended after resolved static profile values in
    /// the protected one-shot pane environment file, so minted values win
    /// without entering tmux argv, pane metadata, or session environment.
    ///
    /// `#[serde(skip)]` is intentional and load-bearing: these values may be
    /// secrets with a short lifetime, so persisting them would leak them and
    /// replay stale values on a later launch. Every host launch re-mints them
    /// from scratch.
    #[serde(skip)]
    pending_host_env: Vec<(String, String)>,
    /// What the sandbox login admission of the launch in progress ran with (the target agent
    /// and the request's environment), so the come-up gates on the same launch. May hold a
    /// secret; never persisted, never printed.
    #[serde(skip)]
    launch_admission: Option<container::LaunchAdmission>,
    /// The come-up's `before_start` environment was already resolved, ahead of the
    /// destructive steps of this launch: the come-up itself does not mint again.
    #[serde(skip)]
    before_start_minted_for_launch: bool,
    /// The row is the Terminal destination a switch is preparing ahead of retirement: a reload
    /// from the store re-applies the pending agent rebind, so the container is the
    /// destination tool's. A running container built for another tool is the live runner's:
    /// it is left for retirement ([`container::DestinationContainerDeferred`]).
    #[serde(skip)]
    pub terminal_destination_preflight: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_started_at: Option<std::time::SystemTime>,

    /// A pane launch was dispatched but its birth has not been proved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_native_birth_generation: Option<u64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_birth_checkpoint: Option<Box<NativeBirthCheckpoint>>,

    /// Set when this pane's launch line carried the Pi session-id extension.
    /// After reload, the recorded Pi capture context admits its scoped publisher.
    #[serde(skip)]
    pi_extension_launched: bool,
    #[serde(skip)]
    pub identity_publisher_launched: bool,
    /// The routed store the last host hook approval check compared.
    #[serde(skip)]
    checked_hook_root: Option<std::path::PathBuf>,
    /// Absolute transcript path this Pi pane last published. Pi indexes
    /// sessions by their starting cwd, so this is what resumes a conversation
    /// whose managed worktree has since moved; the id alone would resolve to
    /// nothing there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_session_path: Option<String>,

    #[serde(skip)]
    pub last_error: LastError,
    #[serde(skip)]
    pub last_error_evidence: Option<OperationErrorEvidence>,
    #[serde(skip)]
    pub capture_poller: capture_slot::CapturePollerSlot,
    /// Session IDs invalidated at a fresh-generation boundary. Persisting this
    /// set prevents a process restart from resurrecting an abandoned ID from a
    /// still-present upstream artifact.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub retroactive_capture_excludes: HashSet<ConversationBinding>,
    #[serde(skip)]
    pub pane_dead_observed: bool,

    #[serde(skip)]
    pub agent_pane: PaneObservation,
    #[serde(skip)]
    pub auxiliary: Vec<AuxiliaryObservation>,

    /// Live FileWatchService handle for in-process Local fast-path
    /// notifications when this Instance's storage is mutated. `None` for
    /// Instances created via `Instance::new` without explicit injection;
    /// `Storage::load*` injects its own Arc into every loaded Instance
    /// so daemon and TUI hot paths reach the live service. Use sites
    /// fall back to `FileWatchService::noop()` when `None`, so ad-hoc
    /// constructions remain functional without an explicit injection.
    #[serde(skip, default)]
    pub file_watch: Option<std::sync::Arc<crate::file_watch::FileWatchService>>,
}

impl aoe_daemon_client::SessionRef for Instance {
    fn id(&self) -> &str {
        &self.id
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn project_path(&self) -> &str {
        &self.project_path
    }
}

impl Instance {
    pub fn record_failed_purge(&mut self, forced: bool) {
        self.failed_purge = self.trashed_at.zip(self.trash_lifecycle_id.as_ref()).map(
            |(trashed_at, trash_lifecycle_id)| FailedPurge {
                lifecycle_generation: self.lifecycle_generation,
                trashed_at,
                trash_lifecycle_id: trash_lifecycle_id.clone(),
                forced,
            },
        );
    }

    pub fn failed_purge_forced(&self) -> Option<bool> {
        self.failed_purge
            .as_ref()
            .filter(|failed| {
                failed.lifecycle_generation == self.lifecycle_generation
                    && Some(failed.trashed_at) == self.trashed_at
                    && self.trash_lifecycle_id.as_ref() == Some(&failed.trash_lifecycle_id)
            })
            .map(|failed| failed.forced)
    }
}
