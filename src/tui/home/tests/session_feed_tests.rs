//! Canonical session projection, including terminal and structured rows.
use super::*;
use crate::session::Status;
use crate::tui::home::PendingStructuredInput;
use crate::tui::session_feed::{SessionFeed, SessionFeedResult};

fn structured_row(env: &mut TestEnv, status: Status) -> String {
    let mut inst = Instance::new("acp-session", "/tmp/repo");
    inst.source_profile = "test".to_string();
    inst.tool = "claude".into();
    inst.runtime = crate::session::View::Structured;
    inst.status = status;
    let id = inst.id.clone();
    env.view.add_instance(inst);
    seed_profile("test", &env.view.cloned_instances());
    id
}

fn pending_daemon_approvals() -> Vec<crate::daemon::PendingApproval> {
    vec![crate::daemon::PendingApproval {
        nonce: format!("nonce-{}", uuid::Uuid::new_v4()),
        tool_name: "Bash".to_string(),
        target: "echo hi".to_string(),
        destructive: false,
        choice: false,
        accepted_decision: None,
        retry: false,
    }]
}

fn update(view: &HomeView, id: &str, status: Status) -> crate::daemon::SessionResponse {
    daemon_row(
        view.get_instance(id).expect("fixture row"),
        &format!("{status:?}"),
    )
}

#[test]
#[serial]
fn daemon_status_moves_a_structured_row_off_idle() {
    let mut env = create_test_env_empty();
    let id = structured_row(&mut env, Status::Idle);

    env.view
        .apply_daemon_status_update(&update(&env.view, &id, Status::Running));

    assert_eq!(
        env.view.get_instance(&id).map(|i| i.status),
        Some(Status::Running),
        "a Running turn on the daemon must move the TUI's pill"
    );
}

fn daemon_row(instance: &Instance, status: &str) -> crate::daemon::SessionResponse {
    let mut row = crate::server::api::sessions::session_response_from_instance(instance);
    row.status = status.into();
    row.last_error = None;
    row.last_error_evidence = None;
    row.pane_dead_observed = false;
    row
}

#[test]
#[serial]
fn fresh_recovery_preserves_new_input_and_restores_old_input_only_on_rejection() {
    use crate::daemon::{MutationReceipt, RestartOutcome};
    use crate::session::{
        RecoveryActions, RuntimeEvidence, SessionRecovery, SessionRecoveryAction,
        SessionRecoveryReason, SessionRecoveryRequest,
    };

    for (accepted, coded, lost) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut env = create_test_env_empty();
        let id = structured_row(&mut env, Status::Error);
        env.view.select_session_by_id(&id);
        let mut row = daemon_row(env.view.get_instance(&id).unwrap(), "Error");
        row.recovery = Some(SessionRecovery {
            reason: SessionRecoveryReason::OperationFailed,
            diagnostic: "failed".into(),
            evidence: None,
            runtime: RuntimeEvidence::AcpTransportReady,
            work_in_progress: false,
            uncertainty: None,
            guidance: "Start fresh".into(),
            actions: RecoveryActions {
                fresh: true,
                ..Default::default()
            },
            expected: "observed-selection".into(),
            observe_expected: None,
        });
        let SessionFeedResult::Snapshot(mut snapshot) = snapshot_of(vec![row]) else {
            unreachable!();
        };
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        env.view.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(
                vec!["previous submission".into()],
                "previous draft".into(),
            ),
        );

        env.view
            .operation_retry_drafts
            .insert(id.clone(), "old Retry draft".into());
        let mut respond =
            (!coded && !lost).then(|| env.view.session_feed.restart_driver_for_test());
        let mut capture =
            (coded || lost).then(|| env.view.session_feed.capture_request_driver_for_test());
        env.view
            .restart_selected_recovery(SessionRecoveryRequest {
                action: SessionRecoveryAction::Fresh,
                expected: "observed-selection".into(),
            })
            .unwrap();
        env.view.apply_restart_results();
        assert!(!env.view.pending_paste_for_structured_view.contains_key(&id));
        env.view.pending_paste_for_structured_view.insert(
            id.clone(),
            PendingStructuredInput::from_parts(vec!["new submission".into()], "new draft".into()),
        );

        let committed = std::sync::Arc::make_mut(&mut snapshot);
        committed.cursor.revision += 1;
        let row = &mut committed.contents.sessions[0];
        let response = if accepted {
            row.lifecycle_generation += 1;
            row.recovery = None;
            Ok(MutationReceipt {
                cursor: committed.cursor.clone(),
                outcome: RestartOutcome {
                    lifecycle_generation: row.lifecycle_generation,
                    profile: row.profile.clone(),
                    target: None,
                },
            })
        } else {
            Err("definitively refused".into())
        };
        if let Some(respond) = respond.as_mut() {
            assert!(respond(response).is_some());
        } else {
            let request = capture.as_mut().unwrap()().unwrap();
            assert_eq!(request.id, id);
            assert!(matches!(
                &request.request,
                crate::tui::session_feed::SessionRequest::Mutation(
                    crate::daemon::SessionMutation::Restart(_)
                )
            ));
            if coded {
                request.fail_client(crate::daemon::DaemonClientError::Status {
                    status: reqwest::StatusCode::CONFLICT,
                    code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
                    body: "restart refused".into(),
                    truncated: false,
                });
            } else {
                drop(request);
            }
        }
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
        env.view.apply_restart_results();
        let (completed, draft) = env
            .view
            .pending_paste_for_structured_view
            .remove(&id)
            .expect("post-Fresh input survives")
            .into_parts();
        let completed: Vec<_> = completed
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect();
        if accepted || lost {
            assert!(!env.view.operation_retry_drafts.contains_key(&id));
            assert_eq!(completed, ["new submission"]);
            assert_eq!(draft.text, "new draft");
        } else {
            assert_eq!(
                env.view.operation_retry_drafts.get(&id).map(String::as_str),
                Some("old Retry draft"),
                "definite refusal (coded={coded}) must preserve the previous Retry draft"
            );
            assert_eq!(completed, ["previous submission", "new submission"]);
            assert_eq!(draft.text, "previous draft\nnew draft");
        }
    }
}

/// A `default`-profile row held by the view, returned whole so a test can also
/// persist it: the view's own model is loaded from storage.
fn local_row(env: &mut TestEnv, title: &str, path: &str) -> Instance {
    let mut inst = Instance::new(title, path);
    inst.source_profile = "test".to_string();
    inst.tool = "claude".into();
    inst.runtime = crate::session::View::Structured;
    inst.status = Status::Idle;
    env.view.add_instance(inst.clone());
    inst
}

pub(super) fn daemon_snapshot(view: &HomeView, id: &str, status: &str) -> SessionFeedResult {
    let mut sessions = vec![daemon_row(
        view.get_instance(id).expect("fixture target"),
        status,
    )];
    sessions.extend(
        view.instances()
            .filter(|instance| instance.id != id)
            .map(crate::server::api::sessions::session_response_from_instance),
    );
    SessionFeedResult::Snapshot(Arc::new(fixture_snapshot(
        sessions,
        "test",
        "test",
        view.session_feed.next_revision_for_test(),
    )))
}

pub(super) fn archived_daemon_snapshot(view: &HomeView, id: &str) -> SessionFeedResult {
    let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(view, id, "Stopped") else {
        unreachable!()
    };
    Arc::make_mut(&mut snapshot).contents.sessions[0].archived_at =
        Some(crate::time::Timestamp::now().to_rfc3339());
    SessionFeedResult::Snapshot(snapshot)
}

/// Explicit membership snapshots, including peer-created and removed rows.
fn snapshot_of(sessions: Vec<crate::daemon::SessionResponse>) -> SessionFeedResult {
    SessionFeedResult::Snapshot(Arc::new(fixture_snapshot(sessions, "test", "test", 1)))
}

#[test]
#[serial]
fn session_dialogs_follow_their_original_identity_across_snapshots() {
    use crate::tui::home::bindings::{self, ActionId};
    for action in [
        ActionId::Rename,
        ActionId::SetWorktreeName,
        ActionId::RespondToPermission,
    ] {
        let permission = action == ActionId::RespondToPermission;
        for change in ["trash", "purge", "generation", "status"] {
            let mut env = create_test_env_with_sessions(2);
            for instance in env.view.cloned_instances() {
                env.view.mutate_instance(&instance.id, |row| {
                    row.runtime = crate::session::View::Terminal;
                    row.tool = "claude".into();
                    row.worktree_info = Some(crate::session::WorktreeInfo {
                        branch: "fixture".into(),
                        main_repo_path: "/tmp".into(),
                        managed_by_aoe: true,
                        created_at: crate::time::Timestamp::now(),
                        base_branch: None,
                    });
                });
            }
            env.view.cursor = 1;
            env.view.update_selected();
            let id = env.view.selected_session.clone().unwrap();
            env.view
                .session_feed
                .publish_for_test(daemon_snapshot(&env.view, &id, "Stopped"));
            env.view.apply_session_feed();
            env.view
                .handle_key(bindings::key_event(action, false).unwrap(), None);
            assert_eq!(env.view.permission_response_dialog.is_some(), permission);
            assert_eq!(
                env.view.rename_dialog.is_some() || env.view.worktree_name_dialog.is_some(),
                !permission,
            );

            let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Idle")
            else {
                unreachable!()
            };
            let next = Arc::make_mut(&mut snapshot);
            match change {
                "trash" => {
                    next.contents.sessions[0].trashed_at =
                        Some(crate::time::Timestamp::now().to_rfc3339());
                    next.contents.sessions[0].lifecycle_generation += 1;
                }
                "purge" => next.contents.sessions.retain(|row| row.id != id),
                "generation" => next.contents.sessions[0].lifecycle_generation += 1,
                "status" => {}
                _ => unreachable!(),
            }
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            env.view.enforce_trash_read_only();
            let retained = change == "status";
            assert_eq!(
                env.view.permission_response_dialog.is_some(),
                permission && retained,
                "action={action:?}, change={change}",
            );
            assert_eq!(
                env.view.rename_dialog.is_some() || env.view.worktree_name_dialog.is_some(),
                !permission && retained,
                "action={action:?}, change={change}",
            );
            if !retained {
                assert!(env.view.pending_permission_response.is_none());
                assert!(
                    env.view
                        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None)
                        .is_none(),
                    "a stale dialog submit must not activate the replacement selection",
                );
            }
        }
    }
}

#[test]
#[serial]
fn native_attachment_never_survives_a_cancelled_context() {
    use crate::daemon::{MutationReceipt, RuntimeCursor, TerminalTarget, TerminalTargetStatus};
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PanePresence};
    #[derive(Debug, Clone, Copy)]
    enum Change {
        None,
        Selection,
        View,
        TerminalMode,
        Profile,
        Overlay,
        Escape,
        Rejected,
    }
    for change in [
        Change::None,
        Change::Selection,
        Change::View,
        Change::TerminalMode,
        Change::Profile,
        Change::Overlay,
        Change::Escape,
        Change::Rejected,
    ] {
        let mut env = create_test_env_with_sessions(2);
        let id = env.view.instance_at(0).id.clone();
        let other = env.view.instance_at(1).id.clone();
        env.view.select_session_by_id(&id);
        let mut respond = env.view.session_feed.terminal_driver_for_test();
        let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Stopped")
        else {
            unreachable!()
        };
        let target = AuxiliaryTarget::Host { index: 0 };
        std::sync::Arc::make_mut(&mut snapshot).contents.sessions[0]
            .auxiliary
            .push(AuxiliaryObservation {
                target: target.clone(),
                pane: crate::session::PaneObservation {
                    state: PanePresence::Alive,
                    tmux_session: Some("daemon-owned-target".into()),
                    legacy_tool: None,
                },
            });
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        env.view
            .prepare_native_attachment(
                &id,
                crate::tui::home::panes::NativePane::Auxiliary(target),
                None,
                crate::tui::home::panes::PaneIntent::Attach,
            )
            .unwrap();
        assert_eq!(env.view.get_instance(&id).unwrap().status, Status::Stopped);
        match change {
            Change::None | Change::Rejected => {}
            Change::Selection => {
                env.view.select_session_by_id(&other);
                env.view.select_session_by_id(&id);
            }
            Change::View => {
                env.view.handle_key(key(KeyCode::Char('t')), None);
                env.view.handle_key(key(KeyCode::Char('t')), None);
            }
            Change::TerminalMode => {
                env.view.toggle_terminal_mode(&id);
                env.view.toggle_terminal_mode(&id);
            }
            Change::Profile => {
                let original = env.view.active_profile.clone();
                seed_profile("native-other", &[]);
                env.view
                    .switch_profile(Some("native-other".into()))
                    .unwrap();
                env.view.switch_profile(original).unwrap();
                env.view.select_session_by_id(&id);
            }
            Change::Overlay => {
                env.view.info_dialog = Some(InfoDialog::new("Notice", "Context changed"));
                assert!(env.view.take_native_attachment().is_none());
                env.view.info_dialog = None;
            }
            Change::Escape => {
                env.view
                    .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
            }
        }
        std::sync::Arc::make_mut(&mut snapshot).cursor.revision = 2;
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
        assert!(env.view.take_native_attachment().is_none());
        assert!(
            !env.view.session_feed.can_submit(&id),
            "cancelled UI intent freed an in-flight request: {change:?}"
        );
        respond(if matches!(change, Change::Rejected) {
            Err("readiness failed".into())
        } else {
            Ok(MutationReceipt {
                cursor: RuntimeCursor {
                    epoch: "test".into(),
                    revision: 2,
                },
                outcome: TerminalTarget {
                    tmux_session: "daemon-owned-target".into(),
                    status: TerminalTargetStatus::Exists,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                },
            })
        });
        env.view.apply_session_feed();
        assert_eq!(
            env.view.take_native_attachment().is_some(),
            matches!(change, Change::None),
            "{change:?}"
        );
        assert!(
            env.view.session_feed.can_submit(&id),
            "known completion frees the row after UX cancellation: {change:?}"
        );
        if matches!(change, Change::Rejected) {
            assert!(env.view.info_dialog.is_some());
        }
    }
}

#[test]
#[serial]
fn deferred_tool_preview_keeps_its_live_upgrade_and_cancellation_context() {
    use crate::daemon::{RuntimeCursor, SessionMutation, TerminalTarget, TerminalTargetStatus};
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PaneObservation, PanePresence};
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::panes::{NativePane, PaneIntent};
    use crate::tui::session_feed::SessionRequest;
    for change in ["none", "selection", "overlay"] {
        let mut env = create_test_env_with_sessions(2);
        let id = env.view.instance_at(0).id.clone();
        let other = env.view.instance_at(1).id.clone();
        env.view.select_session_by_id(&id);
        let mut respond = env.view.session_feed.engagement_native_driver_for_test();
        let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Stopped")
        else {
            unreachable!()
        };
        let target = AuxiliaryTarget::Tool {
            tool_name: "probe".into(),
        };
        Arc::make_mut(&mut snapshot).contents.sessions[0]
            .auxiliary
            .push(AuxiliaryObservation {
                target: target.clone(),
                pane: PaneObservation {
                    state: PanePresence::Absent,
                    ..Default::default()
                },
            });
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        env.view.view_mode = ViewMode::Tool("probe".into());
        env.view
            .session_feed
            .submit(id.clone(), SessionMutation::Access)
            .unwrap();
        env.view
            .prepare_native_attachment(
                &id,
                NativePane::Auxiliary(target.clone()),
                None,
                PaneIntent::Preview,
            )
            .unwrap();
        env.view
            .prepare_live_send_target(&id, LiveSendTarget::Tool("probe".into()), None)
            .unwrap();
        assert!(env.view.take_native_attachment().is_none());
        match change {
            "selection" => {
                env.view.select_session_by_id(&other);
                env.view.select_session_by_id(&id);
            }
            "overlay" => {
                env.view.info_dialog = Some(InfoDialog::new("Notice", "Context changed"));
                assert!(env.view.take_native_attachment().is_none());
                env.view.info_dialog = None;
            }
            _ => {}
        }
        let cursor = |revision| RuntimeCursor {
            epoch: "test".into(),
            revision,
        };
        assert!(matches!(
            respond(Ok(cursor(2)), None),
            Some(SessionRequest::Mutation(SessionMutation::Access))
        ));
        env.view.apply_session_feed();
        assert!(env.view.take_native_attachment().is_none());
        Arc::make_mut(&mut snapshot).cursor.revision = 2;
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        let prepared_target = || TerminalTarget {
            tmux_session: "canonical-tool".into(),
            status: TerminalTargetStatus::Created,
            agent_process_confirmed: false,
            agent_pane_id: None,
            agent_pane_identity: None,
            input_pane: None,
            lifecycle_generation: 0,
            profile: "test".into(),
        };
        let request = respond(Ok(cursor(3)), Some(prepared_target()));
        if change != "none" {
            assert!(
                request.is_none(),
                "{change}: cancelled context must not send ensure"
            );
            assert!(env.view.take_native_attachment().is_none());
            assert!(env.view.live_send.is_none());
            assert!(env.view.session_feed.can_submit(&id));
            continue;
        }
        assert!(matches!(
            request,
            Some(SessionRequest::EnsureAuxiliary { .. })
        ));
        env.view.apply_session_feed();
        assert!(env.view.take_native_attachment().is_none());
        let committed = Arc::make_mut(&mut snapshot);
        committed.cursor.revision = 3;
        committed.contents.sessions[0].auxiliary = vec![AuxiliaryObservation {
            target,
            pane: PaneObservation {
                state: PanePresence::Alive,
                tmux_session: Some("canonical-tool".into()),
                legacy_tool: None,
            },
        }];
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
        let ready = env
            .view
            .take_native_attachment()
            .expect("same deferred preview must complete upgraded intent");
        assert!(
            matches!(&ready.intent, PaneIntent::LiveSend(LiveSendTarget::Tool(tool)) if tool == "probe")
        );
        assert_eq!(ready.tmux_name, "canonical-tool");
        assert!(ready.lease.is_valid());
        assert!(
            respond(Ok(cursor(3)), Some(prepared_target())).is_none(),
            "only one ensure is sent"
        );
    }
}

#[test]
#[serial]
fn auxiliary_receipt_never_outlives_its_row_generation_or_profile() {
    use crate::daemon::{MutationReceipt, RuntimeCursor, TerminalTarget, TerminalTargetStatus};
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PaneObservation, PanePresence};
    for (receipt_profile, snapshot_generation) in [("test", 1), ("other", 0)] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        env.view.select_session_by_id(&id);
        let mut respond = env.view.session_feed.terminal_driver_for_test();
        let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Stopped")
        else {
            unreachable!()
        };
        Arc::make_mut(&mut snapshot).contents.sessions[0]
            .auxiliary
            .push(AuxiliaryObservation {
                target: AuxiliaryTarget::Host { index: 0 },
                pane: PaneObservation {
                    state: PanePresence::Alive,
                    tmux_session: Some("same-name".into()),
                    legacy_tool: None,
                },
            });
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        env.view
            .prepare_native_attachment(
                &id,
                crate::tui::home::panes::NativePane::Auxiliary(AuxiliaryTarget::Host { index: 0 }),
                None,
                crate::tui::home::panes::PaneIntent::Attach,
            )
            .unwrap();
        respond(Ok(MutationReceipt {
            cursor: RuntimeCursor {
                epoch: "test".into(),
                revision: 2,
            },
            outcome: TerminalTarget {
                tmux_session: "same-name".into(),
                status: TerminalTargetStatus::Exists,
                agent_process_confirmed: false,
                agent_pane_id: None,
                agent_pane_identity: None,
                input_pane: None,
                lifecycle_generation: 0,
                profile: receipt_profile.into(),
            },
        }));
        let committed = Arc::make_mut(&mut snapshot);
        committed.cursor.revision = 2;
        committed.contents.sessions[0].lifecycle_generation = snapshot_generation;
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
        assert!(env.view.take_native_attachment().is_none());
        assert!(env.view.info_dialog.is_some());
        assert!(
            env.view.session_feed.can_submit(&id),
            "a confirmed receipt settles the mutation but must not attach a replacement row"
        );
    }
}

/// Off-profile rows stay out of this filtered view; missing local metadata must keep the cursor unapplied.
#[test]
#[serial]
fn a_snapshot_row_outside_the_local_view_is_not_adopted() {
    let mut env = create_test_env_empty();
    let local = local_row(&mut env, "local session", "/tmp/local");
    seed_profile("test", std::slice::from_ref(&local));
    let mut elsewhere = Instance::new("elsewhere", "/tmp/elsewhere");
    elsewhere.source_profile = "other-profile".into();
    seed_profile("other-profile", std::slice::from_ref(&elsewhere));
    let _driver = env.view.session_feed.command_driver_for_test();
    env.view.session_feed.publish_for_test(snapshot_of(vec![
        daemon_row(&local, "Running"),
        daemon_row(&elsewhere, "Running"),
    ]));
    env.view.apply_session_feed();
    assert_eq!(
        env.view.get_instance(&local.id).unwrap().status,
        Status::Running
    );
    assert!(env.view.get_instance(&elsewhere.id).is_none());
    assert!(env
        .view
        .session_feed
        .receipt_applied(&crate::daemon::RuntimeCursor {
            epoch: "test".into(),
            revision: 1
        }));

    let mut phantom = Instance::new("metadata unavailable", "/tmp/missing");
    phantom.source_profile = "test".into();
    // This complete daemon row has not reached the read-only local metadata mirror.
    let snapshot = fixture_snapshot(
        vec![
            daemon_row(&local, "Stopped"),
            daemon_row(&phantom, "Running"),
        ],
        "test",
        "test",
        2,
    );
    let cursor = snapshot.cursor.clone();
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(Arc::new(snapshot)));
    env.view.apply_session_feed();
    assert!(!env.view.session_feed.receipt_applied(&cursor));
    assert!(!env.view.session_feed.current_snapshot_applied());
    assert!(env.view.get_instance(&phantom.id).is_none());
    assert_eq!(
        env.view.get_instance(&local.id).unwrap().status,
        Status::Running,
        "a failed canonical apply cannot partially replace displayed rows"
    );
}

#[test]
#[serial]
fn disconnected_runtime_hides_session_content_until_a_fresh_snapshot() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |instance| {
        instance.title = "offline-sensitive-session".into();
    });
    env.view
        .session_feed
        .publish_for_test(daemon_snapshot(&env.view, &id, "Running"));
    env.view.apply_session_feed();
    assert!(render_home_to_string(&mut env.view, 120, 40).contains("offline-sensitive-session"));

    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Unavailable("disconnected".into()));
    env.view.apply_session_feed();
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        !screen.contains("offline-sensitive-session"),
        "stale session content remains visible: {screen}"
    );
    assert!(
        screen.contains("Reconnect"),
        "offline view must offer recovery: {screen}"
    );

    env.view
        .session_feed
        .publish_for_test(daemon_snapshot(&env.view, &id, "Stopped"));
    env.view.apply_session_feed();
    assert!(render_home_to_string(&mut env.view, 120, 40).contains("offline-sensitive-session"));
}

#[test]
#[serial]
fn active_profile_disappearance_requires_reselection() {
    use crate::tui::dialogs::test_render::{draw, find};
    for rename in [true, false] {
        let (_temp, _guard) = test_home();
        seed_profile("keep", &[]);
        seed_profile("work", &[]);
        crate::session::set_default_profile("keep").unwrap();
        let mut view = test_view(Some("work"));
        let new_session = key(KeyCode::Char('n'));
        view.handle_key(new_session, None);
        assert!(view.new_dialog.is_some());
        view.handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None,
        );

        let path = crate::session::get_profile_dir_path("work").unwrap();
        if rename {
            std::fs::rename(
                path,
                crate::session::get_profile_dir_path("renamed").unwrap(),
            )
            .unwrap();
        } else {
            std::fs::remove_dir_all(path).unwrap();
        }
        let snapshot = fixture_snapshot(Vec::new(), "keep", "test", 1);
        let cursor = snapshot.cursor.clone();
        view.session_feed
            .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(snapshot)));
        view.apply_session_feed();
        assert!(view.session_feed.receipt_applied(&cursor));

        view.handle_key(key(KeyCode::Enter), None);
        let screen = draw(120, 42, |frame, theme| {
            view.render(frame, frame.area(), theme, None)
        });
        find(&screen, "Profile Unavailable");
        let (col, row) = find(&screen, "[OK]");
        assert!(view.handle_dialog_click(col, row));
        assert!(view.info_dialog.is_none());
        assert!(view.new_dialog.is_some());
        view.handle_key(key(KeyCode::Esc), None);

        view.open_fork_from_selection();
        assert!(view.new_dialog.is_none());
        assert!(view.profile_picker_dialog.is_some());
        view.handle_key(key(KeyCode::Esc), None);

        view.suggestions_focused = true;
        view.start_suggestion(crate::tui::suggestions::Start {
            provider: "Issues".into(),
            source_ref: "#1".into(),
            reason: "Review requested".into(),
            source_text: None,
            path: None,
            extra_paths: Vec::new(),
            title: "Prepared suggestion".into(),
            initial_prompt: "Review this".into(),
            tool: None,
            preset: Default::default(),
            suggestion: None,
        });
        assert!(!view.suggestions_focused);
        assert!(view.new_dialog.is_none());
        assert!(view.profile_picker_dialog.is_some());
        view.handle_key(key(KeyCode::Esc), None);

        view.handle_key(new_session, None);
        assert!(view.new_dialog.is_none());
        assert!(view.profile_picker_dialog.is_some());

        view.handle_key(key(KeyCode::Down), None);
        view.handle_key(key(KeyCode::Enter), None);
        assert_eq!(view.active_profile_display(), Some("keep"));
        view.handle_key(new_session, None);
        assert!(view.new_dialog.is_some());
    }
}

#[test]
#[serial]
fn canonical_pin_reorder_keeps_cursor_on_selected_session() {
    let mut env = create_test_env_with_sessions(2);
    env.view.sort_order = crate::session::config::SortOrder::Name;
    for instance in env.view.instances.values_mut() {
        instance.status = Status::Stopped;
    }
    env.view.rebuild_flat_items();
    let ids: Vec<_> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let selected = ids.last().unwrap().clone();
    env.view.select_session_by_id(&selected);
    let old_cursor = env.view.cursor;
    let SessionFeedResult::Snapshot(mut snapshot) =
        daemon_snapshot(&env.view, &selected, "Stopped")
    else {
        unreachable!()
    };
    std::sync::Arc::make_mut(&mut snapshot).contents.sessions = ids
        .iter()
        .map(|id| {
            let mut row = daemon_row(env.view.get_instance(id).unwrap(), "Stopped");
            row.view = crate::session::View::Terminal;
            if id == &selected {
                row.pinned_at = Some("2026-09-13T00:00:00Z".into());
            }
            row
        })
        .collect();
    env.view.session_feed = SessionFeed::seeded_for_test(SessionFeedResult::Snapshot(snapshot));
    assert!(env.view.apply_session_feed());
    let selected_position = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { id, .. } if id == &selected))
        .unwrap();
    assert_ne!(
        selected_position, old_cursor,
        "fixture must reorder the selected row"
    );
    assert_eq!(
        env.view.cursor, selected_position,
        "highlight must follow the same session"
    );
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(selected.as_str())
    );
    assert!(env.view.get_instance(&selected).unwrap().is_pinned());
}

#[test]
#[serial]
fn canonical_status_changes_never_persist_from_the_tui() {
    for view in [
        crate::session::View::Terminal,
        crate::session::View::Structured,
    ] {
        let mut env = create_test_env_empty();
        let id = structured_row(&mut env, Status::Idle);
        env.view.mutate_instance(&id, |row| row.runtime = view);
        seed_profile("test", &env.view.cloned_instances());
        let mut observed = update(&env.view, &id, Status::Running);
        observed.view = view;
        env.view.apply_daemon_status_update(&observed);
        assert_eq!(
            env.view.get_instance(&id).map(|row| row.status),
            Some(Status::Running)
        );
        let rows = env.view.storages.get("test").unwrap().load().unwrap();
        let disk = rows
            .iter()
            .find(|row| row.id == id)
            .expect("disk row present");
        assert_eq!(
            disk.status,
            Status::Idle,
            "canonical {view:?} updates must not write from the TUI"
        );
    }
}

#[test]
#[serial]
fn daemon_update_clears_cached_approvals_when_a_row_is_sunk() {
    for label in ["archived", "trashed"] {
        let mut env = create_test_env_empty();
        let id = structured_row(&mut env, Status::Waiting);
        // Cache a pending approval the way the live-refresh path does.
        env.view
            .structured_pending_approvals
            .insert(id.clone(), pending_daemon_approvals());
        let now = crate::time::Timestamp::now();
        env.view.mutate_instance(&id, |inst| {
            if label == "archived" {
                inst.archived_at = Some(now);
            } else {
                inst.trashed_at = Some(now);
            }
        });

        env.view
            .apply_daemon_status_update(&update(&env.view, &id, Status::Idle));

        assert!(
            !env.view.structured_pending_approvals.contains_key(&id),
            "a {label} row must not keep cached approvals after the transition"
        );
    }
}

/// I5 freshness contract: a terminal row converges to the daemon snapshot
/// within one feed apply, including the Running->Stopped transition that used
/// to need the local 500ms poller. No tmux probe runs between publish and
/// apply; the feed alone must carry status, last_error, pane_dead_observed,
/// agent_pane, and auxiliary (status.rs feed-overwrite lines).
#[test]
#[serial]
fn terminal_status_converges_in_one_feed_apply_without_a_local_probe() {
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PaneObservation, PanePresence};
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let mut evidence = crate::session::OperationErrorEvidence::new(
        crate::session::ErrorEvidenceSource::TmuxObservation,
        crate::session::ErrorOperation::TerminalObservation,
    );
    evidence.runtime = crate::session::RuntimeEvidence::PaneExited { exit_code: None };
    // Seed the row stale the way a live Running terminal looks before the
    // daemon reports the stop.
    env.view.mutate_instance(&id, |instance| {
        instance.runtime = crate::session::View::Terminal;
        instance.status = Status::Running;
        instance.last_error.set("stale local probe error");
        instance.pane_dead_observed = false;
        instance.agent_pane = PaneObservation {
            state: PanePresence::Alive,
            ..PaneObservation::default()
        };
        instance.auxiliary = vec![AuxiliaryObservation {
            target: AuxiliaryTarget::Host { index: 0 },
            pane: PaneObservation {
                state: PanePresence::Alive,
                ..PaneObservation::default()
            },
        }];
    });
    // The daemon publishes the stop: Stopped + pane_dead_observed with both
    // pane seeds flipped to Dead.
    let SessionFeedResult::Snapshot(snapshot) = daemon_snapshot(&env.view, &id, "Stopped") else {
        unreachable!()
    };
    let snapshot = {
        let mut snapshot =
            std::sync::Arc::try_unwrap(snapshot).unwrap_or_else(|snapshot| (*snapshot).clone());
        let row = &mut snapshot.contents.sessions[0];
        row.view = crate::session::View::Terminal;
        row.pane_dead_observed = true;
        row.last_error = Some("agent process exited".into());
        row.last_error_evidence = Some(evidence);
        row.agent_pane = PaneObservation {
            state: PanePresence::Dead,
            ..PaneObservation::default()
        };
        row.auxiliary = vec![AuxiliaryObservation {
            target: AuxiliaryTarget::Host { index: 0 },
            pane: PaneObservation {
                state: PanePresence::Dead,
                ..PaneObservation::default()
            },
        }];
        std::sync::Arc::new(snapshot)
    };
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot));
    // No local tmux probe runs between publish and apply: one feed apply must
    // carry the whole transition.
    env.view.apply_session_feed();

    let instance = env.view.get_instance(&id).unwrap();
    assert_eq!(instance.status, Status::Stopped);
    assert_eq!(instance.last_error.as_deref(), Some("agent process exited"));
    assert_eq!(instance.last_error_evidence, Some(evidence));
    assert!(instance.pane_dead_observed);
    assert_eq!(instance.agent_pane.state, PanePresence::Dead);
    assert_eq!(
        instance.auxiliary_presence(&AuxiliaryTarget::Host { index: 0 }),
        PanePresence::Dead
    );
    // The Terminal row seed reads through auxiliary_presence_for_view, so it
    // must flip from spinner to ICON_STOPPED input on the same apply.
    env.view.view_mode = crate::tui::home::ViewMode::Terminal;
    let seed = {
        let instance = env.view.get_instance(&id).unwrap();
        env.view.auxiliary_presence_for_view(instance)
    };
    assert_eq!(seed, PanePresence::Dead);
}

/// Stop through the feed lands the daemon's Stopped row with a cleared
/// `last_error`, the same end state the local path used to write, and no
/// local status write happens on either side of the submit.
#[test]
#[serial]
fn daemon_stop_result_lands_stopped_without_a_local_write() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
        inst.last_error.set("stale local probe error");
    });

    let mut respond = env.view.session_feed.command_driver_for_test();
    let admitted = env
        .view
        .submit_daemon_stop(&id)
        .expect("stop submit returns its admission");
    assert!(admitted, "an available runtime admits the stop");
    // Admit-side: the mutation is queued, the row is untouched.
    assert_eq!(
        env.view.get_instance(&id).map(|inst| inst.status),
        Some(Status::Running)
    );
    assert_eq!(
        env.view
            .get_instance(&id)
            .and_then(|inst| inst.last_error.as_deref().map(str::to_owned)),
        Some("stale local probe error".to_string())
    );
    let submitted = respond(Ok(crate::daemon::RuntimeCursor {
        epoch: "test".into(),
        revision: 2,
    }));
    assert!(
        submitted.is_some_and(|(target, mutation)| target == id
            && matches!(mutation, crate::daemon::SessionMutation::Stop)),
        "stop must submit SessionMutation::Stop for the row"
    );
    assert!(
        env.view.info_dialog.is_none(),
        "an admitted stop shows no dialog"
    );

    // Outcome-side: the canonical snapshot, not a local write, flips the row.
    let mut stopped = daemon_row(env.view.get_instance(&id).unwrap(), "Stopped");
    stopped.last_error = None;
    env.view.apply_daemon_status_update(&stopped);
    let inst = env.view.get_instance(&id).expect("row still present");
    assert_eq!(inst.status, Status::Stopped);
    assert_eq!(inst.last_error.as_deref(), None);
}

/// A refused stop submit fails loudly with reconnect guidance and leaves the
/// row untouched: no local status write on failure, no replay.
#[test]
#[serial]
fn daemon_unreachable_stop_fails_without_a_local_write() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
        inst.last_error.set("stale local probe error");
    });

    // No command driver: the feed has no runtime, so the submit refuses.
    let admitted = env
        .view
        .submit_daemon_stop(&id)
        .expect("stop refusal still returns");
    assert!(!admitted, "a disconnected runtime refuses the stop");
    let dialog = env
        .view
        .info_dialog
        .as_ref()
        .expect("a refused stop surfaces a dialog");
    assert_eq!(dialog.title(), "Stop failed");
    assert!(
        dialog.message().contains("Reconnect the runtime"),
        "a refused stop points at reconnect, got: {}",
        dialog.message()
    );
    let inst = env.view.get_instance(&id).expect("row still present");
    assert_eq!(inst.status, Status::Running, "the row is unchanged");
    assert_eq!(
        inst.last_error.as_deref(),
        Some("stale local probe error"),
        "the stale error is unchanged"
    );
}

#[test]
#[serial]
fn restart_attachment_waits_for_its_receipt_and_lifecycle_generation() {
    use crate::daemon::{
        MutationReceipt, RestartOutcome, RuntimeCursor, TerminalTarget, TerminalTargetStatus,
    };
    use crate::session::{PaneObservation, PanePresence};

    for (reflected_status, presence, reflected_generation, target_name, receipt_profile, attach) in [
        (
            "Starting",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "test",
            true,
        ),
        (
            "Running",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "test",
            true,
        ),
        (
            "Unknown",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "test",
            true,
        ),
        (
            "Starting",
            PanePresence::Alive,
            6,
            Some("restarted-agent"),
            "test",
            false,
        ),
        (
            "Starting",
            PanePresence::Alive,
            5,
            Some("renamed-agent"),
            "test",
            false,
        ),
        ("Starting", PanePresence::Alive, 5, None, "test", false),
        (
            "Starting",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "other",
            false,
        ),
        (
            "Starting",
            PanePresence::Dead,
            5,
            Some("restarted-agent"),
            "test",
            false,
        ),
        (
            "Starting",
            PanePresence::Absent,
            5,
            Some("restarted-agent"),
            "test",
            false,
        ),
        (
            "Starting",
            PanePresence::Unknown,
            5,
            Some("restarted-agent"),
            "test",
            false,
        ),
        (
            "Stopped",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "test",
            false,
        ),
        (
            "Error",
            PanePresence::Alive,
            5,
            Some("restarted-agent"),
            "test",
            false,
        ),
    ] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        env.view.select_session_by_id(&id);
        let mut row = daemon_row(env.view.get_instance(&id).unwrap(), "Running");
        row.view = crate::session::View::Terminal;
        row.lifecycle_generation = 4;
        row.agent_pane = PaneObservation {
            state: PanePresence::Alive,
            tmux_session: Some("restarted-agent".into()),
            legacy_tool: None,
        };
        let SessionFeedResult::Snapshot(mut snapshot) = snapshot_of(vec![row]) else {
            unreachable!()
        };
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        let mut respond = env.view.session_feed.restart_driver_for_test();
        env.view.restart_then_attach(&id, None, false);

        // A pre-receipt frame cannot settle a restart.
        std::sync::Arc::make_mut(&mut snapshot).cursor.revision = 2;
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
        env.view.apply_session_feed();
        env.view.apply_restart_results();
        assert!(env.view.restart_in_flight.contains(&id));
        assert!(env.view.take_native_attachment().is_none());

        assert!(respond(Ok(MutationReceipt {
            cursor: RuntimeCursor {
                epoch: "test".into(),
                revision: 3
            },
            outcome: RestartOutcome {
                lifecycle_generation: 5,
                profile: receipt_profile.into(),
                target: Some(TerminalTarget {
                    tmux_session: "restarted-agent".into(),
                    status: TerminalTargetStatus::Restarted,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 5,
                    profile: receipt_profile.into(),
                }),
            },
        }))
        .is_some_and(|(target, _)| target == id));
        env.view.apply_session_feed();
        env.view.apply_restart_results();
        assert!(env.view.restart_in_flight.contains(&id));
        assert!(env.view.take_native_attachment().is_none());

        let committed = std::sync::Arc::make_mut(&mut snapshot);
        committed.cursor.revision = 3;
        committed.contents.sessions[0].lifecycle_generation = reflected_generation;
        committed.contents.sessions[0].status = reflected_status.into();
        committed.contents.sessions[0].agent_pane.state = presence;
        committed.contents.sessions[0].agent_pane.tmux_session = target_name.map(str::to_owned);
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
        env.view.apply_restart_results();
        assert!(!env.view.restart_in_flight.contains(&id));
        let attachment = env.view.take_native_attachment();
        if attach {
            let attachment = attachment.expect("committed restart is attachable");
            assert_eq!(attachment.id, id);
            assert_eq!(attachment.tmux_name, "restarted-agent");
        } else {
            assert!(
                attachment.is_none(),
                "invalid target attached: {reflected_status} {presence:?} {reflected_generation} {target_name:?} {receipt_profile}"
            );
        }
        assert!(env.view.take_native_attachment().is_none());
    }
}

#[test]
#[serial]
fn live_send_recovery_refuses_a_non_shell_replacement_in_the_same_pane() {
    check_recovery_handoff(Some("sleep 30"));
}

#[test]
#[serial]
fn live_send_recovery_refuses_a_new_generation_after_settlement() {
    check_recovery_handoff(None);
}

fn check_recovery_handoff(replacement: Option<&str>) {
    use crate::daemon::{RuntimeCursor, TerminalTarget, TerminalTargetStatus};
    use crate::session::{PaneObservation, PanePresence};
    use crate::tmux::test_helpers::{
        only_pane_id, require_tmux, settle_server, wait_for_pane_command, wait_for_pane_shell,
        TmuxTestSession,
    };
    use crate::tui::home::live_send::LiveSendTarget;

    let replace_generation = replacement.is_none();
    require_tmux!();
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    let session = TmuxTestSession::new("aoe_recovery_receipt");
    let name = session.name();
    let mut launch = ["new-session", "-d", "-s", name, "cat"]
        .map(String::from)
        .to_vec();
    crate::tmux::utils::append_pane_base_index_args(&mut launch, name);
    settle_server();
    assert!(crate::tmux::tmux_command()
        .args(launch)
        .status()
        .unwrap()
        .success());
    let pane = only_pane_id(name);
    wait_for_pane_command(&pane, "cat");
    let identity = crate::tmux::test_helpers::observe_test_agent(name, &pane);

    let mut row = daemon_row(env.view.get_instance(&id).unwrap(), "Error");
    row.view = crate::session::View::Terminal;
    row.lifecycle_generation = 4;
    row.agent_pane = PaneObservation {
        state: PanePresence::Alive,
        tmux_session: Some(name.into()),
        legacy_tool: None,
    };
    let SessionFeedResult::Snapshot(mut snapshot) = snapshot_of(vec![row]) else {
        unreachable!()
    };
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
    env.view.apply_session_feed();
    let mut respond = env.view.session_feed.engagement_native_driver_for_test();
    env.view
        .prepare_live_send_target(&id, LiveSendTarget::Agent, None)
        .unwrap();
    assert!(matches!(
        respond(
            Ok(RuntimeCursor {
                epoch: "test".into(),
                revision: 2,
            }),
            Some(TerminalTarget {
                tmux_session: name.into(),
                status: TerminalTargetStatus::Alive,
                agent_process_confirmed: true,
                agent_pane_id: Some(pane.clone()),
                agent_pane_identity: Some(identity),
                input_pane: None,
                lifecycle_generation: 4,
                profile: "test".into(),
            }),
        ),
        Some(crate::tui::session_feed::SessionRequest::EnsureAgent { .. })
    ));

    if let Some(replacement) = replacement {
        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, replacement])
            .status()
            .unwrap()
            .success());
        if replacement == "sh" {
            wait_for_pane_shell(&pane);
        } else {
            wait_for_pane_command(&pane, "sleep");
        }
        assert_eq!(only_pane_id(name), pane);
    }
    std::sync::Arc::make_mut(&mut snapshot).cursor.revision = 2;
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
    env.view.apply_session_feed();
    assert!(env.view.take_native_attachment().is_none());
    assert!(
        env.view.info_dialog.is_none(),
        "the pane check runs off-thread"
    );
    if replace_generation {
        // Change the generation after the probe has been scheduled, while the
        // physical pane still passes it.
        let next = std::sync::Arc::make_mut(&mut snapshot);
        next.cursor.revision += 1;
        next.contents.sessions[0].lifecycle_generation += 1;
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        assert!(env.view.take_native_attachment().is_none());
        if env.view.info_dialog.is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "recovery did not settle"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.message()),
        Some(if replace_generation {
            "The prepared agent changed before input could be delivered."
        } else {
            "Could not confirm the agent is still running in the prepared pane."
        })
    );
}

/// A complete runtime row, with deliberate canonical changes for the scenario.
fn canonical_row(
    instance: &Instance,
    overrides: serde_json::Value,
) -> crate::daemon::SessionResponse {
    let mut value = serde_json::to_value(
        crate::server::api::sessions::session_response_from_instance(instance),
    )
    .unwrap();
    let object = value.as_object_mut().expect("an object row");
    for (key, item) in overrides.as_object().expect("object overrides") {
        object.insert(key.clone(), item.clone());
    }
    serde_json::from_value(value).expect("a canonical row")
}

fn publish_canonical_snapshot(
    env: &mut TestEnv,
    rows: Vec<crate::daemon::SessionResponse>,
    ordering: Vec<String>,
    revision: u64,
) {
    let mut snapshot = fixture_snapshot(rows, "test", "test", revision);
    snapshot.contents.workspace_ordering = ordering;
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(Arc::new(snapshot)));
    env.view.apply_session_feed();
}

#[test]
#[serial]
fn canonical_trash_disarms_live_input_without_revoking_peer_authority() {
    for trashed in [false, true] {
        let mut env = create_test_env_empty();
        let mut row = local_row(&mut env, "live", "/tmp/live");
        let id = row.id.clone();
        seed_profile("test", std::slice::from_ref(&row));
        let _native_driver = env.view.session_feed.terminal_driver_for_test();
        publish_canonical_snapshot(
            &mut env,
            vec![canonical_row(&row, serde_json::json!({}))],
            vec![],
            1,
        );
        let native_lease = env.view.session_feed.native_lease_for_test();
        env.view.select_session_by_id(&id);
        let tmux_name = crate::tmux::Session::resolve_name(&id, "live");
        env.view.live_send = Some(live_send_state(&id, "live", &tmux_name));
        env.view.pending_paste = Some("queued paste".into());
        env.view.preview_capture_target = Some(tmux_name);
        env.view.trashed_section_collapsed = false;
        if trashed {
            row.trash();
        }
        let mut peer = Instance::new("peer", "/tmp/peer");
        peer.source_profile = "test".into();
        seed_profile("test", &[row.clone(), peer.clone()]);
        publish_canonical_snapshot(
            &mut env,
            vec![
                canonical_row(&row, serde_json::json!({})),
                canonical_row(&peer, serde_json::json!({})),
            ],
            vec![],
            2,
        );

        assert!(native_lease.is_valid(), "peer authority stays available");
        assert_eq!(env.view.live_send.is_some(), !trashed);
        if trashed {
            assert!(env.view.preview_capture_target.is_none());
            assert!(env.view.take_native_attachment().is_none());
        } else {
            assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
            assert_eq!(env.view.pending_paste.as_deref(), Some("queued paste"));
        }
    }
}

#[test]
#[serial]
fn canonical_revision_reloads_renames_moves_and_view_changes() {
    let mut env = create_test_env_empty();
    let instance = local_row(&mut env, "alpha", "/tmp/repo");
    let id = instance.id.clone();
    seed_profile("test", &env.view.cloned_instances());
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    publish_canonical_snapshot(
        &mut env,
        vec![canonical_row(&instance, serde_json::json!({}))],
        vec![],
        1,
    );
    env.view.select_session_by_id(&id);
    let tmux_name = crate::tmux::Session::resolve_name(&id, &instance.title);
    env.view.live_send = Some(live_send_state(&id, &instance.title, &tmux_name));
    env.view.pending_paste = Some("rename draft".into());

    let mut renamed = instance.clone();
    renamed.title = "renamed".into();
    renamed.group_path = "moved/group".into();
    renamed.tool = "codex".into();
    renamed.runtime = crate::session::View::Terminal;
    renamed.base_branch_override = Some("upstream/main".into());
    renamed.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature".into(),
        main_repo_path: "/tmp/repo".into(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: Some("main".into()),
    });
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            *rows = vec![renamed.clone()];
            Ok(())
        })
        .expect("publish the canonical row on disk");

    let row = canonical_row(&renamed, serde_json::json!({}));
    publish_canonical_snapshot(&mut env, vec![row], vec![], 2);

    let applied = env.view.get_instance(&id).expect("row survives");
    assert_eq!(applied.title, "renamed");
    assert_eq!(applied.group_path, "moved/group");
    assert_eq!(applied.tool, "codex");
    assert!(applied.runtime.is_terminal(), "view change is absorbed");
    assert_eq!(
        applied.base_branch_override.as_deref(),
        Some("upstream/main")
    );
    assert_eq!(
        applied
            .worktree_info
            .as_ref()
            .map(|worktree| worktree.branch.as_str()),
        Some("feature")
    );
    assert!(env.view.session_feed.native_interaction_available());
    assert!(
        env.view.live_send.is_none(),
        "canonical rename revokes the stale live target"
    );
    assert!(!env.view.is_live_send_capturing());
    assert!(env.view.info_dialog.is_some());
    assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
    assert_eq!(env.view.pending_paste.as_deref(), Some("rename draft"));
}

#[test]
#[serial]
fn order_only_snapshot_reorders_the_list_without_local_order_or_profile_data() {
    use crate::session::config::{GroupByMode, SortOrder};

    let mut env = create_test_env_empty();
    let a = local_row(&mut env, "alpha", "/tmp/repo-a");
    let b = local_row(&mut env, "beta", "/tmp/repo-b");
    seed_profile("test", &env.view.cloned_instances());
    let rows = vec![
        canonical_row(&a, serde_json::json!({"sort_index": 0})),
        canonical_row(&b, serde_json::json!({"sort_index": 1})),
    ];
    let mut snapshot = fixture_snapshot(rows, "test", "test", 1);
    snapshot.contents.sidebar_view.group_by = GroupByMode::Project;
    snapshot.contents.sidebar_view.sort = SortOrder::Custom;
    snapshot.contents.repository_order = vec![a.repo_path().to_owned(), b.repo_path().to_owned()];
    snapshot.contents.placed_workspaces = vec![a.workspace_id(), b.workspace_id()];
    snapshot.contents.workspace_ordering = snapshot.contents.placed_workspaces.clone();
    let publish = |view: &mut HomeView, snapshot| {
        view.session_feed
            .publish_for_test(SessionFeedResult::Snapshot(Arc::new(snapshot)));
        view.apply_session_feed();
        view.flat_items
            .iter()
            .filter_map(|item| match item {
                Item::Session { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        publish(&mut env.view, snapshot.clone()),
        [a.id.clone(), b.id.clone()]
    );

    let order_path = crate::session::get_app_dir()
        .unwrap()
        .join("workspace-ordering.json");
    let store = Storage::open_unwatched("test").unwrap();
    for path in [order_path.as_path(), store.sessions_path()] {
        std::fs::write(path, b"{ invalid json ]").unwrap();
    }

    snapshot.cursor.revision = 2;
    snapshot.contents.workspace_ordering.reverse();
    snapshot.contents.placed_workspaces.reverse();
    snapshot.contents.repository_order.reverse();
    snapshot.contents.sessions[0].sort_index = Some(1);
    snapshot.contents.sessions[1].sort_index = Some(0);
    assert_eq!(publish(&mut env.view, snapshot), [b.id, a.id]);
}

#[test]
#[serial]
fn failed_snapshot_reload_retries_without_publication() {
    use crate::daemon::{RuntimeCursor, SessionMutation};
    for change in ["rename", "add", "remove"] {
        let mut env = create_test_env_empty();
        let instance = local_row(&mut env, "alpha", "/tmp/repo");
        seed_profile("test", &env.view.cloned_instances());
        let mut respond = env.view.session_feed.command_driver_for_test();
        publish_canonical_snapshot(
            &mut env,
            vec![canonical_row(&instance, serde_json::json!({}))],
            vec![],
            1,
        );
        env.view
            .session_feed
            .submit(instance.id.clone(), SessionMutation::Stop)
            .unwrap();
        assert!(respond(Ok(RuntimeCursor {
            epoch: "test".into(),
            revision: 2
        }))
        .is_some());
        let mut durable = instance.clone();
        if change == "rename" {
            durable.title = "renamed".into();
        }
        let mut durable_rows = vec![durable.clone()];
        if change == "add" {
            let mut peer = Instance::new("peer", "/tmp/peer");
            peer.source_profile = "test".into();
            peer.runtime = crate::session::View::Structured;
            durable_rows.push(peer);
        }
        if change == "remove" {
            durable_rows.clear();
        }
        let storage = Storage::new_unwatched("test").unwrap();
        // Keep a stale local copy of the deleted row. Retrying must not bring it back.
        if change != "remove" {
            storage
                .update(|rows, _| {
                    *rows = durable_rows.clone();
                    Ok(())
                })
                .unwrap();
        }
        let sessions_path = storage.sessions_path().to_path_buf();
        let valid = std::fs::read(&sessions_path).unwrap();
        std::fs::write(&sessions_path, b"{ invalid json ]").unwrap();
        publish_canonical_snapshot(
            &mut env,
            durable_rows
                .iter()
                .map(|row| canonical_row(row, serde_json::json!({})))
                .collect(),
            vec![],
            2,
        );
        assert_eq!(env.view.session_feed.next_revision_for_test(), 2);
        assert!(!env.view.session_feed.can_submit(&instance.id));
        assert!(env.view.reload_failure_state.has_any_failure());
        env.view.try_present_reload_failure_dialog();
        assert_eq!(
            env.view.info_dialog.as_ref().map(InfoDialog::title),
            Some("Reload Failed")
        );
        env.view.info_dialog = None;
        assert!(
            !env.view.apply_session_feed(),
            "backoff does not read disk or reopen the error"
        );
        assert!(env.view.info_dialog.is_none());
        std::fs::write(&sessions_path, valid).unwrap();
        env.view.session_feed_reload_retry_at = Some(std::time::Instant::now());
        assert!(env.view.apply_session_feed());
        assert_eq!(env.view.instances.len(), durable_rows.len());
        for row in &durable_rows {
            assert_eq!(env.view.get_instance(&row.id).unwrap().title, row.title);
        }
        if change == "remove" {
            assert!(env.view.get_instance(&instance.id).is_none());
        }
        assert_eq!(env.view.session_feed.next_revision_for_test(), 3);
        assert!(env.view.session_feed.can_submit(&instance.id));
        assert!(
            !env.view.apply_session_feed(),
            "successful replay is acknowledged once"
        );
        assert!(
            respond(Ok(RuntimeCursor {
                epoch: "test".into(),
                revision: 3
            }))
            .is_none(),
            "retry sends no mutation"
        );
    }
}

#[test]
#[serial]
fn legacy_stop_confirmation_retains_the_original_exact_row_and_pane() {
    use crate::session::{
        AuxiliaryObservation, AuxiliaryTarget, LegacyToolIdentity, PaneObservation, PanePresence,
    };
    let mut env = create_test_env_empty();
    env.view.tool_configs.insert(
        "probe".into(),
        crate::session::config::ToolSessionConfig {
            command: "sleep 600".into(),
            ..Default::default()
        },
    );
    let instance = local_row(&mut env, "Row", "/tmp/repo");
    let id = instance.id.clone();
    seed_profile("test", &env.view.cloned_instances());
    let target = AuxiliaryTarget::Tool {
        tool_name: "probe".into(),
    };
    let pane = PaneObservation {
        state: PanePresence::Unknown,
        tmux_session: Some("captured-tool".into()),
        legacy_tool: Some(observed_legacy_tool(LegacyToolIdentity {
            session_id: "$42".into(),
            pane_id: "%42".into(),
            pane_pid: Some(4242),
        })),
    };
    let row = canonical_row(
        &instance,
        serde_json::json!({"auxiliary":[AuxiliaryObservation { target:target.clone(),pane:pane.clone() }],"lifecycle_generation":7}),
    );
    let mut respond = env.view.session_feed.command_driver_for_test();
    publish_canonical_snapshot(&mut env, vec![row], vec![], 1);
    env.view.select_session_by_id(&id);
    env.view.view_mode = ViewMode::Tool("probe".into());
    env.view.stop_selected();
    let captured = env.view.pending_stop_auxiliary.as_ref().unwrap().1.clone();
    assert_eq!(
        captured.adoption.as_ref().unwrap().identity,
        pane.legacy_tool.as_ref().unwrap().identity
    );
    assert_eq!(
        captured.adoption.as_ref().unwrap().server,
        pane.legacy_tool.as_ref().unwrap().server
    );
    assert_eq!(captured.adoption.as_ref().unwrap().profile, "test");
    assert_eq!(captured.adoption.as_ref().unwrap().lifecycle_generation, 7);
    let replacement = PaneObservation {
        state: PanePresence::Unknown,
        tmux_session: Some("replacement-tool".into()),
        legacy_tool: Some(observed_legacy_tool(LegacyToolIdentity {
            session_id: "$43".into(),
            pane_id: "%43".into(),
            pane_pid: Some(4343),
        })),
    };
    let row = canonical_row(
        &instance,
        serde_json::json!({"auxiliary":[AuxiliaryObservation { target, pane:replacement }],"lifecycle_generation":7}),
    );
    publish_canonical_snapshot(&mut env, vec![row], vec![], 2);
    env.view.dispatch_confirm_submit("stop_auxiliary");
    let (sent_id, mutation) = respond(Err("captured identity changed".into())).unwrap();
    assert_eq!(sent_id, id);
    let crate::daemon::SessionMutation::StopAuxiliary(sent) = mutation else {
        panic!("wrong mutation")
    };
    assert_eq!(sent.adoption, captured.adoption);
}

#[test]
#[serial]
fn legacy_attach_live_send_and_send_require_confirmation_and_keep_its_capture() {
    use crate::session::{
        AuxiliaryObservation, AuxiliaryTarget, LegacyToolIdentity, PaneObservation, PanePresence,
    };
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::panes::{NativePane, PaneIntent};
    for intent in 0..3 {
        for cancel in [false, true] {
            let mut env = create_test_env_empty();
            let instance = local_row(&mut env, "Row", "/tmp/repo");
            let id = instance.id.clone();
            seed_profile("test", &env.view.cloned_instances());
            let target = AuxiliaryTarget::Tool {
                tool_name: "probe".into(),
            };
            let pane = PaneObservation {
                state: PanePresence::Unknown,
                tmux_session: Some("captured-tool".into()),
                legacy_tool: Some(observed_legacy_tool(LegacyToolIdentity {
                    session_id: "$42".into(),
                    pane_id: "%42".into(),
                    pane_pid: Some(4242),
                })),
            };
            let expected = crate::session::LegacyToolAdoption {
                tmux_session: "captured-tool".into(),
                identity: pane.legacy_tool.as_ref().unwrap().identity.clone(),
                server: pane.legacy_tool.as_ref().unwrap().server.clone(),
                profile: "test".into(),
                lifecycle_generation: 7,
            };
            let row = canonical_row(
                &instance,
                serde_json::json!({"auxiliary":[AuxiliaryObservation { target:target.clone(),pane:pane.clone() }],"lifecycle_generation":7}),
            );
            let mut respond = env.view.session_feed.legacy_tool_driver_for_test();
            publish_canonical_snapshot(&mut env, vec![row], vec![], 1);
            env.view.select_session_by_id(&id);
            env.view.view_mode = ViewMode::Tool("probe".into());
            let continuation = match intent {
                0 => PaneIntent::Attach,
                1 => PaneIntent::LiveSend(LiveSendTarget::Tool("probe".into())),
                _ => PaneIntent::Send {
                    message: "must wait for confirmation".into(),
                    target: LiveSendTarget::Tool("probe".into()),
                },
            };
            env.view
                .prepare_native_attachment(
                    &id,
                    NativePane::Auxiliary(target.clone()),
                    None,
                    continuation,
                )
                .unwrap();
            assert!(env.view.confirm_dialog.is_some());
            assert!(env.view.pending_native_attachment.is_none());
            assert!(env.view.session_feed.can_submit(&id));
            if cancel {
                env.view
                    .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
                assert!(env.view.pending_legacy_tool_preparation.is_none());
                assert!(env.view.pending_native_attachment.is_none());
                assert!(env.view.session_feed.can_submit(&id));
                continue;
            }
            let replacement = PaneObservation {
                state: PanePresence::Unknown,
                tmux_session: Some("replacement-tool".into()),
                legacy_tool: Some(observed_legacy_tool(LegacyToolIdentity {
                    session_id: "$43".into(),
                    pane_id: "%43".into(),
                    pane_pid: Some(4343),
                })),
            };
            let row = canonical_row(
                &instance,
                serde_json::json!({"auxiliary":[AuxiliaryObservation { target,pane:replacement }],"lifecycle_generation":7}),
            );
            publish_canonical_snapshot(&mut env, vec![row], vec![], 2);
            env.view.confirm_dialog = None;
            env.view.dispatch_confirm_submit("adopt_legacy_tool");
            respond(&expected);
            env.view.apply_session_feed();
            assert!(env.view.take_native_attachment().is_none());
            assert!(env.view.live_send.is_none());
            assert!(
                env.view.info_dialog.is_some(),
                "stale identity rejection is visible"
            );
        }
    }
}

#[test]
#[serial]
fn cancelled_attach_live_send_and_send_settle_without_a_continuation_in_either_receipt_order() {
    use crate::daemon::{MutationReceipt, RuntimeCursor, TerminalTarget, TerminalTargetStatus};
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PaneObservation, PanePresence};
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::panes::{NativePane, PaneIntent};
    for intent in 0..3 {
        for receipt_first in [false, true] {
            let mut env = create_test_env_with_sessions(1);
            let id = env.view.instance_at(0).id.clone();
            env.view.select_session_by_id(&id);
            let mut respond = env.view.session_feed.terminal_driver_for_test();
            let SessionFeedResult::Snapshot(mut snapshot) =
                daemon_snapshot(&env.view, &id, "Stopped")
            else {
                unreachable!()
            };
            let target = AuxiliaryTarget::Host { index: 0 };
            std::sync::Arc::make_mut(&mut snapshot).contents.sessions[0].auxiliary =
                vec![AuxiliaryObservation {
                    target: target.clone(),
                    pane: PaneObservation {
                        state: PanePresence::Alive,
                        tmux_session: Some("owned-pane".into()),
                        legacy_tool: None,
                    },
                }];
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot.clone()));
            env.view.apply_session_feed();
            let continuation = match intent {
                0 => PaneIntent::Attach,
                1 => PaneIntent::LiveSend(LiveSendTarget::Terminal),
                _ => PaneIntent::Send {
                    message: "must not be sent".into(),
                    target: LiveSendTarget::Terminal,
                },
            };
            env.view
                .prepare_native_attachment(&id, NativePane::Auxiliary(target), None, continuation)
                .unwrap();
            env.view
                .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
            let mut receipt = Some(MutationReceipt {
                cursor: RuntimeCursor {
                    epoch: "test".into(),
                    revision: 2,
                },
                outcome: TerminalTarget {
                    tmux_session: "owned-pane".into(),
                    status: TerminalTargetStatus::Exists,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                },
            });
            if receipt_first {
                respond(Ok(receipt.take().unwrap()));
            }
            std::sync::Arc::make_mut(&mut snapshot).cursor.revision = 2;
            if receipt_first {
                env.view.apply_session_feed();
                assert!(!env.view.session_feed.can_submit(&id));
            }
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            if !receipt_first {
                assert!(!env.view.session_feed.can_submit(&id));
                respond(Ok(receipt.take().unwrap()));
                env.view.apply_session_feed();
            }
            assert!(
                env.view.take_native_attachment().is_none(),
                "no attach/live/send callback: {intent}"
            );
            assert!(env.view.pending_native_attachment.is_none());
            assert!(env.view.live_send.is_none());
            assert!(env.view.session_feed.can_submit(&id));
            assert!(env.view.pending_indeterminate_queue.is_empty());
        }
    }
}

#[test]
#[serial]
fn recovery_only_stop_never_adopts_current_legacy_replacement() {
    use crate::session::{
        AuxiliaryObservation, AuxiliaryTarget, LegacyToolIdentity, PaneObservation, PanePresence,
    };
    for configuration in ["missing", "background", "blank"] {
        let mut env = create_test_env_empty();
        let instance = local_row(&mut env, "Row", "/tmp/repo");
        let id = instance.id.clone();
        seed_profile("test", &env.view.cloned_instances());
        env.view.tool_configs.clear();
        if configuration != "missing" {
            env.view.tool_configs.insert(
                "probe".into(),
                crate::session::config::ToolSessionConfig {
                    command: if configuration == "blank" {
                        " \t".into()
                    } else {
                        "sleep 600".into()
                    },
                    background: configuration == "background",
                    ..Default::default()
                },
            );
        }
        let target = AuxiliaryTarget::Tool {
            tool_name: "probe".into(),
        };
        let row = canonical_row(
            &instance,
            serde_json::json!({
                "auxiliary": [AuxiliaryObservation {
                    target: target.clone(),
                    pane: PaneObservation {
                        state: PanePresence::Unknown,
                        tmux_session: Some("current-legacy-replacement".into()),
                        legacy_tool: Some(observed_legacy_tool(LegacyToolIdentity {
                            session_id: "$42".into(), pane_id: "%42".into(), pane_pid: Some(4242),
                        })),
                    },
                }],
            }),
        );
        let mut respond = env.view.session_feed.command_driver_for_test();
        publish_canonical_snapshot(&mut env, vec![row], vec![], 1);
        env.view.select_session_by_id(&id);
        env.view
            .handle_key(KeyEvent::new(KeyCode::Char(';'), KeyModifiers::NONE), None);
        assert!(env.view.tool_picker_dialog.is_some());
        env.view
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
        assert_eq!(env.view.view_mode, ViewMode::Tool("probe".into()));
        assert!(
            env.view.confirm_dialog.is_none(),
            "selection must not ask to adopt replacement B"
        );
        assert!(env.view.pending_legacy_tool_preparation.is_none());
        assert!(env.view.pending_native_attachment.is_none());
        assert!(env.view.live_send.is_none());
        assert!(
            env.view.session_feed.can_submit(&id),
            "selection must not submit Ensure or Send"
        );
        env.view.stop_selected();
        assert!(env.view.confirm_dialog.is_some());
        let pending = &env.view.pending_stop_auxiliary.as_ref().unwrap().1;
        assert_eq!(pending.target, target);
        assert!(
            pending.adoption.is_none(),
            "{configuration}: original-debt Stop must not capture replacement B"
        );
        env.view.dispatch_confirm_submit("stop_auxiliary");
        let (_, mutation) = respond(Err("original debt retained".into())).unwrap();
        let crate::daemon::SessionMutation::StopAuxiliary(sent) = mutation else {
            panic!("wrong mutation")
        };
        assert_eq!(sent.target, target);
        assert!(sent.adoption.is_none());
    }
}

#[test]
#[serial]
fn disk_ahead_reload_keeps_complete_model_and_newer_frame_applies_without_waiting() {
    let mut env = create_test_env_empty();
    let kept = local_row(&mut env, "kept", "/tmp/kept");
    let removed = local_row(&mut env, "removed", "/tmp/removed");
    seed_profile("test", &env.view.cloned_instances());
    let _transport = env.view.session_feed.command_driver_for_test();
    publish_canonical_snapshot(
        &mut env,
        vec![
            canonical_row(&kept, serde_json::json!({})),
            canonical_row(&removed, serde_json::json!({})),
        ],
        vec![],
        1,
    );
    let before = serde_json::to_value(env.view.cloned_instances()).unwrap();
    env.view.info_dialog = Some(InfoDialog::new("Draft Help", "keep this modal"));
    env.view.pending_paste = Some("draft must survive".into());
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows.retain(|row| row.id != removed.id);
            Ok(())
        })
        .unwrap();
    env.view.reload_storage_only();
    assert_eq!(
        serde_json::to_value(env.view.cloned_instances()).unwrap(),
        before
    );
    assert_eq!(env.view.info_dialog.as_ref().unwrap().title(), "Draft Help");
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("draft must survive")
    );
    assert_eq!(
        env.view
            .session_feed
            .applied_snapshot()
            .unwrap()
            .cursor
            .revision,
        1
    );
    assert!(!env.view.try_present_reload_failure_dialog());
    assert!(env
        .view
        .session_feed_reload_retry_at
        .is_some_and(|deadline| deadline > std::time::Instant::now()));
    publish_canonical_snapshot(
        &mut env,
        vec![canonical_row(&kept, serde_json::json!({}))],
        vec![],
        2,
    );
    assert!(env.view.get_instance(&removed.id).is_none());
    assert_eq!(
        env.view
            .session_feed
            .applied_snapshot()
            .unwrap()
            .cursor
            .revision,
        2
    );
    assert_eq!(env.view.info_dialog.as_ref().unwrap().title(), "Draft Help");
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("draft must survive")
    );
    assert!(
        !env.view.apply_session_feed(),
        "complete cursor is acknowledged once"
    );
}

#[test]
#[serial]
fn recovery_retry_is_blank_and_cannot_retarget_or_fall_back_to_ordinary_actions() {
    use crate::tui::{app::Action, dialogs::ContextMenuAction};
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    let _driver = env.view.session_feed.request_driver_for_test();
    let mut row = daemon_row(env.view.get_instance(&id).unwrap(), "Error");
    row.recovery = Some(crate::session::SessionRecovery {
        reason: crate::session::SessionRecoveryReason::OperationFailed,
        diagnostic: "Provider rejected the operation.".into(),
        evidence: None,
        runtime: crate::session::RuntimeEvidence::AcpTransportReady,
        work_in_progress: false,
        uncertainty: None,
        guidance: "Compose explicit new input in the existing Agent.".into(),
        actions: crate::session::RecoveryActions {
            attach: true,
            retry_operation: true,
            restart_same: true,
            stop: true,
            fresh: true,
        },
        expected: "selection-a".into(),
        observe_expected: Some("observation-a".into()),
    });
    publish_canonical_snapshot(&mut env, vec![row.clone()], vec![], 1);
    env.view.pending_paste = Some("DO_NOT_REPLAY_OLD_INPUT".into());
    env.view
        .dispatch_context_menu_action(ContextMenuAction::RetryOperation);
    assert!(env.view.send_message_dialog.is_some());
    assert!(env.view.handle_key(key(KeyCode::Enter), None).is_none());
    env.view
        .dispatch_context_menu_action(ContextMenuAction::RetryOperation);
    for character in "explicit new input".chars() {
        env.view.handle_key(key(KeyCode::Char(character)), None);
    }
    let recovery = row.recovery.as_mut().unwrap();
    recovery.expected = "selection-b".into();
    recovery.observe_expected = Some("observation-b".into());
    publish_canonical_snapshot(&mut env, vec![row.clone()], vec![], 2);
    assert!(env.view.handle_key(key(KeyCode::Enter), None).is_none());
    assert!(
        env.view.send_message_dialog.is_none(),
        "stale selection closes the old Retry dialog"
    );
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("DO_NOT_REPLAY_OLD_INPUT")
    );
    env.view
        .dispatch_context_menu_action(ContextMenuAction::RetryOperation);
    assert!(matches!(
        env.view.handle_key(key(KeyCode::Enter), None),
        Some(Action::RetryOperation(intent))
            if intent.session_id == id
                && intent.text == "explicit new input"
                && intent.expected == "observation-b"
    ));
    env.view
        .dispatch_context_menu_action(ContextMenuAction::StopExisting);
    assert!(env.view.confirm_dialog.is_some());
    row.recovery.as_mut().unwrap().actions.stop = false;
    publish_canonical_snapshot(&mut env, vec![row.clone()], vec![], 3);
    assert!(env.view.handle_key(key(KeyCode::Char('y')), None).is_none());
    assert!(env.view.confirm_dialog.is_none());
    assert!(
        env.view.info_dialog.is_some(),
        "withdrawn Stop is refused after explicit confirmation"
    );
    env.view.handle_key(key(KeyCode::Esc), None);
    row.recovery = None;
    row.status = "Running".into();
    publish_canonical_snapshot(&mut env, vec![row], vec![], 4);
    assert_eq!(env.view.get_instance(&id).unwrap().status, Status::Running);
    env.view
        .dispatch_context_menu_action(ContextMenuAction::Recovery);
    assert!(env.view.restart_dialog.is_none() && env.view.no_agents_dialog.is_none());
    env.view
        .dispatch_context_menu_action(ContextMenuAction::StopExisting);
    assert!(
        env.view.confirm_dialog.is_none(),
        "missing recovery is not ordinary Stop"
    );
}

#[test]
#[serial]
fn stopped_recovery_keeps_confirmed_exit_diagnostic_visible() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    let _driver = env.view.session_feed.request_driver_for_test();
    let mut row = daemon_row(env.view.get_instance(&id).unwrap(), "Stopped");
    row.view = crate::session::View::Terminal;
    row.recovery = Some(crate::session::SessionRecovery {
        reason: crate::session::SessionRecoveryReason::RuntimeExited,
        diagnostic: "CONFIRMED_NATIVE_EXIT".into(),
        evidence: None,
        runtime: crate::session::RuntimeEvidence::PaneExited {
            exit_code: Some(17),
        },
        work_in_progress: false,
        uncertainty: None,
        guidance: "REVIEW_EXPLICIT_RECOVERY_CHOICES".into(),
        actions: crate::session::RecoveryActions::default(),
        expected: "exit-selection".into(),
        observe_expected: None,
    });
    publish_canonical_snapshot(&mut env, vec![row], vec![], 1);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert_eq!(env.view.get_instance(&id).unwrap().status, Status::Stopped);
    assert!(screen.contains("CONFIRMED_NATIVE_EXIT"), "{screen}");
    assert!(
        screen.contains("REVIEW_EXPLICIT_RECOVERY_CHOICES"),
        "{screen}"
    );
}

#[test]
#[serial]
fn rejected_native_preparation_refuses_attachment_without_resubmitting() {
    use crate::tui::home::panes::{NativePane, PaneIntent};
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    let mut respond = env.view.session_feed.request_driver_for_test();
    env.view
        .session_feed
        .publish_for_test(daemon_snapshot(&env.view, &id, "Stopped"));
    env.view.apply_session_feed();
    env.view
        .prepare_native_attachment(&id, NativePane::Agent, None, PaneIntent::Attach)
        .unwrap();
    assert_eq!(
        respond(Err(
            "Agent readiness is unconfirmed; runtime retained".into()
        ))
        .unwrap()
        .0,
        id,
    );
    env.view.apply_session_feed();
    env.view.apply_restart_results();
    assert!(env.view.take_native_attachment().is_none());
    assert!(env.view.pending_native_attachment.is_none());
    assert!(env.view.live_send.is_none());
    assert!(env.view.session_feed.can_submit(&id));
    assert!(env.view.pending_indeterminate_resolution.is_none());
    assert!(env.view.info_dialog.is_some());
    assert!(respond(Err("no automatic retry".into())).is_none());
}

#[tokio::test]
#[serial]
async fn snooze_shows_only_after_the_canonical_snapshot_follows_the_receipt() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    seed_profile("test", &env.view.cloned_instances());
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let epoch = env.view.session_feed.applied_epoch().unwrap().to_owned();
    let mut respond = env.view.session_feed.command_driver_for_test();

    env.view.snooze_session_for(&id, 30).unwrap();
    let (status, headers, value) = request_at_epoch_with_headers(
        &state,
        "PATCH",
        &format!("/api/sessions/{id}/snooze"),
        serde_json::json!({ "minutes": 30 }),
        &epoch,
    )
    .await;
    assert!(status.is_success(), "{status} {value}");
    let cursor = pickers_groups_sort::receipt_cursor(&headers);
    let (submitted, mutation) = respond(Ok(cursor.clone())).unwrap();
    assert_eq!(submitted, id);
    assert!(
        matches!(mutation, crate::daemon::SessionMutation::Snooze(body) if body.minutes == Some(30))
    );

    env.view.apply_session_feed();
    assert!(!env.view.get_instance(&id).unwrap().is_snoozed());
    assert!(!env.view.session_feed.can_submit(&id));

    apply_published(&mut env.view, &state).await;
    assert!(env.view.get_instance(&id).unwrap().is_snoozed());
    assert!(env.view.session_feed.can_submit(&id));
}

fn diff_admission_fixture() -> (TestEnv, String, tempfile::TempDir) {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let temporary = tempfile::tempdir().unwrap();
    let repository = git2::Repository::init(temporary.path()).unwrap();
    repository.set_head("refs/heads/main").unwrap();
    std::fs::write(temporary.path().join("draft.txt"), "base\n").unwrap();
    let mut index = repository.index().unwrap();
    index.add_path(std::path::Path::new("draft.txt")).unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repository.find_tree(tree_id).unwrap();
    let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
    let commit = repository
        .commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();
    repository
        .branch("review", &repository.find_commit(commit).unwrap(), false)
        .unwrap();
    std::fs::write(temporary.path().join("draft.txt"), "changed\n").unwrap();
    index.add_path(std::path::Path::new("draft.txt")).unwrap();
    let changed_tree = repository.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = repository.find_commit(commit).unwrap();
    repository
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            "main-only change",
            &changed_tree,
            &[&parent],
        )
        .unwrap();
    std::fs::write(
        temporary.path().join("draft.txt"),
        "unsaved comparison draft\n",
    )
    .unwrap();
    let rows = env
        .view
        .cloned_instances()
        .iter()
        .map(|row| canonical_row(row, serde_json::json!({})))
        .collect();
    publish_canonical_snapshot(&mut env, rows, vec![], 1);
    let mut diff = crate::tui::diff::DiffView::new_for_session(
        temporary.path().to_owned(),
        Some(id.clone()),
        "test".into(),
        Some("main".into()),
        None,
    );
    diff.land_scan(std::time::Duration::from_secs(10));
    diff.load_selected();
    diff.land_file(std::time::Duration::from_secs(10));
    assert!(
        env.view.diff_view.insert(diff).diff_cache[std::path::Path::new("draft.txt")]
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| line.old_line_num.is_some() && line.content.trim() == "changed")
    );
    (env, id, temporary)
}

#[cfg(unix)]
#[test]
#[serial]
fn an_uncached_selection_lands_through_render_and_poll() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    let timeout = Duration::from_secs(10);
    let retry = Duration::from_millis(1);
    let markdown = "# Landed heading\n";
    let (mut env, _id, repo) = diff_admission_fixture();
    let notes = repo.path().join("notes.md");
    std::fs::write(&notes, "# Title\n").unwrap();
    let diff = env.view.diff_view.as_mut().unwrap();
    diff.refresh_files();
    diff.land_scan(timeout);
    std::fs::remove_file(&notes).unwrap();
    nix::unistd::mkfifo(&notes, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let plain = repo.path().join("plain");
    std::fs::write(&plain, markdown).unwrap();

    let (shown, render_returned) = thread::scope(|scope| {
        let (render_done, wait_for_render) = mpsc::channel();
        let render_deadline = Instant::now() + timeout;
        let producer = scope.spawn(move || {
            // Release even if a synchronous read prevents render from returning.
            let render_returned = wait_for_render
                .recv_timeout(render_deadline.saturating_duration_since(Instant::now()))
                .is_ok();
            let deadline = Instant::now() + timeout;
            let writer = loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(nix::libc::O_NONBLOCK)
                    .open(&notes)
                {
                    Err(err)
                        if err.raw_os_error() == Some(nix::libc::ENXIO)
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(retry);
                    }
                    result => break result,
                }
            };
            // Replace the path before the FIFO reader can start its second (Markdown) read.
            std::fs::rename(&plain, &notes).unwrap();
            writer
                .expect("could not open FIFO writer")
                .write_all(markdown.as_bytes())
                .unwrap();
            render_returned
        });

        env.view
            .handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), None);
        let shown = render_home_to_string(&mut env.view, 120, 40);
        _ = render_done.send(());
        (shown, producer.join().unwrap())
    });
    assert!(
        render_returned,
        "render blocked until FIFO release:\n{shown}"
    );
    assert!(shown.contains("Loading diff..."), "{shown}");
    assert!(env.view.diff_view.as_ref().unwrap().loading.is_some());

    let deadline = Instant::now() + timeout;
    while !env.view.poll_diff() {
        assert!(Instant::now() < deadline, "the read never landed");
        thread::sleep(retry);
    }
    let diff = env.view.diff_view.as_ref().unwrap();
    let path = std::path::Path::new("notes.md");
    assert!(diff.diff_cache[path]
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .any(|line| line.new_line_num.is_some() && line.content == markdown));
    assert_eq!(diff.file_contents_cache[path].new_content, markdown);
    let shown = render_home_to_string(&mut env.view, 120, 40);
    assert!(shown.contains("Landed heading"), "{shown}");
    assert!(!shown.contains("# Landed heading"), "{shown}");
}

#[test]
#[serial]
fn trash_transition_discards_diff_and_delayed_base_save() {
    let (mut env, id, _repo) = diff_admission_fixture();
    let mut commands = env.view.session_feed.command_driver_for_test();
    env.view
        .diff_view
        .as_mut()
        .unwrap()
        .select_branch("review".into());
    env.view.mutate_instance(&id, |inst| {
        inst.trashed_at = Some(crate::time::Timestamp::now())
    });
    env.view.drain_pending_diff_override();
    assert!(commands(Err("unexpected diff save".into())).is_none());
    env.view.enforce_trash_read_only();
    assert!(env.view.diff_view.is_none());
}

#[test]
#[serial]
fn trash_transition_cancels_auxiliary_stop_confirmation_and_late_submit() {
    for late_submit in [false, true] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let snapshot = daemon_snapshot(&env.view, &id, "Stopped");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        let mut commands = env.view.session_feed.command_driver_for_test();
        env.view.select_session_by_id(&id);
        assert!(env.view.session_feed.can_submit(&id));
        env.view.pending_stop_auxiliary = Some((
            id.clone(),
            crate::daemon::StopAuxiliaryBody {
                target: crate::session::AuxiliaryTarget::Host { index: 0 },
                adoption: None,
            },
        ));
        env.view.confirm_dialog = Some(crate::tui::dialogs::ConfirmDialog::new(
            "Kill Terminal",
            "fixture",
            "stop_auxiliary",
        ));
        env.view.mutate_instance(&id, |inst| {
            inst.trashed_at = Some(crate::time::Timestamp::now())
        });
        if late_submit {
            env.view.dispatch_confirm_submit("stop_auxiliary");
        } else {
            env.view.enforce_trash_read_only();
            assert!(env.view.confirm_dialog.is_none());
        }
        assert!(env.view.pending_stop_auxiliary.is_none());
        assert!(commands(Err("unexpected stop".into())).is_none());
    }
}

#[test]
#[serial]
fn trash_confirmation_rejects_a_changed_original_target() {
    for change in ["trash", "generation", "purge", "selection", "epoch"] {
        for late_submit in [false, true] {
            let mut env = create_test_env_with_sessions(2);
            let id = env.view.selected_session.clone().unwrap();
            env.view
                .session_feed
                .publish_for_test(daemon_snapshot(&env.view, &id, "Stopped"));
            env.view.apply_session_feed();
            let mut requests = env.view.session_feed.request_driver_for_test();
            env.view
                .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), None);
            assert!(env.view.pending_trash_session.is_some());
            let SessionFeedResult::Snapshot(mut snapshot) =
                daemon_snapshot(&env.view, &id, "Stopped")
            else {
                unreachable!()
            };
            let next = Arc::make_mut(&mut snapshot);
            match change {
                "trash" => {
                    next.contents.sessions[0].trashed_at =
                        Some(crate::time::Timestamp::now().to_rfc3339());
                    next.contents.sessions[0].lifecycle_generation += 1;
                }
                "generation" => next.contents.sessions[0].lifecycle_generation += 1,
                "purge" => next.contents.sessions.retain(|row| row.id != id),
                "selection" => {}
                "epoch" => next.cursor.epoch = "replacement".into(),
                _ => unreachable!(),
            }
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            let other = env
                .view
                .instances()
                .find(|row| row.id != id)
                .unwrap()
                .id
                .clone();
            env.view.select_session_by_id(&other);
            if late_submit {
                env.view.dispatch_confirm_submit("trash_session");
            } else {
                env.view.enforce_trash_read_only();
                assert_eq!(
                    env.view.confirm_dialog.is_some(),
                    change == "selection",
                    "{change}"
                );
                if change == "selection" {
                    env.view.dispatch_confirm_submit("trash_session");
                }
            }
            assert!(env.view.pending_trash_session.is_none(), "{change}");
            let request = requests(Err("trash request observed".into()));
            if change == "selection" {
                assert!(
                    matches!(request, Some((target, crate::tui::session_feed::SessionRequest::Trash { .. })) if target == id)
                );
            } else {
                assert!(request.is_none(), "{change}");
            }
        }
    }
}

#[test]
#[serial]
fn diff_save_uses_its_own_receipt_and_surfaces_rejection_or_unknown_in_takeover() {
    use crate::tui::dialogs::test_render::{draw, find};
    for outcome in ["saved", "rejected", "unknown"] {
        let (mut env, id, _repo) = diff_admission_fixture();
        let mut respond = env.view.session_feed.command_driver_for_test();
        env.view
            .diff_view
            .as_mut()
            .unwrap()
            .select_branch("review".into());
        env.view.drain_pending_diff_override();
        assert!(env.view.diff_view.as_ref().unwrap().base_save.is_some());
        env.view.handle_key(key(KeyCode::Char('b')), None);
        assert!(env.view.diff_view.as_ref().unwrap().branch_select.is_some());
        if outcome == "unknown" {
            drop(respond);
            env.view.apply_session_feed();
        } else if outcome == "rejected" {
            let (_, mutation) = respond(Err("policy changed".into())).unwrap();
            assert!(matches!(
                mutation,
                crate::daemon::SessionMutation::DiffBase(_)
            ));
            env.view.apply_session_feed();
        } else {
            respond(Ok(crate::daemon::RuntimeCursor {
                epoch: "test".into(),
                revision: 2,
            }))
            .unwrap();
            env.view.apply_session_feed();
            assert!(
                env.view.diff_view.as_ref().unwrap().base_save.is_some(),
                "receipt alone is insufficient"
            );
            Storage::new_unwatched("test")
                .unwrap()
                .update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .base_branch_override = Some("review".into());
                    Ok(())
                })
                .unwrap();
            let row = canonical_row(
                env.view.get_instance(&id).unwrap(),
                serde_json::json!({"base_branch_override":"review"}),
            );
            publish_canonical_snapshot(&mut env, vec![row], vec![], 2);
        }
        let diff = env.view.diff_view.as_ref().unwrap();
        assert_eq!(diff.base_branch, "review");
        assert!(diff.base_save.is_none());
        assert_eq!(diff.base_unsaved, outcome != "saved");
        let buffer = draw(120, 40, |frame, theme| {
            env.view.render(frame, frame.area(), theme, None)
        });
        if outcome != "saved" {
            find(&buffer, "Diff Base Not Saved");
            if outcome == "unknown" {
                let (column, row) = find(&buffer, "[OK]");
                assert!(env.view.handle_dialog_click(column, row));
            } else {
                env.view.handle_key(key(KeyCode::Enter), None);
            }
            assert!(env
                .view
                .diff_view
                .as_ref()
                .unwrap()
                .warning_dialog
                .is_none());
            assert!(
                env.view.diff_view.as_ref().unwrap().branch_select.is_some(),
                "warning dismissal retains reopened picker"
            );
            assert_eq!(env.view.diff_view.as_ref().unwrap().base_branch, "review");
        }
        if outcome == "unknown" {
            assert!(env
                .view
                .pending_indeterminate_queue
                .iter()
                .any(|(target, _)| target == &id));
        }
    }
}

/// A Daemon of `app` whose tmux server is at `tmux_socket`.
async fn native_state_on(
    app: &std::path::Path,
    tmux_socket: Option<&std::path::Path>,
) -> Arc<AppState> {
    let mut state = Arc::try_unwrap(native_state(&["test"]).await)
        .ok()
        .expect("fixture has one strong state owner");
    state.runtime = crate::server::runtime::NativeRuntime::new(
        app.to_string_lossy().into_owned(),
        tmux_socket
            .and_then(std::path::Path::to_str)
            .map(str::to_owned),
        state.runtime.work.clone(),
    );
    Arc::new(state)
}

/// The Daemon and the TUI can have one app dir and different tmux servers, each with a shell of
/// the same name.
#[tokio::test]
#[serial]
async fn the_terminal_row_shows_a_shell_only_from_the_daemons_tmux_server() {
    use axum::{extract::Extension, routing::get};
    crate::tmux::test_helpers::require_tmux!();
    for same_tmux in [true, false] {
        let mut env = create_test_env_with_sessions(1);
        let app = crate::session::get_app_dir().unwrap();
        let app = app.canonicalize().unwrap();
        let shell = crate::tmux::home_terminal::open(0, None, false).unwrap();
        let shell = crate::tmux::test_helpers::TmuxTestSession::from_name(shell.tmux_session);
        let ours = crate::tmux::native_socket_locator().unwrap();
        let theirs = if same_tmux {
            ours
        } else {
            app.join("other.sock")
        };
        let state = native_state_on(&app, Some(&theirs)).await;
        let router = axum::Router::new()
            .route("/api/runtime/ws", get(crate::server::runtime::runtime_ws))
            .route(
                "/api/home-terminal",
                get(crate::server::api::list_home_terminals),
            )
            .layer(Extension(crate::server::principal::Principal::LocalPeer {
                uid: nix::unistd::geteuid().as_raw(),
            }))
            .with_state(state);
        let socket = app.join("daemon/api.sock");
        let server = crate::server::test_support::serve_owner_router_for_test(&socket, router);
        let server = server.await;
        let endpoint = crate::daemon::local_unix_endpoint(socket.clone(), None);
        let client = crate::acp::client::HttpClient::new(endpoint.clone()).unwrap();
        let row = client.home_terminal_page().await.unwrap().unwrap();
        assert_eq!(row.tmux_session.as_deref(), Some(shell.name()));
        let connection = crate::daemon::RuntimeConnection::connect(&endpoint, Some("test"));
        let client = crate::daemon::local_unix_client(socket).unwrap();
        let prepared = Some((connection.await.unwrap(), client));
        env.view
            .session_feed
            .connect_prepared("test".into(), prepared);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !env.view.session_feed.current_snapshot_applied() {
                env.view.apply_session_feed();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        env.view.plugin_ui.snapshot.terminal_pages = vec![row];
        env.view.show_terminal_row = true;
        env.view.refresh_projection_presentation();
        env.view.cursor = env.view.flat_items.len() - 1;
        env.view.update_selected();
        // The preview and the passive resize both take their target from here.
        let shown = env.view.displayed_pane_tmux_name();
        assert_eq!(shown.as_deref(), same_tmux.then_some(shell.name()));
        let screen = render_home_to_string(&mut env.view, 120, 24);
        let refused = screen.contains("Native interaction is unavailable");
        assert_eq!(refused, !same_tmux, "{screen}");
        server.abort();
    }
}

#[tokio::test]
#[serial]
async fn degraded_stream_revokes_grants_and_project_writes_while_owner_http_is_held() {
    use crate::server::principal::Principal;
    use crate::tui::dialogs::ProjectsDialog;
    use axum::{extract::Extension, routing::get, Router};
    let mut env = create_test_env_with_sessions(1);
    let tmux_socket = tokio::task::spawn_blocking(crate::tmux::native_socket_locator)
        .await
        .unwrap();
    let app = crate::session::get_app_dir()
        .unwrap()
        .canonicalize()
        .unwrap();
    let repo = app.join("admission-project");
    git2::Repository::init(&repo).unwrap();
    crate::session::projects::add(
        "test",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "seed",
            repo.to_string_lossy(),
            crate::session::ProjectScope::Global,
        ),
        false,
    )
    .unwrap();
    let state = native_state_on(&app, tmux_socket.as_deref()).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = Router::new()
        .route("/api/runtime/ws", get(crate::server::runtime::runtime_ws))
        .route(
            "/api/runtime",
            get({
                let entered = entered.clone();
                let release = release.clone();
                let hits = hits.clone();
                move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        )
        .layer(Extension(Principal::LocalPeer {
            uid: nix::unistd::geteuid().as_raw(),
        }))
        .with_state(state.clone());
    let socket = app.join("daemon/api.sock");
    let server = crate::server::test_support::serve_owner_router_for_test(&socket, router).await;
    let endpoint = crate::daemon::local_unix_endpoint(socket.clone(), None);
    let connection = crate::daemon::RuntimeConnection::connect(&endpoint, Some("test"))
        .await
        .unwrap();
    let client = crate::daemon::local_unix_client(socket).unwrap();
    env.view
        .session_feed
        .connect_prepared("test".into(), Some((connection, client.clone())));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            env.view.apply_session_feed();
            if env.view.session_feed.current_snapshot_applied() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let native_lease = env.view.session_feed.native_lease_for_test();
    assert_eq!(
        native_lease.is_valid(),
        tmux_socket.is_some(),
        "native authority is exercised when the actual tmux locator is available"
    );
    let held_get = tokio::spawn(async move { client.runtime_info().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("control owner HTTP request reaches the held endpoint");
    *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["test".into()],
    };
    let degraded = state
        .runtime
        .publish(&state)
        .await
        .unwrap()
        .value
        .cursor
        .clone();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            env.view.apply_session_feed();
            if env.view.session_feed.receipt_applied(&degraded) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("received degraded state is not held behind owner HTTP");
    assert!(!held_get.is_finished());
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!env.view.session_feed.mutations_available());
    assert!(!env.view.session_feed.native_interaction_available());
    assert!(
        !native_lease.is_valid(),
        "queued native dispatch observes the exact revoked grant"
    );
    let profile = crate::session::get_profile_dir("test").unwrap();
    let groups = profile.join("groups.json");
    let profile_projects = profile.join("projects.json");
    std::fs::write(&groups, "[]").unwrap();
    std::fs::write(&profile_projects, "[]").unwrap();
    std::fs::write(&groups, "{ SECRET_SOURCE_A").unwrap();
    let failure = crate::server::reload::load_all_profiles(&state.file_watch)
        .err()
        .unwrap();
    *state.canonical_diagnostics.write().unwrap() = failure.owner_diagnostics();
    *state.canonical_health.write().await = failure.health;
    let first_source_cursor = state
        .runtime
        .publish(&state)
        .await
        .unwrap()
        .value
        .cursor
        .clone();
    assert_eq!(first_source_cursor, degraded);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            env.view.apply_session_feed();
            if env
                .view
                .runtime_diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == groups.to_string_lossy())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner diagnostics reach Home without a new canonical revision or HTTP result");
    assert!(env.view.try_present_reload_failure_dialog());
    std::fs::write(&profile_projects, "{ SECRET_SOURCE_B").unwrap();
    std::fs::write(&groups, "[]").unwrap();
    let failure = crate::server::reload::load_all_profiles(&state.file_watch)
        .err()
        .unwrap();
    *state.canonical_diagnostics.write().unwrap() = failure.owner_diagnostics();
    *state.canonical_health.write().await = failure.health;
    assert_eq!(
        state.runtime.publish(&state).await.unwrap().value.cursor,
        degraded
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            env.view.apply_session_feed();
            if env
                .view
                .runtime_diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == profile_projects.to_string_lossy())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("same-cursor diagnostic-only source switch updates Home");
    assert!(env.view.try_present_reload_failure_dialog());
    let body = env.view.info_dialog.as_ref().unwrap().message();
    assert!(!body.contains("SECRET_SOURCE_A") && !body.contains("SECRET_SOURCE_B"));
    env.view.handle_key(key(KeyCode::Enter), None);
    std::fs::write(&profile_projects, "[]").unwrap();
    // Repair alone does not restore permission before a fresh healthy daemon frame.
    let registry = app.join("projects.json");
    let before = std::fs::read(&registry).unwrap();
    env.view.projects_dialog = Some(ProjectsDialog::new("test"));
    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert_eq!(std::fs::read(&registry).unwrap(), before);
    env.view.projects_dialog = Some(ProjectsDialog::new_adding("test"));
    for character in repo.to_string_lossy().chars() {
        env.view.handle_key(key(KeyCode::Char(character)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(std::fs::read(&registry).unwrap(), before);
    release.notify_one();
    assert!(held_get.await.unwrap().is_err());
    state.shutdown.cancel();
    drop(env);
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled(), "fixture server failed: {error}");
    }
}

#[test]
#[serial]
fn projects_home_dispatch_reads_current_policy_for_keyboard_mouse_and_auto_add() {
    use crate::tui::dialogs::test_render::{draw, find};
    for policy in ["read-only", "cityhall", "disconnected"] {
        for mouse in [false, true] {
            for automatic in [false, true] {
                for remove in [false, true] {
                    if automatic && remove {
                        continue;
                    }
                    let mut env = create_test_env_empty();
                    env.view.strict_hotkeys = false;
                    let repo = crate::session::get_app_dir()
                        .unwrap()
                        .join("home-policy-project");
                    git2::Repository::init(&repo).unwrap();
                    if remove {
                        crate::session::projects::add(
                            "test",
                            crate::session::ProjectScope::Global,
                            crate::session::Project::new(
                                "seed",
                                repo.to_string_lossy(),
                                crate::session::ProjectScope::Global,
                            ),
                            false,
                        )
                        .unwrap();
                    }
                    let _transport = env.view.session_feed.command_driver_for_test();
                    publish_canonical_snapshot(&mut env, vec![], vec![], 1);
                    if automatic {
                        env.view.open_project_session_picker();
                    } else {
                        env.view.handle_key(key(KeyCode::Char('p')), None);
                        if !remove {
                            env.view.handle_key(key(KeyCode::Char('a')), None);
                        }
                    }
                    assert!(env.view.projects_dialog.is_some());
                    if !remove {
                        for character in repo.to_string_lossy().chars() {
                            env.view.handle_key(key(KeyCode::Char(character)), None);
                        }
                        // Scope, Override, More options; → opens it; Tab to Base branch.
                        for code in [
                            KeyCode::Tab,
                            KeyCode::Tab,
                            KeyCode::Tab,
                            KeyCode::Right,
                            KeyCode::Tab,
                        ] {
                            env.view.handle_key(key(code), None);
                        }
                        for character in "retained-base".chars() {
                            env.view.handle_key(key(KeyCode::Char(character)), None);
                        }
                    }
                    let before = draw(120, 42, |frame, theme| {
                        env.view.render(frame, frame.area(), theme, None)
                    });
                    let gesture = find(&before, if remove { "d remove" } else { "Enter save" });
                    let registry = crate::session::get_app_dir().unwrap().join("projects.json");
                    let bytes = std::fs::read(&registry).ok();
                    match policy {
                        "cityhall" => env.view.session_feed.set_cityhall_for_test(true),
                        "read-only" => env
                            .view
                            .session_feed
                            .set_mutation_permission_for_test(false),
                        "disconnected" => {
                            env.view
                                .session_feed
                                .publish_for_test(SessionFeedResult::Unavailable(
                                    "controlled policy transition".into(),
                                ));
                            env.view.apply_session_feed();
                        }
                        _ => unreachable!(),
                    }
                    assert!(env.view.project_write_block().is_some());
                    if mouse {
                        assert!(env.view.handle_dialog_click(gesture.0, gesture.1));
                    } else {
                        env.view.handle_key(
                            key(if remove {
                                KeyCode::Char('d')
                            } else {
                                KeyCode::Enter
                            }),
                            None,
                        );
                    }
                    assert_eq!(
                        std::fs::read(&registry).ok(),
                        bytes,
                        "{policy} mouse={mouse} automatic={automatic} remove={remove}"
                    );
                    assert!(env.view.projects_dialog.is_some());
                    if policy != "disconnected" {
                        let buffer = draw(120, 42, |frame, theme| {
                            env.view.render(frame, frame.area(), theme, None)
                        });
                        find(
                            &buffer,
                            if policy == "cityhall" {
                                "The attached runtime serves"
                            } else {
                                "The runtime is read-only"
                            },
                        );
                        if !remove {
                            find(&buffer, "retained-base");
                        }
                    }
                }
            }
        }
    }
}

#[test]
#[serial]
fn retained_serve_takeover_owns_keyboard_and_mouse_without_consuming_other_drafts() {
    use crate::tui::dialogs::test_render::{draw, find};
    for mouse in [false, true] {
        let (mut env, _id, _repo) = diff_admission_fixture();
        let retained_diff = env.view.diff_view.take();
        let _transport = env.view.session_feed.command_driver_for_test();
        env.view.strict_hotkeys = false;
        env.view.handle_key(key(KeyCode::Char('n')), None);
        assert!(env.view.new_dialog.is_some());
        for character in "retained-serve-form".chars() {
            env.view.handle_key(key(KeyCode::Char(character)), None);
        }
        let form = draw(120, 42, |frame, theme| {
            env.view
                .new_dialog
                .as_mut()
                .unwrap()
                .render(frame, frame.area(), theme)
        });
        find(&form, "retained-serve-form");
        env.view.diff_view = retained_diff;
        env.view.pending_paste = Some("retained-serve-paste".into());
        env.view.serve_view = Some(crate::tui::dialogs::ServeView::new(
            &mut env.view.serve_jobs,
        ));
        let foreground = draw(120, 42, |frame, theme| {
            env.view.render(frame, frame.area(), theme, None)
        });
        let close = find(&foreground, "[Esc] cancel");
        if mouse {
            assert!(env.view.handle_dialog_click(close.0, close.1));
        } else {
            env.view.handle_key(key(KeyCode::Esc), None);
        }
        assert!(
            env.view.serve_view.is_none(),
            "the painted Serve surface owns its dismissal"
        );
        assert!(env.view.diff_view.is_some());
        assert_eq!(env.view.diff_view.as_ref().unwrap().base_branch, "main");
        assert!(
            env.view.new_dialog.is_some(),
            "hidden new-session form did not consume Serve dismissal"
        );
        assert_eq!(
            env.view.pending_paste.as_deref(),
            Some("retained-serve-paste")
        );
        let form = draw(120, 42, |frame, theme| {
            env.view
                .new_dialog
                .as_mut()
                .unwrap()
                .render(frame, frame.area(), theme)
        });
        find(&form, "retained-serve-form");
    }
}

pub(super) fn observed_legacy_tool(
    identity: crate::session::LegacyToolIdentity,
) -> crate::session::LegacyToolObservation {
    crate::session::LegacyToolObservation {
        identity,
        server: std::sync::Arc::new(crate::session::TmuxServerIdentity {
            socket: "/fixture-tmux.sock".into(),
            pid: 4242,
            birth: crate::process::ProcessBirthIdentity {
                boot_id: "fixture-boot".into(),
                start_id: "fixture-server".into(),
            },
        }),
    }
}

#[test]
#[serial]
fn purge_dialog_rejects_stale_target_on_keyboard_and_mouse() {
    for change in [
        "restore",
        "generation",
        "timestamp",
        "uuid",
        "purge",
        "selection",
    ] {
        for mouse in [false, true] {
            let mut env = create_test_env_with_sessions(2);
            let id = env.view.selected_session.clone().unwrap();
            let SessionFeedResult::Snapshot(mut snapshot) =
                daemon_snapshot(&env.view, &id, "Stopped")
            else {
                unreachable!()
            };
            let row = &mut Arc::make_mut(&mut snapshot).contents.sessions[0];
            row.trashed_at = Some(crate::time::Timestamp::now().to_rfc3339());
            row.trash_lifecycle_id = Some(uuid::Uuid::new_v4().to_string());
            row.lifecycle_generation = 7;
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            env.view.trashed_section_collapsed = false;
            env.view.rebuild_flat_items();
            env.view.select_session_by_id(&id);
            env.view.view_mode = ViewMode::Terminal;
            let other = env
                .view
                .instances()
                .find(|row| row.id != id)
                .unwrap()
                .id
                .clone();
            let mut requests = env.view.session_feed.request_driver_for_test();
            env.view
                .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), None);
            assert!(env.view.unified_delete_dialog.is_some());
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| {
                    env.view.render(
                        frame,
                        frame.area(),
                        &crate::tui::styles::Theme::default(),
                        None,
                    );
                })
                .unwrap();
            let yes = (0..30)
                .find_map(|y| {
                    let line: String = (0..100)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect();
                    line.find("Yes").map(|byte| {
                        (
                            unicode_width::UnicodeWidthStr::width(&line[..byte]) as u16,
                            y,
                        )
                    })
                })
                .expect("delete confirmation must expose its Yes button");
            let SessionFeedResult::Snapshot(mut snapshot) =
                daemon_snapshot(&env.view, &id, "Stopped")
            else {
                unreachable!()
            };
            if change == "purge" {
                Arc::make_mut(&mut snapshot)
                    .contents
                    .sessions
                    .retain(|row| row.id != id);
            } else {
                let row = &mut Arc::make_mut(&mut snapshot).contents.sessions[0];
                match change {
                    "restore" => {
                        row.trashed_at = None;
                        row.trash_lifecycle_id = None;
                        row.lifecycle_generation += 1;
                    }
                    "generation" => row.lifecycle_generation += 1,
                    "timestamp" => {
                        row.trashed_at = Some(
                            (crate::time::Timestamp::now() + crate::time::Duration::seconds(1))
                                .to_rfc3339(),
                        )
                    }
                    "uuid" => row.trash_lifecycle_id = Some(uuid::Uuid::new_v4().to_string()),
                    "selection" => {}
                    _ => unreachable!(),
                }
            }
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            if change == "selection" {
                env.view.select_session_by_id(&other);
            }
            if mouse {
                env.view.handle_dialog_click(yes.0, yes.1);
            } else {
                env.view
                    .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), None);
            }
            assert!(
                requests(Err("stale purge must not be sent".into())).is_none(),
                "{change}, mouse={mouse}",
            );
            assert!(
                env.view.unified_delete_dialog.is_none(),
                "{change}, mouse={mouse}"
            );
        }
    }
}

#[test]
#[serial]
fn retained_trash_context_menu_keeps_opening_epoch() {
    use crate::session::{LifecycleOperation, LifecycleReservation};
    use crate::tui::dialogs::{ContextMenuAction, ContextMenuDialog};
    for replacement in [false, true] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        env.view.mutate_instance(&id, |row| {
            row.trash();
            row.lifecycle_generation = 4;
            row.lifecycle_reservation = Some(LifecycleReservation {
                op: LifecycleOperation::Trash,
                generation: 4,
                at: crate::time::Timestamp::now() - crate::time::Duration::hours(1),
                owner: None,
            });
        });
        env.view.trashed_section_collapsed = false;
        env.view.rebuild_flat_items();
        env.view.select_session_by_id(&id);
        env.view
            .session_feed
            .publish_for_test(daemon_snapshot(&env.view, &id, "Stopped"));
        env.view.apply_session_feed();
        let row = env.view.get_instance(&id).unwrap();
        env.view.context_menu = Some(
            ContextMenuDialog::for_trashed_session((1, 1), true).with_session_target(
                &id,
                &row.source_profile,
                row.lifecycle_generation,
                env.view.session_feed.applied_epoch(),
            ),
        );
        if replacement {
            let SessionFeedResult::Snapshot(mut next) = daemon_snapshot(&env.view, &id, "Stopped")
            else {
                unreachable!()
            };
            Arc::make_mut(&mut next).cursor.epoch = "replacement".into();
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(next));
            env.view.apply_session_feed();
        }
        let mut commands = env.view.session_feed.request_driver_for_test();
        assert!(env.view.session_feed.native_interaction_available());
        env.view
            .dispatch_context_menu_action(ContextMenuAction::RetryTrash);
        let submitted = commands(Err("test completion".into()));
        assert_eq!(
            submitted.is_some(),
            !replacement,
            "an old menu cannot use a replacement runtime's writer"
        );
        assert!(env.view.get_instance(&id).unwrap().has_pending_trash());
    }
}

#[tokio::test]
#[serial]
async fn keyboard_palette_recovery_executes_captured_commands_and_preserves_files() {
    use super::pickers_groups_sort::receipt_cursor;
    use crate::tui::session_feed::{SessionCommandOutcome, SessionRequest};
    for (action, fresh) in [
        ("Restore selected Trash", false),
        ("Retry selected unfinished", false),
        ("Retry selected unfinished", true),
    ] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let path = env._temp.path().join("recovery-project");
        std::fs::create_dir_all(&path).unwrap();
        let sentinel = path.join("recovery-sentinel");
        std::fs::write(&sentinel, b"keep recovery files").unwrap();
        let restore = action.starts_with("Restore");
        let scopes = Vec::new();
        env.view.mutate_instance(&id, |row| {
            row.terminal_scopes = Some(scopes.clone());
            row.project_path = path.to_string_lossy().into_owned();
            if !restore {
                row.try_acquire_lifecycle_reservation(
                    LifecycleOperation::Trash,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    if fresh {
                        crate::time::Timestamp::now()
                    } else {
                        crate::time::Timestamp::now() - crate::time::Duration::hours(1)
                    },
                )
                .unwrap();
            }
            row.trash();
        });
        seed_profile("test", &env.view.cloned_instances());
        let state = native_state(&["test"]).await;
        apply_published(&mut env.view, &state).await;
        env.view.trashed_section_collapsed = false;
        env.view.rebuild_flat_items();
        env.view.select_session_by_id(&id);
        let epoch = env.view.session_feed.applied_epoch().unwrap().to_owned();
        let storage = Storage::open_unwatched("test").unwrap();
        let registry_before = std::fs::read(storage.sessions_path()).unwrap();
        let journal_path = crate::session::get_app_dir()
            .unwrap()
            .join(crate::session::purge_owners::FILE_NAME);
        let journal_before = std::fs::read(&journal_path).unwrap();
        let mut capture = env.view.session_feed.capture_request_driver_for_test();
        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None,
        );
        assert!(env.view.command_palette.is_some());
        for ch in action.chars() {
            env.view.handle_key(key(KeyCode::Char(ch)), None);
        }
        env.view.handle_key(key(KeyCode::Enter), None);
        let captured = capture().expect("palette recovery submitted");
        assert_eq!(captured.id, id);
        let (suffix, body, request_epoch) = match &captured.request {
            SessionRequest::Restore => ("restore", serde_json::json!({}), epoch.as_str()),
            SessionRequest::Trash {
                body,
                expected_epoch,
            } => (
                "trash",
                serde_json::to_value(body).unwrap(),
                expected_epoch.as_str(),
            ),
            _ => panic!("palette selected a different operation"),
        };
        let (status, headers, value) = request_at_epoch_with_headers(
            &state,
            "POST",
            &format!("/api/sessions/{}/{suffix}", captured.id),
            body,
            request_epoch,
        )
        .await;
        if fresh {
            assert_eq!(status, axum::http::StatusCode::CONFLICT);
            assert_eq!(
                headers[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::LifecycleLocked.as_str()
            );
            captured.finish(Err(value.to_string()));
            env.view.apply_session_feed();
            apply_published(&mut env.view, &state).await;
            assert!(env.view.session_feed.can_submit(&id));
            assert_eq!(
                std::fs::read(storage.sessions_path()).unwrap(),
                registry_before
            );
            assert_eq!(std::fs::read(&journal_path).unwrap(), journal_before);
            assert_eq!(std::fs::read(sentinel).unwrap(), b"keep recovery files");
            continue;
        }
        assert!(status.is_success(), "{action}: {status} {value}");
        let cursor = receipt_cursor(&headers);
        assert_eq!(cursor.epoch, epoch);
        assert!(cursor.revision > 0);
        match &captured.request {
            SessionRequest::Restore => captured.finish(Ok(SessionCommandOutcome::Restored(
                crate::daemon::MutationReceipt {
                    cursor,
                    outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
                },
            ))),
            SessionRequest::Trash { .. } => captured.finish(Ok(SessionCommandOutcome::Trashed(
                crate::daemon::MutationReceipt {
                    cursor,
                    outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
                },
            ))),
            _ => unreachable!(),
        }
        env.view.apply_session_feed();
        apply_published(&mut env.view, &state).await;
        let rows = Storage::open_unwatched("test").unwrap().load().unwrap();
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.is_trashed(), !restore);
        assert!(!row.has_pending_trash());
        assert_eq!(std::fs::read(sentinel).unwrap(), b"keep recovery files");
    }
}

/// A committed deletion reports its cleanup notes without a modal: the delete
/// already happened, and an InfoDialog here can land underneath a permission or
/// question dialog and swallow every keystroke until it is acknowledged.
#[test]
#[serial]
fn purge_cleanup_messages_flash_instead_of_opening_a_modal() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let mut notes = Vec::new();
    env.view.record_purge_outcome(
        &id,
        crate::daemon::PurgeOutcome::Deleted {
            messages: vec!["Branch 'aoe/work' deleted".to_string()],
            cleanup_errors: Vec::new(),
        },
        &mut notes,
    );
    assert!(env.view.info_dialog.is_none());
    assert_eq!(
        super::super::status::purge_flash_text(&notes),
        format!("{id}: Branch 'aoe/work' deleted")
    );

    env.view.record_purge_outcome(
        &id,
        crate::daemon::PurgeOutcome::Deleted {
            messages: Vec::new(),
            cleanup_errors: vec!["Branch: not fully merged".to_string()],
        },
        &mut Vec::new(),
    );
    assert!(
        env.view.info_dialog.is_none(),
        "the modal opens on the next apply_session_feed"
    );
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().map(|d| d.title()),
        Some("Runtime change"),
        "an incomplete cleanup still needs an acknowledgement"
    );
}

/// Snapshots are not shown while a local pick is in flight, so once the write settles the
/// view takes the Daemon's value, including a peer's change or a replacement Daemon's.
#[test]
#[serial]
fn a_settled_sidebar_write_converges_on_the_daemon_value() {
    use crate::daemon::RuntimeCursor;
    use crate::session::config::{GroupByMode, SidebarView, SortOrder};
    for same_epoch in [true, false] {
        let mut env = create_test_env_empty();
        let id = structured_row(&mut env, Status::Idle);
        let mut reply = env.view.session_feed.sidebar_view_driver_for_test();
        let publish = |env: &mut TestEnv, view: SidebarView| {
            let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Idle")
            else {
                unreachable!()
            };
            Arc::make_mut(&mut snapshot).contents.sidebar_view = view;
            let cursor = snapshot.cursor.clone();
            env.view
                .session_feed
                .publish_for_test(SessionFeedResult::Snapshot(snapshot));
            env.view.apply_session_feed();
            cursor
        };
        let original = SidebarView {
            group_by: GroupByMode::Project,
            sort: SortOrder::Custom,
            ..Default::default()
        };
        publish(&mut env, original.clone());
        env.view.apply_group_by(GroupByMode::Group);
        let merged = SidebarView {
            group_by: GroupByMode::Group,
            sort: SortOrder::Name,
            ..Default::default()
        };
        let committed = publish(&mut env, merged.clone());
        assert_eq!(env.view.sort_order, SortOrder::Custom, "case {same_epoch}");
        let receipt = if same_epoch {
            committed
        } else {
            RuntimeCursor {
                epoch: "replaced".into(),
                revision: committed.revision + 1,
            }
        };
        assert!(reply(Ok(receipt)).is_some_and(|patch| patch.group_by == Some(GroupByMode::Group)));
        env.view.apply_session_feed();
        assert!(
            !env.view.session_feed.sidebar_view_pending(),
            "case {same_epoch}"
        );
        assert_eq!(
            (env.view.group_by, env.view.sort_order),
            (merged.group_by, merged.sort),
            "case {same_epoch}"
        );
        // A peer restoring the value seen before the write is still a change.
        publish(&mut env, original.clone());
        assert_eq!(
            (env.view.group_by, env.view.sort_order),
            (original.group_by, original.sort),
            "case {same_epoch}"
        );
    }
}

#[test]
#[serial]
fn a_sidebar_pick_is_not_sent_once_mutations_are_revoked() {
    use crate::daemon::RuntimeCursor;
    use crate::session::config::{GroupByMode, SidebarView, SortOrder};
    let mut env = create_test_env_empty();
    let mut reply = env.view.session_feed.sidebar_view_driver_for_test();
    let id = structured_row(&mut env, Status::Idle);
    let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Idle") else {
        unreachable!()
    };
    let daemon = SidebarView {
        group_by: GroupByMode::Group,
        sort: SortOrder::Name,
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot).contents.sidebar_view = daemon.clone();
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot));
    env.view.apply_session_feed();
    assert_eq!(env.view.group_by, GroupByMode::Group);
    env.view
        .session_feed
        .set_mutation_permission_for_test(false);
    env.view.apply_group_by(GroupByMode::Project);
    assert!(reply(Ok(RuntimeCursor {
        epoch: "e".into(),
        revision: 1,
    }))
    .is_none());
    assert!(!env.view.session_feed.sidebar_view_pending());
    assert_eq!(
        (env.view.group_by, env.view.sort_order),
        (daemon.group_by, daemon.sort),
        "a refused pick falls back to the Daemon's value"
    );
}

/// A refused pick falls back to the Daemon's value without naming the Client that changed
/// it last, so the refusal stays on screen.
#[test]
#[serial]
fn a_refused_pick_falling_back_is_not_named_as_a_peer_change() {
    use crate::session::config::{ClientKind, GroupByMode, SidebarView, SortOrder};
    let mut env = create_test_env_empty();
    let id = structured_row(&mut env, Status::Idle);
    let mut older = Instance::new("alpha", "/tmp/alpha");
    older.source_profile = "test".into();
    older.created_at =
        crate::time::Timestamp::from_millis(crate::time::Timestamp::now().as_millis() - 3_600_000)
            .unwrap();
    env.view.add_instance(older);
    env.view
        .mutate_instance(&id, |row| row.title = "zulu".into());
    seed_profile("test", &env.view.cloned_instances());
    let mut reply = env.view.session_feed.sidebar_view_driver_for_test();
    let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(&env.view, &id, "Idle") else {
        unreachable!()
    };
    Arc::make_mut(&mut snapshot).contents.sidebar_view = SidebarView {
        changed_by: Some(ClientKind::Web),
        ..Default::default()
    };
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot));
    env.view.apply_session_feed();
    env.view.apply_sort_order(SortOrder::Name);
    assert!(reply(Err("disk full".into())).is_some());
    env.view.apply_session_feed();
    assert_eq!(
        (env.view.group_by, env.view.sort_order),
        (GroupByMode::Project, SortOrder::Custom)
    );
    let flash = env.view.status_flash_text();
    assert!(flash.is_some_and(|t| t.contains("disk full")), "{flash:?}");
}

#[test]
fn autostart_notice_waits_for_a_drawn_daemon_list_and_closes_once_read() {
    use crate::tui::session_feed::SidebarSource;
    let mut env = create_test_env_empty();
    let notice = "Started the local Daemon from saved settings; remote access is off. Run `aoe serve --rollback` to restore the previous launch.";
    env.view
        .session_feed
        .queue_autostart_notice(notice.to_owned());
    let warning =
        |dialog: &Option<InfoDialog>| dialog.as_ref().map(InfoDialog::title) == Some("Warning");
    let enter = || KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    env.view.sidebar_source = SidebarSource::Connecting;
    env.view.apply_session_feed();
    assert!(!warning(&env.view.info_dialog));

    // The first snapshot is taken in by a key: no frame has shown the notice,
    // so it stays queued and the key cannot dismiss it.
    env.view
        .session_feed
        .publish_for_test(snapshot_of(Vec::new()));
    env.view.apply_session_feed_before_input();
    assert_eq!(env.view.sidebar_source, SidebarSource::Daemon);
    env.view.handle_key(enter(), None);
    assert!(!warning(&env.view.info_dialog));

    // Opened ahead of a draw. A frame too short for its text keeps it open
    // until a resize shows it.
    assert!(env.view.apply_session_feed());
    assert!(warning(&env.view.info_dialog));
    render_home_to_string(&mut env.view, 100, 6);
    env.view.handle_key(enter(), None);
    assert!(warning(&env.view.info_dialog));

    // A refusal that replaces it unread sends it back to the queue; it opens
    // again once the refusal is closed.
    env.view.info_dialog = Some(InfoDialog::new("Error", "The Daemon refused the change."));
    env.view.apply_session_feed();
    assert!(!warning(&env.view.info_dialog));
    env.view.handle_key(enter(), None);
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.apply_session_feed());
    assert!(warning(&env.view.info_dialog));
    assert!(render_home_to_string(&mut env.view, 120, 40).contains("--rollback"));
    env.view.handle_key(enter(), None);
    assert!(env.view.info_dialog.is_none());
    assert!(!env.view.apply_session_feed());
    assert!(env.view.info_dialog.is_none());
}
