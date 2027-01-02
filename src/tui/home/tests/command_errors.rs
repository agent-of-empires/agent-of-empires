//! Unknown outcomes remain recoverable without replaying the lost mutation.

use super::*;
use crate::daemon::{RuntimeCursor, SessionMutation};

#[test]
#[serial]
fn cancelled_or_failed_resolution_keeps_the_real_quarantine_recoverable() {
    let mut env = create_test_env_empty();
    let lost = env.view.session_feed.command_driver_for_test();
    for id in ["a", "b"] {
        env.view
            .session_feed
            .submit(id.into(), SessionMutation::Stop)
            .unwrap();
    }
    drop(lost);
    env.view.apply_restart_results();
    assert_eq!(env.view.pending_indeterminate_queue.len(), 2);
    let first = env.view.pending_indeterminate_queue[0].0.clone();
    let second = env.view.pending_indeterminate_queue[1].0.clone();
    assert!(matches!(
        (first.as_str(), second.as_str()),
        ("a", "b") | ("b", "a")
    ));
    assert!(!env.view.session_feed.can_submit("a"));
    assert!(
        env.view.info_dialog.is_none(),
        "unknown outcomes only appear in their confirmation"
    );
    assert!(env.view.confirm_dialog.is_some());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
    assert!(env.view.pending_indeterminate_resolution.is_none());
    assert_eq!(
        env.view
            .pending_indeterminate_queue
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        [first.as_str(), second.as_str()]
    );

    let mut reconnected = env.view.session_feed.command_driver_for_test();
    reopen_resolution(&mut env, &first);
    // A newer snapshot can arrive after this confirmation was drawn, before
    // its submit. The explicit reopen itself now runs through the feed/draw.
    let mut unapplied = (*env.view.session_feed.applied_snapshot().unwrap()).clone();
    unapplied.cursor.revision = env.view.session_feed.next_revision_for_test();
    let unapplied_cursor = unapplied.cursor.clone();
    env.view
        .session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            std::sync::Arc::new(unapplied),
        ));
    assert!(!env.view.session_feed.receipt_applied(&unapplied_cursor));
    env.view.confirm_dialog = None;
    env.view.dispatch_confirm_submit("resolve_indeterminate");
    assert!(!env.view.session_feed.receipt_applied(&unapplied_cursor));
    assert!(!env.view.session_feed.can_submit(&first));
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Quarantine Retained"
    );
    assert_eq!(
        env.view
            .pending_indeterminate_queue
            .first()
            .map(|(id, _)| id.as_str()),
        Some(first.as_str())
    );

    env.view.info_dialog = None;
    publish_canonical_rows(&mut env, &[], 2);
    assert!(env.view.instances().next().is_none());
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(second.as_str())
    );
    env.view
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
    reopen_resolution(&mut env, &first);
    env.view.confirm_dialog = None;
    env.view.dispatch_confirm_submit("resolve_indeterminate");
    assert!(env.view.session_feed.can_submit(&first));
    assert!(!env.view.session_feed.can_submit(&second));
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    reopen_resolution(&mut env, &second);
    assert_eq!(
        env.view
            .pending_indeterminate_queue
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        [second.as_str()]
    );
    assert!(
        reconnected(Ok(RuntimeCursor {
            epoch: "test".into(),
            revision: 3
        }))
        .is_none(),
        "resolution must not replay the lost mutation"
    );
    env.view
        .session_feed
        .submit(first.clone(), SessionMutation::Stop)
        .unwrap();
    assert_eq!(
        reconnected(Ok(RuntimeCursor {
            epoch: "test".into(),
            revision: 3
        }))
        .map(|(id, _)| id),
        Some(first)
    );
}

#[test]
#[serial]
fn quarantine_labels_distinguish_same_project_and_missing_rows() {
    let mut env = create_test_env_with_sessions(2);
    let ids = [
        env.view.instance_at(0).id.clone(),
        env.view.instance_at(1).id.clone(),
    ];
    for id in &ids {
        env.view.mutate_instance(id, |row| {
            row.title = "same title".into();
            row.project_path = "/tmp/same".into();
        });
    }
    let mut sent = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &ids[0], "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    for id in &ids {
        env.view
            .session_feed
            .submit(id.clone(), SessionMutation::Stop)
            .unwrap();
        let lost = sent().unwrap();
        assert_eq!(lost.id, *id);
        drop(lost);
        env.view.apply_session_feed_before_input();
    }
    for (i, id) in ids.iter().enumerate() {
        let (title, others, details) = env.view.runtime_quarantine_labels(id);
        assert_eq!(title, "same title (/tmp/same)");
        assert_eq!(others, vec!["same title (/tmp/same)".to_owned()]);
        assert!(details.contains(&format!("Target Session ID: {id}")));
        assert!(details.contains(&format!("Other blocked Session 1 ID: {}", ids[1 - i])));
        assert!(ids.iter().all(|id| !title.contains(id)));
    }
    env.view.apply_session_feed();
    let rendered = render_home_to_string(&mut env.view, 140, 50);
    assert!(rendered.contains("Target Session ID:"));

    // Canonical metadata disappears without resolving either lost command.
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.pending_indeterminate_resolution.is_none());
    let revision = env.view.session_feed.next_revision_for_test();
    let empty = fixture_snapshot(Vec::new(), "test", "test", revision);
    env.view
        .session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            std::sync::Arc::new(empty),
        ));
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_some());
    assert!(env.view.instances().next().is_none());
    for id in &ids {
        let (title, others, details) = env.view.runtime_quarantine_labels(id);
        assert_eq!(title, "the Session");
        assert_eq!(others, vec!["the Session".to_owned()]);
        assert!(details.contains(&format!("Target Session ID: {id}")));
        assert!(!env.view.session_feed.can_submit(id));
    }
    let resolving = env.view.pending_indeterminate_resolution.clone().unwrap();
    let other = ids
        .iter()
        .find(|id| id.as_str() != resolving.as_str())
        .unwrap();
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.session_feed.can_submit(&resolving));
    assert!(!env.view.session_feed.can_submit(other));
    let (_, _, details) = env.view.runtime_quarantine_labels(other);
    assert!(details.contains(&format!("Target Session ID: {other}")));
}

#[test]
#[serial]
fn command_error_does_not_promote_confirmation_before_input() {
    let mut env = create_test_env_empty();
    let lost = env.view.session_feed.command_driver_for_test();
    env.view
        .session_feed
        .submit("a".into(), SessionMutation::Stop)
        .unwrap();
    drop(lost);
    assert!(env.view.apply_session_feed_before_input());
    assert!(!env.view.session_feed.can_submit("a"));
    assert_eq!(env.view.pending_indeterminate_queue.len(), 1);
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.pending_indeterminate_resolution.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(!env.view.session_feed.can_submit("a"));
    assert!(env.view.apply_session_feed());
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some("a")
    );
    assert!(env.view.confirm_dialog.is_some());
}

#[test]
#[serial]
fn unknown_resolution_remains_queued_across_offline_takeover() {
    use crate::tui::session_feed::{SessionFeedResult, SidebarSource};
    for already_drawn in [false, true] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let mut driver = env.view.session_feed.capture_request_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        env.view.select_session_by_id(&id);
        env.view
            .session_feed
            .submit(id.clone(), SessionMutation::Stop)
            .unwrap();
        let lost = driver().unwrap();
        assert_eq!(lost.id, id);
        drop(lost);
        env.view.apply_session_feed();
        env.view.handle_key(key(KeyCode::Enter), None); // Keep Blocked
        assert!(env.view.confirm_dialog.is_none());
        assert!(!env.view.session_feed.can_submit(&id));
        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None,
        );
        for c in "Resolve unknown runtime change".chars() {
            env.view.handle_key(key(KeyCode::Char(c)), None);
        }
        env.view.handle_key(key(KeyCode::Enter), None);
        assert!(env.view.confirm_dialog.is_none());
        if already_drawn {
            env.view.apply_session_feed();
            assert!(
                render_home_to_string(&mut env.view, 120, 40).contains("Resolve Unknown Outcome")
            );
            env.view.handle_key(key(KeyCode::Left), None);
        }
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Unavailable("fixture offline".into()));
        env.view.apply_session_feed();
        assert_eq!(env.view.sidebar_source, SidebarSource::Disconnected);
        let screen = render_home_to_string(&mut env.view, 120, 40);
        assert!(!screen.contains("Resolve Unknown Outcome"), "{screen}");
        assert!(env.view.confirm_dialog.is_none());
        assert!(env.view.pending_indeterminate_resolution.is_none());
        assert!(!env.view.session_feed.can_submit(&id));
        // Same gate transition as reconnect r, using the in-memory command/snapshot
        // transport rather than starting a real daemon.
        env.view.set_sidebar_source(SidebarSource::Connecting, None);
        let mut reconnected = env.view.session_feed.capture_request_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed_before_input(); // healthy snapshot wakes y
        assert_eq!(env.view.sidebar_source, SidebarSource::Daemon);
        env.view.handle_key(key(KeyCode::Char('y')), None);
        assert!(!env.view.session_feed.can_submit(&id));
        assert!(env.view.confirm_dialog.is_none());
        env.view.apply_session_feed();
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(id.as_str())
        );
        assert!(render_home_to_string(&mut env.view, 120, 40).contains("Resolve Unknown Outcome"));
        env.view.handle_key(key(KeyCode::Left), None);
        env.view.handle_key(key(KeyCode::Enter), None);
        assert!(env.view.session_feed.can_submit(&id));
        assert!(reconnected().is_none());
    }
}

#[test]
#[serial]
fn namespace_resolution_remains_queued_when_home_is_offline() {
    use crate::tui::home::NamespaceIntent;
    use crate::tui::session_feed::{SessionFeedResult, SidebarSource};
    let mut env = create_test_env_with_groups();
    let id = env
        .view
        .instances()
        .find(|row| row.group_path == "work")
        .unwrap()
        .id
        .clone();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.group_by = crate::session::config::GroupByMode::Group;
    let group = env.view.canonical_group_location("work").unwrap();
    assert_eq!(group.profile, "test");
    assert_eq!(group.path, "work");
    let mut driver = env.view.session_feed.namespace_capture_for_test();
    env.view
        .set_group_collapsed(group, true, NamespaceIntent::Plain)
        .unwrap();
    let Some((crate::daemon::NamespaceMutation::CollapseGroup(request), reply)) = driver() else {
        panic!("expected a canonical collapse")
    };
    assert_eq!(request.group.profile, "test");
    assert_eq!(request.group.path, "work");
    assert!(request.collapsed);
    reply.lose();
    env.view.apply_session_feed_before_input();
    assert!(env.view.session_feed.namespace_indeterminate());
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Unavailable("fixture offline".into()));
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.namespace_dialog_pending);
    env.view.set_sidebar_source(SidebarSource::Connecting, None);
    let mut reconnected = env.view.session_feed.namespace_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed_before_input();
    env.view.handle_key(key(KeyCode::Char('y')), None);
    assert!(env.view.session_feed.namespace_indeterminate());
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.confirm_dialog.as_ref().unwrap().action(),
        "resolve_namespace_indeterminate"
    );
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(!env.view.session_feed.namespace_indeterminate());
    assert!(reconnected(Err("must not replay".into())).is_none());
}

#[test]
#[serial]
fn known_refusal_labels_use_project_and_identity_only_when_needed() {
    use crate::tui::home::live_send::LiveSendTarget;
    for (same_project, missing, under_send_failed) in [
        (false, false, false),
        (true, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let mut env = create_test_env_with_sessions(2);
        let owner = env.view.instance_at(0).id.clone();
        let other = env.view.instance_at(1).id.clone();
        Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                for row in rows {
                    row.title = "same title".into();
                    if same_project {
                        row.project_path = "/tmp/same".into();
                    }
                }
                Ok(())
            })
            .unwrap();
        for id in [&owner, &other] {
            env.view.mutate_instance(id, |row| {
                row.title = "same title".into();
                if same_project {
                    row.project_path = "/tmp/same".into();
                }
            });
        }
        let mut driver = env.view.session_feed.capture_request_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        env.view.select_session_by_id(&owner);
        let failed_path = env.view.get_instance(&other).unwrap().project_path.clone();
        if under_send_failed {
            env.view.refuse_send(
                &owner,
                LiveSendTarget::Agent,
                "same title",
                "draft",
                crate::tui::home::send::NATIVE_UNAVAILABLE,
            );
        }
        env.view
            .session_feed
            .submit(owner.clone(), SessionMutation::Stop)
            .unwrap();
        let succeeded = driver().unwrap();
        assert_eq!(succeeded.id, owner);
        succeeded.commit(
            env.view
                .session_feed
                .applied_snapshot()
                .unwrap()
                .cursor
                .clone(),
            false,
        );
        env.view
            .session_feed
            .submit(other.clone(), SessionMutation::Stop)
            .unwrap();
        let refused = driver().unwrap();
        assert_eq!(refused.id, other);
        refused.fail_client(crate::daemon::DaemonClientError::Status {
            status: reqwest::StatusCode::CONFLICT,
            code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
            body: "private diagnostic".into(),
            truncated: false,
        });
        if missing {
            let row = crate::server::api::sessions::session_response_from_instance(
                env.view.get_instance(&owner).unwrap(),
            );
            let revision = env.view.session_feed.next_revision_for_test();
            env.view.session_feed.publish_for_test(
                crate::tui::session_feed::SessionFeedResult::Snapshot(std::sync::Arc::new(
                    fixture_snapshot(vec![row], "test", "test", revision),
                )),
            );
        }
        env.view.apply_session_feed_before_input();
        if under_send_failed {
            assert_eq!(
                env.view.info_dialog.as_ref().unwrap().title(),
                "Send Failed"
            );
            assert!(!env
                .view
                .info_dialog
                .as_ref()
                .unwrap()
                .message()
                .contains("Stop did not complete"));
        } else {
            assert!(env.view.info_dialog.is_none());
        }
        env.view.apply_session_feed();
        let dialog = env.view.info_dialog.as_ref().unwrap();
        assert_eq!(
            dialog.title(),
            if under_send_failed {
                "Send Failed"
            } else {
                "Runtime change"
            }
        );
        let message = dialog.message();
        assert!(message.contains("Stop did not complete for"));
        assert!(!message.contains("private diagnostic"));
        assert!(!message.contains(&owner));
        if missing {
            assert!(env.view.get_instance(&other).is_none());
            assert!(message.contains("Stop did not complete for the Session"));
        } else {
            assert!(message.contains(&format!(
                "Stop did not complete for same title ({failed_path})"
            )));
        }
        if same_project || missing {
            assert!(message.contains(&format!("\nSession ID: {other}")));
            assert!(!message
                .lines()
                .find(|line| line.contains("Stop did not complete"))
                .unwrap()
                .contains(&other));
        } else {
            assert!(!message.contains(&other));
        }
    }
}

#[test]
#[serial]
fn known_command_error_preserves_visible_send_refusal() {
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let mut command = env.view.session_feed.capture_request_driver_for_test();
    env.view.refuse_send(
        &id,
        LiveSendTarget::Agent,
        "session",
        "draft",
        crate::tui::home::send::NATIVE_UNAVAILABLE,
    );
    env.view
        .session_feed
        .submit(id.clone(), SessionMutation::Stop)
        .unwrap();
    let stop = command().unwrap();
    assert_eq!(stop.id, id);
    stop.fail_client(crate::daemon::DaemonClientError::Status {
        status: reqwest::StatusCode::CONFLICT,
        code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
        body: "private diagnostic".into(),
        truncated: false,
    });
    assert!(env.view.apply_session_feed_before_input());
    let visible = env.view.info_dialog.as_ref().unwrap();
    assert_eq!(visible.title(), "Send Failed");
    assert!(visible.message().starts_with(
        "Your message to session was not sent: aoe cannot type into the agent right now."
    ));
    assert!(
        !visible.message().contains("Stop did not complete"),
        "diagnostics wait until draw"
    );
    env.view.apply_session_feed();
    let dialog = env.view.info_dialog.as_ref().unwrap();
    assert_eq!(dialog.title(), "Send Failed");
    assert!(dialog.message().starts_with(
        "Your message to session was not sent: aoe cannot type into the agent right now."
    ));
    assert!(dialog.message().contains("Stop did not complete"));
    assert!(dialog.message().contains(
        "Session is busy with another operation; nothing changed, retry when it finishes"
    ));
    assert!(!dialog.message().contains("private diagnostic"));
    assert!(env.view.confirm_dialog.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(env.view.send_message_dialog.is_some());
}

#[test]
#[serial]
fn matching_attach_failure_replaces_progress_only_on_draw() {
    use crate::session::{Project, ProjectScope};
    use crate::tui::session_feed::SessionRequest;
    let mut env = create_test_env_with_sessions(2);
    let id = env.view.instance_at(0).id.clone();
    let other = env.view.instance_at(1).id.clone();
    let mut command = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    let project = Project::new(
        "other project",
        "/tmp/aoe-test-project",
        ProjectScope::Profile,
    );
    env.view.finish_add_project(&id, &project);
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Attaching Project"
    );
    let attach = command().unwrap();
    assert_eq!(attach.id, id);
    assert!(matches!(&attach.request, SessionRequest::AttachProject(_)));
    env.view
        .session_feed
        .submit(other.clone(), SessionMutation::Stop)
        .unwrap();
    let stop = command().unwrap();
    assert_eq!(stop.id, other);
    assert!(matches!(
        &stop.request,
        SessionRequest::Mutation(SessionMutation::Stop)
    ));
    stop.finish(Err("private stop cause".into()));
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Attaching Project",
        "unrelated refusal cannot clear progress"
    );
    attach.finish(Err("private attach cause".into()));
    assert!(env.view.apply_session_feed_before_input());
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Attaching Project"
    );
    env.view.apply_session_feed();
    let failure = env.view.info_dialog.as_ref().unwrap();
    assert_ne!(failure.title(), "Attaching Project");
    assert!(failure
        .message()
        .contains("Attach Project did not complete"));
    assert!(failure
        .message()
        .contains("Check the Session before you retry"));
    assert!(!failure.message().contains("private attach cause"));
    assert!(!failure.message().contains(&id));
}

#[test]
#[serial]
fn second_unknown_arriving_under_a_confirmation_is_not_offered_twice() {
    let mut env = create_test_env_with_sessions(2);
    let first = env.view.instance_at(0).id.clone();
    let second = env.view.instance_at(1).id.clone();
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    env.view
        .session_feed
        .submit(first.clone(), SessionMutation::Stop)
        .unwrap();
    let a = driver().unwrap();
    env.view
        .session_feed
        .submit(second.clone(), SessionMutation::Stop)
        .unwrap();
    let b = driver().unwrap();
    drop(a);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(first.as_str())
    );
    drop(b);
    env.view.apply_session_feed_before_input();
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(first.as_str())
    );
    assert!(env.view.info_dialog.is_none());
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &first, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert!(env.view.session_feed.current_snapshot_applied());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), None);
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(env.view.session_feed.can_submit(&first));
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(second.as_str())
    );
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(!env.view.session_feed.can_submit(&second));
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.info_dialog.is_none());
    assert!(env
        .view
        .pending_indeterminate_queue
        .iter()
        .any(|(id, _)| id == &second));
}

#[test]
#[serial]
fn keeping_first_unknown_blocked_offers_the_other_once() {
    let mut env = create_test_env_with_sessions(2);
    let first = env.view.instance_at(0).id.clone();
    let second = env.view.instance_at(1).id.clone();
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    env.view
        .session_feed
        .submit(first.clone(), SessionMutation::Stop)
        .unwrap();
    let a = driver().unwrap();
    env.view
        .session_feed
        .submit(second.clone(), SessionMutation::Stop)
        .unwrap();
    let b = driver().unwrap();
    drop(a);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(first.as_str())
    );
    drop(b);
    env.view.apply_session_feed_before_input();
    env.view
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None);
    assert!(!env.view.session_feed.can_submit(&first));
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(second.as_str())
    );
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &second, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert!(env.view.session_feed.current_snapshot_applied());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), None);
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(env.view.session_feed.can_submit(&second));
    assert!(!env.view.session_feed.can_submit(&first));
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.pending_indeterminate_resolution.is_none());
    reopen_resolution(&mut env, &first);
    assert!(!env.view.session_feed.can_submit(&first));
}

#[test]
#[serial]
fn namespace_refusal_and_unknown_confirmations_wait_for_draw() {
    use crate::daemon::GroupLocation;
    use crate::tui::home::NamespaceIntent;
    for unknown in [false, true] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        let row = env.view.session_feed.applied_session(&id).unwrap();
        let group = GroupLocation {
            profile: row.profile.clone(),
            path: row.group_path.clone(),
        };
        let intent = NamespaceIntent::Reveal {
            epoch: env.view.session_feed.applied_epoch().unwrap().into(),
            profile: row.profile.clone(),
            id: row.id.clone(),
            generation: row.lifecycle_generation,
            created_at: row.created_at.clone(),
            group: row.group_path.clone(),
            attach: false,
        };
        let mut driver = env.view.session_feed.namespace_driver_for_test();
        env.view.set_group_collapsed(group, false, intent).unwrap();
        if unknown {
            drop(driver);
        } else {
            assert!(driver(Err("reveal refused".into())).is_some());
        }
        env.view.apply_session_feed_before_input();
        assert!(env.view.confirm_dialog.is_none());
        assert_eq!(env.view.session_feed.namespace_indeterminate(), unknown);
        env.view
            .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), None);
        assert_eq!(env.view.session_feed.namespace_indeterminate(), unknown);
        env.view.apply_session_feed();
        let dialog = env.view.confirm_dialog.as_ref().unwrap();
        assert_eq!(
            dialog.action(),
            if unknown {
                "resolve_namespace_indeterminate"
            } else {
                "resume_reveal"
            }
        );
    }
}

fn reopen_resolution(env: &mut TestEnv, expected: &str) {
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for key in "Resolve unknown runtime change".chars() {
        env.view
            .handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE), None);
    }
    env.view
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(expected)
    );
}

/// A refusal that arrives in the pre-input pass, while the autostart notice is
/// still unread, waits behind the notice. The key that pages the notice cannot
/// dismiss the refusal unseen, and both reach a drawn frame.
#[test]
#[serial]
fn a_refusal_before_input_waits_behind_the_unread_autostart_notice() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&id);
    env.view.session_feed.queue_autostart_notice(
        "Started the local Daemon from saved settings; remote access is off. Run `aoe serve --rollback` to restore the previous launch.".into(),
    );
    assert!(env.view.apply_session_feed());
    assert_eq!(env.view.info_dialog.as_ref().unwrap().title(), "Warning");
    render_home_to_string(&mut env.view, 100, 6);

    env.view
        .session_feed
        .submit(id.clone(), SessionMutation::Stop)
        .unwrap();
    driver()
        .unwrap()
        .fail_client(crate::daemon::DaemonClientError::Status {
            status: reqwest::StatusCode::CONFLICT,
            code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
            body: "private diagnostic".into(),
            truncated: false,
        });
    env.view.apply_session_feed_before_input();
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.info_dialog.as_ref().unwrap().title(), "Warning");

    env.view.apply_session_feed();
    assert!(render_home_to_string(&mut env.view, 120, 40).contains("--rollback"));
    env.view.handle_key(key(KeyCode::Enter), None);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Runtime change"
    );
    assert!(render_home_to_string(&mut env.view, 120, 40).contains("Stop did not complete"));
}
