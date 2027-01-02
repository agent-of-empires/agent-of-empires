//! The session facts every read surface (CLI, runtime wire, REST) shares.
//!
//! Borrowed and typed so each surface formats timestamps and names fields to
//! its own contract without a second derivation from the `Instance`.

use crate::time::Timestamp;

use super::{Instance, SessionBucket, Status, WorkspaceRepo, WorktreeInfo};

pub use aoe_daemon_client::{
    RecoveryActions, SessionRecovery, SessionRecoveryAction, SessionRecoveryReason,
    SessionRecoveryRequest,
};

/// Inputs are observations, never worker presence or historical Ready events.
pub struct RecoveryObservation<'a> {
    pub diagnostic: Option<&'a str>,
    pub managed_resume_cause: Option<super::ManagedResumeCause>,
    pub operation_failed: bool,
    pub evidence: Option<super::OperationErrorEvidence>,
    pub runtime: super::RuntimeEvidence,
    pub work_in_progress: bool,
    pub output_uncertain: bool,
    pub owned_input: bool,
    pub owned_runtime: bool,
    pub same_qualified: bool,
    pub replacement_qualified: bool,
    pub channel_unavailable: bool,
}

pub fn project_recovery(
    row: &Instance,
    observation: RecoveryObservation<'_>,
    expected: String,
    mutations: bool,
) -> Option<SessionRecovery> {
    use super::{ErrorBlockingScope, RuntimeEvidence};
    use SessionRecoveryReason::*;
    let diagnostic = observation
        .diagnostic
        .or(row.last_error.as_deref())
        .or_else(|| {
            observation
                .managed_resume_cause
                .and_then(|cause| cause.message().lines().next())
        });
    let evidence = observation.evidence.or(row.last_error_evidence);
    let exited = matches!(observation.runtime, RuntimeEvidence::PaneExited { .. });
    let failed_probe = row.resume_probe_failed_sid.is_some()
        && row.resume_probe_failed_sid == row.agent_session_id;
    // Status hooks can be undecided while a Terminal still has a live pane.
    let unknown_without_live_terminal = row.status == Status::Unknown
        && (row.is_structured() || row.agent_pane.state != super::PanePresence::Alive);
    let reason = if diagnostic.is_some()
        && (observation.operation_failed
            || evidence
                .is_some_and(|error| error.blocking_scope == Some(ErrorBlockingScope::Operation)))
    {
        OperationFailed
    } else if observation.channel_unavailable {
        ChannelUnavailable
    } else if failed_probe {
        ProbeFailed
    } else if exited {
        RuntimeExited
    } else if (diagnostic.is_some() || row.status == Status::Error) && !observation.same_qualified {
        IdentityUnattested
    } else if diagnostic.is_some() || unknown_without_live_terminal {
        ObservationUnknown
    } else {
        return None;
    };
    let mutable = mutations && recovery_mutable(row);
    let idle = !observation.work_in_progress;
    let actions = RecoveryActions {
        attach: !matches!(row.status, Status::Creating | Status::Deleting),
        retry_operation: mutable && diagnostic.is_some() && retry_permitted(&observation, evidence),
        restart_same: mutable
            && idle
            && observation.same_qualified
            && observation.replacement_qualified,
        stop: mutable && observation.owned_runtime,
        fresh: mutable && idle && observation.replacement_qualified,
    };
    Some(SessionRecovery {
        reason,
        diagnostic: diagnostic
            .map(crate::acp::acp_client::public_diagnostic)
            .unwrap_or_else(|| match reason {
                RuntimeExited => "The observed runtime exited.".to_owned(),
                ChannelUnavailable => "The agent channel is unavailable.".to_owned(),
                ProbeFailed => "The selected conversation did not pass its resume probe.".to_owned(),
                _ => "Current runtime or conversation authority is not established.".to_owned(),
            }),
        evidence,
        runtime: observation.runtime,
        work_in_progress: observation.work_in_progress,
        uncertainty: observation.output_uncertain.then(|| {
            "The previous input may have been accepted; its output could not be attributed. Do not resend it automatically.".to_owned()
        }),
        guidance: if observation.work_in_progress {
            "Agent work is still in progress. Observe it or explicitly stop it; no concurrent recovery operation is offered.".into()
        } else if let Some(cause) = observation.managed_resume_cause {
            cause.message().into()
        } else if !observation.same_qualified {
            "Observe the existing transcript and repair authentication or provider settings in the agent. Unknown identity grants no retry or Same shortcut. Fresh abandons pending AoE input and omits AoE restore flags; an undeclared wrapper may still restore its own history. Native and transcript history are retained.".into()
        } else {
            "Repair authentication or provider settings in the agent. Same preserves the qualified selection and sends no previous input. Fresh explicitly abandons pending AoE input, never replays prior input, and retains native and transcript history. Omitting AoE restore flags does not prevent an undeclared wrapper from restoring its own history.".into()
        },
        observe_expected: row
            .agent_pane_physical
            .as_deref()
            .filter(|_| !expected.is_empty() && !row.is_structured())
            .and_then(|physical| recovery_observation_selection(&expected, physical).ok()),
        actions,
        expected,
    })
}

fn recovery_mutable(row: &Instance) -> bool {
    row.ensure_startable().is_ok()
        && row.terminal_handoff.is_none()
        && row.launch_is_finalized()
        && !row.has_fresh_lifecycle_reservation(Timestamp::now())
        && !matches!(
            row.status,
            Status::Creating | Status::Deleting | Status::Starting
        )
}

fn retry_permitted(
    observation: &RecoveryObservation<'_>,
    evidence: Option<super::OperationErrorEvidence>,
) -> bool {
    !observation.work_in_progress
        && observation.owned_input
        && !observation.output_uncertain
        && evidence.is_some_and(|error| {
            error.retryable == Some(true)
                && error.blocking_scope == Some(super::ErrorBlockingScope::Operation)
        })
}

/// Equality witness only. Never decode this as authority or expose private launch material.
pub fn recovery_selection(row: &Instance, storage: &super::Storage) -> anyhow::Result<String> {
    let context = crate::acp::state::NativeEventContext::capture(row, storage)?;
    let mut digest = RecoveryDigest::new(b"aoe-session-recovery-selection-v1\0");
    serde_json::to_writer(
        &mut digest,
        &(
            context,
            (
                &row.tool,
                &row.command,
                &row.extra_args,
                &row.agent_session_id,
                &row.agent_session_binding,
                &row.resume_intent,
                &row.resume_binding,
                &row.pi_session_path,
            ),
            (
                &row.acp_session_id,
                &row.fork_pending,
                row.import_pending,
                row.runtime,
                &row.project_path,
                &row.agent_name,
                &row.agent_provider,
                &row.acp_establishment,
            ),
            (
                &row.active_execution,
                &row.resume_probe_failed_sid,
                &row.omp_capture_generation,
                row.capture_started_at,
                row.force_fresh_next_launch,
                &row.sandbox_info,
                &row.terminal_handoff,
                &row.pending_initial_turn,
                &row.queued_prompts,
            ),
        ),
    )?;
    Ok(digest.into_token())
}

pub fn recovery_observation_selection(
    expected: &str,
    physical: &super::LegacyToolObservation,
) -> anyhow::Result<String> {
    let mut digest = RecoveryDigest::new(b"aoe-session-recovery-observation-v1\0");
    serde_json::to_writer(&mut digest, &(expected, physical))?;
    Ok(digest.into_token())
}

struct RecoveryDigest(sha2::Sha256);

impl RecoveryDigest {
    fn new(domain: &[u8]) -> Self {
        use sha2::Digest;
        let mut digest = sha2::Sha256::new();
        digest.update(domain);
        Self(digest)
    }

    fn into_token(self) -> String {
        use sha2::Digest;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let bytes = self.0.finalize();
        let mut token = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            token.push(HEX[(byte >> 4) as usize] as char);
            token.push(HEX[(byte & 0xF) as usize] as char);
        }
        token
    }
}

impl std::io::Write for RecoveryDigest {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn terminal_recovery_observation(row: &Instance) -> RecoveryObservation<'_> {
    terminal_observation(row, true)
}

pub fn terminal_retry_allowed(
    row: &Instance,
    storage: &super::Storage,
    expected: &str,
) -> anyhow::Result<bool> {
    let Some(physical) = row.agent_pane_physical.as_deref() else {
        return Ok(false);
    };
    if row.is_structured()
        || row.last_error.as_deref().is_none()
        || !recovery_mutable(row)
        || !retry_permitted(&terminal_observation(row, false), row.last_error_evidence)
    {
        return Ok(false);
    }
    let selection = recovery_selection(row, storage)?;
    Ok(recovery_observation_selection(&selection, physical)? == expected)
}

fn terminal_observation(row: &Instance, qualify_same: bool) -> RecoveryObservation<'_> {
    use super::{PanePresence, RuntimeEvidence};
    let owned = row.agent_pane.state == PanePresence::Alive && row.agent_pane_physical.is_some();
    let runtime = match row.agent_pane.state {
        PanePresence::Alive if owned => RuntimeEvidence::PaneAlive,
        PanePresence::Dead => RuntimeEvidence::PaneExited { exit_code: None },
        _ => RuntimeEvidence::Unknown,
    };
    let same_qualified = qualify_same
        && row.pending_initial_turn.is_none()
        && row.clone().qualify_recovery_same().is_ok();
    // Unbound selections can fail qualification before command validation.
    let managed_resume_cause = if qualify_same
        && !same_qualified
        && matches!(row.status, Status::Error | Status::Unknown)
        && row.conversation_target().is_some()
    {
        crate::session::config::profile_config::resolve_config(&row.effective_profile())
            .and_then(|config| {
                Instance::execution_agent_for(&row.tool, &row.get_tool_command(), &config.session)
            })
            .err()
            .and_then(|error| error.downcast_ref::<super::ManagedResumeCause>().copied())
            .filter(|cause| *cause == super::ManagedResumeCause::WrapperContractRequired)
    } else {
        None
    };
    RecoveryObservation {
        diagnostic: row.last_error.as_deref(),
        managed_resume_cause,
        operation_failed: false,
        evidence: row.last_error_evidence,
        runtime,
        work_in_progress: matches!(
            row.status,
            Status::Running | Status::Waiting | Status::Starting
        ),
        output_uncertain: false,
        owned_input: owned && row.pending_initial_turn.is_none(),
        owned_runtime: owned,
        same_qualified,
        replacement_qualified: owned
            || matches!(
                row.agent_pane.state,
                PanePresence::Dead | PanePresence::Absent
            ),
        channel_unavailable: false,
    }
}

pub fn current_recovery(
    row: &Instance,
    storage: &super::Storage,
    folded: Option<&crate::acp::state::AcpState>,
    native: crate::acp::state::NativeAvailabilityProjection,
    mutations: bool,
) -> anyhow::Result<Option<SessionRecovery>> {
    use super::RuntimeEvidence;
    use crate::acp::establishment::AcpEstablishment;
    let expected = recovery_selection(row, storage)?;
    if !row.is_structured() {
        return Ok(project_recovery(
            row,
            terminal_recovery_observation(row),
            expected,
            mutations,
        ));
    }
    let context = crate::acp::state::NativeEventContext::capture(row, storage)?;
    let current = native.context() == Some(context);
    let available = current
        && (native.ready
            || native
                .unavailable
                .is_some_and(|unavailable| unavailable.source.is_channel_loss()));
    let pending = matches!(
        row.acp_establishment,
        Some(AcpEstablishment::Pending { .. })
    );
    let same_qualified = available
        && !pending
        && row.pending_initial_turn.is_none()
        && row.queued_prompts.is_empty()
        && row.check_acp_recovery_same(storage).is_ok();
    let observation = RecoveryObservation {
        managed_resume_cause: None,
        operation_failed: folded.is_some_and(|state| state.operation_diagnostic.is_some()),
        diagnostic: folded.and_then(|state| {
            state
                .operation_diagnostic
                .as_deref()
                .or(state.startup_diagnostic.as_deref())
        }),
        evidence: folded.and_then(|state| state.operation_error),
        runtime: if current && native.ready {
            RuntimeEvidence::AcpTransportReady
        } else if available && native.unavailable.is_some() {
            RuntimeEvidence::AcpTransportClosed
        } else {
            RuntimeEvidence::Unknown
        },
        work_in_progress: folded.is_none_or(|state| {
            state.turn_active
                || state.native_autonomous_active
                || state.cancelling
                || state.compacting
                || state.has_qualified_background_work()
                || !state.pending_approvals.is_empty()
                || !state.pending_elicitations.is_empty()
                || !state.original_decision_nonces.is_empty()
        }),
        output_uncertain: folded.is_some_and(|state| state.operation_output_uncertain),
        owned_input: current && native.ready_owner().is_some() && !pending,
        owned_runtime: available && !pending,
        same_qualified,
        replacement_qualified: available && !pending,
        channel_unavailable: available && native.unavailable.is_some(),
    };
    let mut recovery = project_recovery(row, observation, expected, mutations);
    if let Some(recovery) = recovery
        .as_mut()
        .filter(|recovery| recovery.actions.retry_operation)
    {
        let mut digest = RecoveryDigest::new(b"aoe-session-recovery-runner-v1\0");
        serde_json::to_writer(&mut digest, &(&recovery.expected, native.ready_owner()))?;
        recovery.observe_expected = Some(digest.into_token());
    }
    Ok(recovery)
}

pub struct SessionProjection<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub project_path: &'a str,
    pub group_path: &'a str,
    pub tool: &'a str,
    pub command: &'a str,
    /// Supplied by the caller: a store listing names its own profile, which can
    /// differ from the row's `source_profile`.
    pub profile: &'a str,
    pub status: Status,
    pub bucket: SessionBucket,
    pub created_at: Timestamp,
    pub last_accessed_at: Option<Timestamp>,
    pub idle_entered_at: Option<Timestamp>,
    pub last_idle_at: Option<Timestamp>,
    pub last_error: Option<&'a str>,
    pub last_error_evidence: Option<super::OperationErrorEvidence>,
    pub recovery: Option<SessionRecovery>,
    pub archived_at: Option<Timestamp>,
    pub ignored_at: Option<Timestamp>,
    pub hidden_at: Option<Timestamp>,
    pub trashed_at: Option<Timestamp>,
    pub active_snoozed_until: Option<Timestamp>,
    pub pinned_at: Option<Timestamp>,
    pub agent_session_id: Option<&'a str>,
    pub parent_session_id: Option<&'a str>,
    pub worktree: Option<&'a WorktreeInfo>,
    pub base_branch_override: Option<&'a str>,
    pub diff_base_generation: u64,
    pub workspace_repos: &'a [WorkspaceRepo],
}

impl<'a> SessionProjection<'a> {
    pub fn new(inst: &'a Instance, profile: &'a str) -> Self {
        Self {
            id: &inst.id,
            title: &inst.title,
            project_path: &inst.project_path,
            group_path: &inst.group_path,
            tool: &inst.tool,
            command: &inst.command,
            profile,
            status: inst.shown_status(),
            bucket: inst.effective_bucket(),
            created_at: inst.created_at,
            last_accessed_at: inst.last_accessed_at,
            idle_entered_at: inst.idle_entered_at,
            last_idle_at: inst.last_idle_at,
            last_error: inst.last_error.as_deref(),
            last_error_evidence: inst.last_error_evidence,
            recovery: project_recovery(
                inst,
                RecoveryObservation {
                    managed_resume_cause: None,
                    diagnostic: inst.last_error.as_deref(),
                    operation_failed: false,
                    evidence: inst.last_error_evidence,
                    runtime: super::RuntimeEvidence::Unknown,
                    work_in_progress: matches!(
                        inst.status,
                        Status::Running | Status::Waiting | Status::Starting
                    ),
                    output_uncertain: false,
                    owned_input: false,
                    owned_runtime: false,
                    same_qualified: false,
                    replacement_qualified: false,
                    channel_unavailable: false,
                },
                String::new(),
                false,
            ),
            archived_at: inst.archived_at,
            ignored_at: inst.ignored_at,
            hidden_at: inst.hidden_at,
            trashed_at: inst.trashed_at,
            active_snoozed_until: inst.active_snoozed_until(),
            pinned_at: inst.pinned_at,
            agent_session_id: inst.agent_session_id.as_deref(),
            parent_session_id: inst.parent_session_id.as_deref(),
            worktree: inst.worktree_info.as_ref(),
            base_branch_override: inst.base_branch_override.as_deref(),
            diff_base_generation: inst.diff_base_generation,
            workspace_repos: inst.all_repos(),
        }
    }

    pub fn has_managed_worktree(&self) -> bool {
        self.worktree
            .is_some_and(|worktree| worktree.managed_by_aoe)
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::session::{
        ErrorBlockingScope, ErrorEvidenceSource, ErrorOperation, OperationErrorEvidence,
        PanePresence, ResumeIntent, RuntimeEvidence, Storage,
    };

    #[test]
    #[serial_test::serial]
    fn missing_wrapper_contract_projects_canonical_repair_without_granting_actions() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("wrapper recovery", "/tmp/project");
        row.tool = "claude".into();
        row.command = "work-claude".into();
        row.status = Status::Error;
        row.agent_session_id = Some("retained-native-id".into());
        let wrapper = project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            true,
        )
        .unwrap();
        assert_eq!(wrapper.reason, SessionRecoveryReason::IdentityUnattested);
        assert_eq!(
            wrapper.guidance,
            crate::session::ManagedResumeCause::WrapperContractRequired.message()
        );
        assert!(!wrapper.actions.restart_same && !wrapper.actions.retry_operation);

        row.status = Status::Running;
        assert!(project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            true,
        )
        .is_none());
        row.status = Status::Error;
        row.command = "claude".into();
        let unqualified = project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            true,
        )
        .unwrap();
        assert_eq!(
            unqualified.reason,
            SessionRecoveryReason::IdentityUnattested
        );
        assert_ne!(unqualified.diagnostic, wrapper.diagnostic);
        assert_eq!(wrapper.actions, unqualified.actions);
    }

    #[test]
    fn ambiguous_status_alone_does_not_replace_a_live_terminal_with_recovery() {
        let mut row = Instance::new("live terminal", "/tmp/project");
        row.status = Status::Unknown;
        row.agent_pane.state = PanePresence::Alive;
        assert!(SessionProjection::new(&row, "test").recovery.is_none());

        row.last_error.set("operation failed");
        assert!(SessionProjection::new(&row, "test").recovery.is_some());

        row.last_error.clear();
        row.agent_pane.state = PanePresence::Absent;
        assert_eq!(
            SessionProjection::new(&row, "test")
                .recovery
                .unwrap()
                .reason,
            SessionRecoveryReason::ObservationUnknown
        );
    }

    #[test]
    fn unknown_observation_never_turns_retry_metadata_or_a_raw_id_into_permission() {
        let mut row = Instance::new("unknown recovery", "/tmp/project");
        row.agent_session_id = Some("raw-id".into());
        row.status = Status::Error;
        row.last_error.set("operation failed");
        let mut evidence = OperationErrorEvidence::new(
            ErrorEvidenceSource::LocalPromptResult,
            ErrorOperation::Prompt,
        );
        evidence.blocking_scope = Some(ErrorBlockingScope::Operation);
        evidence.retryable = Some(true);
        row.last_error_evidence = Some(evidence);
        let projected = project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            true,
        )
        .unwrap();
        assert_eq!(projected.reason, SessionRecoveryReason::OperationFailed);
        assert_eq!(projected.runtime, RuntimeEvidence::Unknown);
        assert_eq!(projected.evidence, Some(evidence));
        assert!(projected.actions.attach);
        assert!(!projected.actions.retry_operation);
        assert!(!projected.actions.restart_same);
        assert!(!projected.actions.stop);
        assert!(!projected.actions.fresh);
        assert_eq!(row.agent_session_id.as_deref(), Some("raw-id"));
        assert_eq!(row.resume_intent, ResumeIntent::Default);
    }

    #[test]
    fn confirmed_terminal_exit_offers_explicit_fresh_without_inventing_same_or_stop_authority() {
        let mut row = Instance::new("exited recovery", "/tmp/project");
        row.status = Status::Stopped;
        row.agent_pane.state = PanePresence::Absent;
        let absent = terminal_recovery_observation(&row);
        assert_eq!(absent.runtime, RuntimeEvidence::Unknown);
        assert!(!absent.owned_input && !absent.owned_runtime);
        assert!(project_recovery(&row, absent, "opaque".into(), true).is_none());
        row.agent_pane.state = PanePresence::Dead;
        row.agent_session_id = Some("unqualified-history".into());
        let recovery = project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            true,
        )
        .unwrap();
        assert_eq!(recovery.reason, SessionRecoveryReason::RuntimeExited);
        assert!(matches!(
            recovery.runtime,
            RuntimeEvidence::PaneExited { .. }
        ));
        assert!(recovery.actions.attach && recovery.actions.fresh);
        assert!(!recovery.actions.restart_same && !recovery.actions.retry_operation);
        assert!(!recovery.actions.stop);
        let readonly = project_recovery(
            &row,
            terminal_recovery_observation(&row),
            "opaque".into(),
            false,
        )
        .unwrap();
        assert!(readonly.actions.attach);
        assert!(!readonly.actions.fresh);
        assert_eq!(row.agent_session_id.as_deref(), Some("unqualified-history"));
    }

    #[test]
    #[serial_test::serial]
    fn autonomous_native_work_blocks_replacement_but_keeps_attach_and_stop() {
        use crate::acp::state::{
            AcpState, NativeAvailabilityProjection, NativeEventContext, NativeEventOrigin,
            SubagentRecord, SubagentState,
        };

        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("recovery").unwrap();
        let mut row = Instance::new("native recovery", "/tmp/project");
        row.source_profile = "recovery".into();
        row.runtime = crate::session::View::Structured;
        let context = NativeEventContext::capture(&row, &storage).unwrap();
        let mut native =
            NativeAvailabilityProjection::resolve(None, Some(context), None, false, None);
        native.ready = true;
        let mut state = AcpState {
            operation_diagnostic: Some("prompt failed".into()),
            native_autonomous_active: true,
            ..Default::default()
        };

        let busy = current_recovery(&row, &storage, Some(&state), native, true)
            .unwrap()
            .unwrap();
        assert_eq!(busy.reason, SessionRecoveryReason::OperationFailed);
        assert!(busy.work_in_progress);
        assert!(!busy.actions.restart_same && !busy.actions.fresh);
        assert!(busy.actions.attach && busy.actions.stop);

        state.native_autonomous_active = false;
        let context = serde_json::to_value([7u8; 32]).unwrap();
        let origin: NativeEventOrigin = serde_json::from_value(serde_json::json!({
            "context": context,
            "generation": 1,
            "attempt_id": "00000000-0000-0000-0000-000000000001",
            "producer": "00000000-0000-0000-0000-000000000002",
            "owner": null,
        }))
        .unwrap();
        let qualified = std::sync::Arc::new(crate::acp::event_sender::NativeChildProvenance {
            origin,
            ancestry: vec![
                agent_client_protocol::v1::schema::SessionId::from("root"),
                agent_client_protocol::v1::schema::SessionId::from("child"),
            ]
            .into(),
        });
        state.subagents = vec![SubagentRecord {
            session_id: "child".into(),
            parent_session_id: "root".into(),
            provenance: Some(qualified),
            parent_tool_call_id: None,
            title: None,
            description: None,
            state: SubagentState::Running,
            stop_reason: None,
            error: None,
            cancel_capable: false,
            model: None,
            background: false,
            runs: 0,
        }];
        let busy_child = current_recovery(&row, &storage, Some(&state), native, true)
            .unwrap()
            .unwrap();
        assert!(busy_child.work_in_progress);
        assert!(!busy_child.actions.restart_same && !busy_child.actions.fresh);
        assert!(busy_child.actions.attach && busy_child.actions.stop);

        state.subagents[0].provenance = None;
        let unqualified = current_recovery(&row, &storage, Some(&state), native, true)
            .unwrap()
            .unwrap();
        assert!(unqualified.actions.fresh);
    }

    #[test]
    #[serial_test::serial]
    fn selection_fences_same_id_binding_intent_capture_generation_and_physical_namespace() {
        let _home = crate::session::test_support::isolate_app_dir();
        let first = Storage::new_unwatched("first").unwrap();
        let second = Storage::new_unwatched("second").unwrap();
        let mut row = Instance::new("selection", "/tmp/project");
        row.source_profile = "first".into();
        row.agent_session_id = Some("same-id".into());
        let original = recovery_selection(&row, &first).unwrap();
        let mut changed = row.clone();
        changed.resume_intent = ResumeIntent::Use("same-id".into());
        assert_ne!(original, recovery_selection(&changed, &first).unwrap());
        changed = row.clone();
        changed.omp_capture_generation = Some("different-capture".into());
        assert_ne!(original, recovery_selection(&changed, &first).unwrap());
        changed = row.clone();
        changed.lifecycle_generation += 1;
        assert_ne!(original, recovery_selection(&changed, &first).unwrap());
        changed = row.clone();
        changed.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: "same-id".into(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Asserted,
            transcript_path: Some("/different/transcript.jsonl".into()),
        });
        assert_ne!(original, recovery_selection(&changed, &first).unwrap());
        assert_ne!(original, recovery_selection(&row, &second).unwrap());
        assert_eq!(original, recovery_selection(&row, &first).unwrap());
        assert!(!original.contains("same-id"));
    }
}
