//! Live-send wiring at the home view level. Translation correctness
//! is covered by unit tests in src/tui/home/live_send.rs. Here we
//! verify the integration points: keys are captured while live mode
//! is active, Ctrl+q clears the state, the per-keystroke liveness
//! check auto-exits on drift, and the predicate plumbing treats
//! live mode like a modal capture so the rest of the TUI suspends
//! underneath it.

use super::super::live_send::LiveSendState;
use super::*;

/// Seed live-send state pointing at the first instance in the test
/// env, with a matching tmux_name so the drift check passes. Tests
/// that want to trigger drift either install pointing at a missing
/// id or mutate the instance's title after installing.
fn install_live_for_first_session(env: &mut TestEnv) -> String {
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has no sessions; use install_live_orphan instead");
    let inst = env.view.get_instance(&id).unwrap().clone();
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    // CI runs the e2e suite in the same `cargo test` invocation, which populates the global
    // tmux session cache, so the drift check would see this fake name as not in tmux and
    // clear live_send mid-test. Pre-inject it; orphan tests skip this so the
    // instance-missing branch fires instead.
    crate::tmux::test_inject_session_into_cache(&tmux_name);
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id.clone(),
        title: inst.title,
        tmux_name,
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });
    id
}

#[test]
#[serial]
fn live_footer_explains_pinned_agent_clipboard_after_recovery() {
    use crate::tui::home::live_send::{parse_chord, LiveSendWorker, DEFAULT_LEADER};
    use crate::tui::session_feed::NativeLease;

    let mut env = create_test_env_with_sessions(1);
    let id = install_live_for_first_session(&mut env);
    env.view.show_shortcut_bar = true;
    env.view.select_session_by_id(&id);
    env.view.view_mode = ViewMode::Structured;
    let state = env.view.live_send.as_mut().unwrap();
    state.leader = parse_chord(DEFAULT_LEADER);
    let tmux_name = state.tmux_name.clone();

    let ordinary = render_home_to_string(&mut env.view, 80, 24);
    let footer = ordinary.lines().last().unwrap();
    assert!(footer.contains("LIVE →  session0"), "{footer}");
    assert!(footer.contains("Ctrl+Q to exit"), "{footer}");
    assert!(footer.contains("Ctrl+B menu"), "{footer}");
    assert!(!footer.contains("Pinned"), "{footer}");

    // Keep the worker's immutable pane pin without dispatching tmux commands.
    let lease = NativeLease::valid_for_test();
    lease.cancel_continuation();
    env.view.live_send_worker = Some(LiveSendWorker::spawn(
        tmux_name,
        None,
        lease,
        Some(crate::tmux::test_helpers::test_agent_identity("%42")),
    ));
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Running;
    });

    for (width, notice) in [(80, "Pinned: no agent clipboard"), (54, "Pinned")] {
        let screen = render_home_to_string(&mut env.view, width, 24);
        let footer = screen.lines().last().unwrap();
        assert!(footer.contains("LIVE"), "{footer}");
        assert!(footer.contains("Ctrl+Q to exit"), "{footer}");
        assert!(footer.contains("Ctrl+B menu"), "{footer}");
        assert!(footer.trim_end().ends_with(notice), "{footer}");
    }
}

/// Install live-send state pointing at a session id the env does
/// NOT contain; used to verify the drift check fires (auto-exit
/// + info dialog) when the underlying instance has vanished.
fn install_live_orphan(env: &mut TestEnv) {
    env.view.live_send = Some(LiveSendState {
        session_id: "missing-id".to_string(),
        title: "missing-title".to_string(),
        tmux_name: "missing-tmux".to_string(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });
}

#[test]
#[serial]
fn degraded_snapshot_closes_live_send_without_disconnecting_sidebar() {
    use crate::tui::session_feed::{SessionFeedResult, SidebarSource};
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let _command_driver = env.view.session_feed.terminal_driver_for_test();
    env.view
        .session_feed
        .publish_for_test(super::session_feed_tests::daemon_snapshot(
            &env.view, &id, "Running",
        ));
    env.view.apply_session_feed();
    assert!(env.view.session_feed.native_interaction_available());
    install_live_for_first_session(&mut env);
    assert!(env.view.live_send.is_some());

    let SessionFeedResult::Snapshot(snapshot) =
        super::session_feed_tests::daemon_snapshot(&env.view, &id, "Running")
    else {
        unreachable!()
    };
    let mut snapshot = (*snapshot).clone();
    snapshot.cursor.revision += 1;
    snapshot.contents.health = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["test".into()],
    };
    snapshot.contents.capabilities.native_interaction = false;
    env.view.session_feed.set_native_permission_for_test(false);
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(snapshot)));
    env.view.apply_session_feed();

    assert_eq!(env.view.sidebar_source, SidebarSource::Daemon);
    assert!(env.view.live_send.is_none());
    assert!(!env.view.session_feed.native_interaction_available());
    env.view
        .execute_permission_response(&id, crate::tui::dialogs::PermissionResponseChoice::Allow);
    assert!(env.view.info_dialog.is_some());
}

/// A lock-loss flag from the live-send worker (another window stole the size-owner lock)
/// exits live mode from the main-loop poll, with no keystroke needed, and drops the worker.
/// No dialog opens: the footer names who took control and the key that takes it back, at
/// 80 and 120 columns, until the selection moves or live mode starts again.
#[test]
#[serial]
fn a_takeover_ends_live_mode_with_a_footer_line_not_a_dialog() {
    use crate::tui::home::live_send::{LiveSendWorker, LiveTakeover, TakenLive};
    let mut env = create_test_env_with_sessions(2);
    pin_tmux_attach();
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    let tmux_name = env.view.live_send.as_ref().unwrap().tmux_name.clone();
    let taken = |taker| {
        Some(TakenLive {
            session_id: id.clone(),
            tmux_name: tmux_name.clone(),
            taker,
        })
    };
    env.view.live_send_worker = Some(LiveSendWorker::spawn(
        "fake".to_string(),
        None,
        crate::tui::session_feed::NativeLease::valid_for_test(),
        None,
    ));

    // Flag not set: the poll is a no-op and live mode stays.
    assert!(!env.view.poll_live_send_takeover());
    assert!(env.view.live_send.is_some());

    env.view
        .live_send_worker
        .as_ref()
        .expect("worker mounted")
        .force_lock_lost_for_test();
    assert!(env.view.poll_live_send_takeover());
    assert!(env.view.live_send.is_none(), "live mode must exit");
    assert!(
        env.view.live_send_worker.is_none(),
        "worker must be dropped"
    );
    assert!(env.view.info_dialog.is_none(), "a takeover opens no dialog");
    // The fake pane has no size-owner lock, so the holder is unknown.
    assert_eq!(env.view.live_takeover, taken(LiveTakeover::Other));
    assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));

    // (lock owner id, footer line)
    for (owner, line) in [
        (Some("live-3"), "Web dashboard took control"),
        (Some("tui-4812-2"), "Another TUI took control"),
        (Some("pty-1"), "Another window took control"),
        (None, "Another window took control"),
    ] {
        let taker = LiveTakeover::from_owner_id(owner);
        env.view.live_takeover = taken(taker);
        for width in [80, 120] {
            let out = render_home_to_string(&mut env.view, width, 24);
            let footer = out.lines().last().unwrap_or_default();
            assert!(
                footer.contains(&format!("{line} · Tab take control")),
                "{owner:?} at {width} cols:\n{footer}"
            );
            assert!(!footer.contains("Live"), "Tab is named once: {footer}");
        }
    }

    // Moving to another Session clears it, and coming back doesn't bring it back.
    let cursor = env.view.cursor;
    env.view.handle_key(key(KeyCode::Down), None);
    assert_ne!(env.view.selected_session.as_deref(), Some(id.as_str()));
    assert!(env.view.live_takeover.is_none());
    env.view.cursor = cursor;
    env.view.update_selected();
    assert!(env.view.live_takeover.is_none());

    // Tab only queues live entry, which may still be refused; entering live mode clears it
    // (see a_takeover_yields_the_previewed_panes_vt_pipe_until_live_or_reselect).
    env.view.live_takeover = taken(LiveTakeover::Web);
    let action = env.view.handle_key(key(KeyCode::Tab), None);
    assert!(
        matches!(&action, Some(Action::EnterLiveSend(sid)) if *sid == id),
        "{action:?}"
    );
    assert_eq!(env.view.live_takeover, taken(LiveTakeover::Web));
}

/// A takeover leaves the taken pane on capture-pane, so the new owner can arm the VT
/// pipe this process's preview would otherwise keep leased. Moving to another session or
/// entering live mode again lifts the yield.
#[test]
#[serial]
fn a_takeover_yields_the_previewed_panes_vt_pipe_until_live_or_reselect() {
    use crate::tui::home::live_send::LiveSendWorker;
    for lifts_by in ["reselect", "live"] {
        let mut env = create_test_env_with_sessions(2);
        let _native_driver = env.view.session_feed.terminal_driver_for_test();
        env.view.vt_live_enabled = true;
        env.view.cursor = 0;
        env.view.update_selected();
        let id = install_live_for_first_session(&mut env);
        let tmux_name = env.view.live_send.as_ref().unwrap().tmux_name.clone();
        assert!(env.view.preview_vt_enabled(Some(&tmux_name)), "{lifts_by}");
        env.view.live_send_worker = Some(LiveSendWorker::spawn(
            "fake".to_string(),
            None,
            crate::tui::session_feed::NativeLease::valid_for_test(),
            None,
        ));
        env.view
            .live_send_worker
            .as_ref()
            .unwrap()
            .force_lock_lost_for_test();
        assert!(env.view.poll_live_send_takeover());

        assert!(!env.view.preview_vt_enabled(Some(&tmux_name)), "{lifts_by}");
        assert!(
            env.view.preview_vt_enabled(Some("aoe_other_pane")),
            "{lifts_by}"
        );
        match lifts_by {
            "reselect" => {
                let other = env
                    .view
                    .flat_items
                    .iter()
                    .position(|item| {
                        matches!(item, crate::session::Item::Session { id: sid, .. } if *sid != id)
                    })
                    .unwrap();
                env.view.cursor = other;
                env.view.update_selected();
            }
            _ => {
                env.view
                    .session_feed
                    .publish_for_test(super::session_feed_tests::daemon_snapshot(
                        &env.view, &id, "Running",
                    ));
                env.view.apply_session_feed();
                env.view
                    .enter_live_send_with(
                        &id,
                        &tmux_name,
                        crate::tui::home::live_send::LiveSendTarget::Agent,
                        crate::tui::session_feed::NativeLease::valid_for_test(),
                        None,
                    )
                    .expect("live entry");
            }
        }
        assert!(env.view.preview_vt_enabled(Some(&tmux_name)), "{lifts_by}");
        assert!(env.view.live_takeover.is_none(), "{lifts_by}");
    }
}

/// Ctrl+q is the safety chord: it exits cleanly even when the session vanished, so a stuck
/// live mode is recoverable without a dialog. Any other key is swallowed without bubbling an
/// Action (which would race the live state), and on a vanished session auto-exits with an
/// info dialog so the user isn't typing into the void.
#[test]
#[serial]
fn live_mode_keys_exit_on_chord_or_drift() {
    let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    let x = key(KeyCode::Char('x'));
    // (orphaned session, key, stays live, info dialog)
    for (orphan, key_event, stays_live, dialog) in [
        (false, ctrl_q, false, false),
        (true, ctrl_q, false, false),
        (false, x, true, false),
        (true, x, false, true),
    ] {
        let mut env = if orphan {
            let mut env = create_test_env_empty();
            install_live_orphan(&mut env);
            env
        } else {
            let mut env = create_test_env_with_sessions(1);
            install_live_for_first_session(&mut env);
            env
        };
        // The TUI is a thin daemon client: forwarding a live keystroke needs the
        // native driver mounted, or every case here would exercise the refusal path.
        let _native_driver = env.view.session_feed.terminal_driver_for_test();
        let action = env.view.handle_key(key_event, None);
        let case = format!("orphan={orphan} key={key_event:?}");
        if stays_live {
            assert!(action.is_none(), "{case}");
        }
        assert_eq!(env.view.live_send.is_some(), stays_live, "{case}");
        assert_eq!(env.view.info_dialog.is_some(), dialog, "{case}");
    }
}

/// Shift+PageUp/PageDown scroll the preview (terminal-emulator convention) without leaving
/// live mode; bare PageUp keeps flowing to the agent so agents that page their own UI work.
#[test]
#[serial]
fn page_keys_in_live_mode() {
    use std::cmp::Ordering;
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    install_live_for_first_session(&mut env);
    for (code, mods, start, moves) in [
        (KeyCode::PageUp, KeyModifiers::SHIFT, 0, Ordering::Greater),
        (KeyCode::PageDown, KeyModifiers::SHIFT, 50, Ordering::Less),
        (KeyCode::PageUp, KeyModifiers::NONE, 25, Ordering::Equal),
    ] {
        env.view.preview_scroll_offset = start;
        env.view.handle_key(KeyEvent::new(code, mods), None);
        assert_eq!(
            env.view.preview_scroll_offset.cmp(&start),
            moves,
            "{code:?}+{mods:?}"
        );
        assert!(env.view.live_send.is_some(), "{code:?}+{mods:?}");
    }
}

#[test]
#[serial]
fn drift_check_auto_exits_when_session_renamed() {
    // A rename that carried the tmux session with it leaves the worker holding a name tmux
    // no longer has, so the next keystroke auto-exits. Force the cache to the post-rename
    // state so the id-anchored resolution has nothing stale to adopt.
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    env.view.mutate_instance(&id, |inst| {
        inst.title = "renamed-after-entry".to_string();
    });
    let inst = env.view.get_instance(&id).unwrap().clone();
    let renamed = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    let guard = crate::tmux::SessionCacheGuard::capture();
    guard.force_present(&[renamed.as_str()]);

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None);
    assert!(env.view.live_send.is_none());
    assert!(env.view.info_dialog.is_some());
}

#[test]
#[serial]
fn drift_check_stays_when_retitle_did_not_rename_the_tmux_session() {
    // #3157: smart rename moves the title while the tmux session keeps its created name.
    // The worker still holds this session's pane, so that is not drift and auto-exiting
    // would kick the user out of a correct pane.
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    let created = env.view.live_send.as_ref().unwrap().tmux_name.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.title = "Refactor billing module".to_string();
    });
    let guard = crate::tmux::SessionCacheGuard::capture();
    guard.force_present(&[created.as_str()]);

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None);
    assert!(
        env.view.live_send.is_some(),
        "a retitle that never reached tmux must not read as drift"
    );
    assert!(env.view.info_dialog.is_none());
}

#[test]
#[serial]
fn drift_check_does_not_exit_for_tool_target_named_via_tool_session() {
    // A tool's transport name must not be confused with the agent-pane name.
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");
    let inst = env.view.get_instance(&id).unwrap().clone();
    let tmux_name = crate::tmux::ToolSession::new(&inst.id, &inst.title, "lazygit")
        .session_name()
        .to_string();
    crate::tmux::test_inject_session_into_cache(&tmux_name);
    env.view.mutate_instance(&id, |instance| {
        instance
            .auxiliary
            .push(crate::session::AuxiliaryObservation {
                target: crate::session::AuxiliaryTarget::Tool {
                    tool_name: "lazygit".to_owned(),
                },
                pane: crate::session::PaneObservation {
                    state: crate::session::PanePresence::Alive,
                    tmux_session: Some("tool".into()),
                    legacy_tool: None,
                },
            });
    });
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id.clone(),
        title: inst.title,
        tmux_name,
        target: crate::tui::home::live_send::LiveSendTarget::Tool("lazygit".to_string()),
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None);

    assert!(
        env.view.live_send.is_some(),
        "first keystroke in a Tool-view live-send must not trip spurious drift"
    );
    assert!(env.view.info_dialog.is_none());
}

/// Live mode counts as a modal capture: every predicate gated on has_dialog() (mouse
/// swallow, nav suspend, palette skip) inherits it, and paste-burst batching turns on so a
/// paste without bracketed markers streams as one tmux call.
#[test]
#[serial]
fn live_mode_counts_as_dialog_and_wants_paste_burst() {
    let mut env = create_test_env_empty();
    assert!(!env.view.has_dialog());
    install_live_orphan(&mut env);
    assert!(env.view.has_dialog());

    assert!(env.view.wants_paste_burst());
}

/// Tab no-ops with nothing selected. Otherwise start_live_send is deliberately permissive:
/// it accepts any non-Creating instance and defers ensure_pane_ready to prepare_live_send,
/// or Tab would no-op on dead-but-recoverable rows whose tmux session doesn't exist yet.
#[test]
#[serial]
fn tab_enters_live_send_only_for_a_selected_session() {
    let mut empty = create_test_env_empty();
    let action = empty
        .view
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), None);
    assert!(action.is_none());
    assert!(empty.view.live_send.is_none());
    drop(empty);

    let mut env = create_test_env_with_sessions(1);
    pin_tmux_attach();
    env.view.cursor = 0;
    env.view.update_selected();
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Stopped;
    });
    let action = env
        .view
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), None);
    assert!(
        matches!(action, Some(Action::EnterLiveSend(_))),
        "Tab on a stopped session should emit Action::EnterLiveSend, got {:?}",
        action
    );
}

#[test]
#[serial]
fn tab_opens_the_structured_view_instead_of_live_send() {
    // An ACP session has no pane to relay keystrokes into, so its live form is the
    // native view: Tab attaches it and never enqueues an EnterLiveSend that would
    // fail downstream. Enter reaches the same view through its own key path, which
    // the default-attach-mode tests cover.
    let mut env = create_test_env_with_sessions(1);
    env.view.cursor = 0;
    env.view.update_selected();
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Stopped;
        inst.view = crate::session::View::Structured;
    });
    let action = env
        .view
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), None);
    assert!(
        matches!(&action, Some(Action::OpenStructuredView(open)) if *open == id),
        "Tab on a structured row must attach its view, got {action:?}"
    );
    assert!(env.view.live_send.is_none());
}

#[test]
#[serial]
fn has_non_live_send_overlay_false_in_pure_live_mode() {
    // `has_dialog()` is true while live-send is active, which would gate off the
    // preview-only fast path (#1495) it was meant to enable. `has_non_live_send_overlay()`
    // is what the fast path gates on, and in pure live mode it must be false.
    let mut env = create_test_env_with_sessions(1);
    install_live_for_first_session(&mut env);
    assert!(env.view.has_dialog(), "has_dialog includes live_send");
    assert!(
        !env.view.has_non_live_send_overlay(),
        "live-send alone must NOT count as an overlay for the fast-path gate"
    );
}

/// A rename dialog opened on top of live-send (reachable via the right-click menu, which
/// stays clickable while attached) must receive pastes. `handle_paste` gave live-send
/// absolute priority, so the clipboard streamed into the agent's pane while the user stared
/// at a focused dialog input; the key path already routed to overlays, but paste did not.
#[test]
#[serial]
fn paste_routes_to_rename_dialog_opened_over_live_send() {
    let mut env = create_test_env_with_sessions(1);
    env.view.update_selected();
    install_live_for_first_session(&mut env);
    env.view.open_rename_for_selected();
    assert!(env.view.rename_dialog.is_some());
    assert!(
        env.view.live_send.is_some(),
        "live-send must stay active underneath the dialog"
    );

    env.view.handle_paste("pasted-title");

    assert_eq!(
        env.view.rename_dialog.as_ref().unwrap().title_value(),
        "pasted-title",
        "paste must land in the dialog's focused input, not the pane behind it"
    );
}

/// Companion pin: with live-send active and NO overlay on top, paste
/// keeps streaming to the pane. The unit fixture has no worker
/// attached, so the observable contract is that the live-send branch
/// consumes the paste: nothing buffers into a compose dialog or
/// pending_paste.
#[test]
#[serial]
fn paste_in_pure_live_mode_is_consumed_by_live_send() {
    let mut env = create_test_env_with_sessions(1);
    env.view.update_selected();
    install_live_for_first_session(&mut env);

    env.view.handle_paste("streamed to pane");

    assert!(env.view.send_message_dialog.is_none());
    assert!(env.view.pending_paste.is_none());
}

/// A finalized preview highlight (installed via a mouse drag, which
/// never runs through `handle_key`) must be dropped when the user
/// pastes into a dialog opened over live-send. Before the clear was
/// hoisted to the top of `handle_paste`, only the pane-streaming
/// branch cleared it, so the highlight survived a dialog-routed paste
/// and kept repainting over stale cells after the dialog closed.
#[test]
#[serial]
fn paste_into_dialog_over_live_send_clears_preview_selection() {
    let mut env = create_test_env_with_sessions(1);
    env.view.update_selected();
    install_live_for_first_session(&mut env);
    env.view.preview_selection = Some(PreviewSelection {
        anchor: (0, 0),
        extent: (4, 2),
        finalized: true,
    });
    env.view.open_rename_for_selected();
    assert!(env.view.rename_dialog.is_some());
    assert!(
        env.view.preview_selection.is_some(),
        "precondition: opening the dialog must not clear the selection"
    );

    env.view.handle_paste("pasted-title");

    assert!(
        env.view.preview_selection.is_none(),
        "a dialog-routed paste must still drop the finalized highlight"
    );
    assert_eq!(
        env.view.rename_dialog.as_ref().unwrap().title_value(),
        "pasted-title"
    );
}

#[cfg(unix)]
#[test]
#[serial]
fn recovered_live_send_previews_and_types_into_the_same_pane() {
    use crate::tmux::test_helpers::{
        only_pane_id, require_tmux, settle_server, split_pane, wait_for_pane_command,
        TmuxTestSession,
    };
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::session_feed::NativeLease;
    use std::time::{Duration, Instant};

    fn wait_for_screen(view: &mut HomeView, wanted: &str, forbidden: Option<&str>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let screen = render_home_to_string(view, 120, 45);
            if let Some(wrong) = forbidden {
                assert!(
                    !screen.contains(wrong),
                    "displayed the wrong pane:\n{screen}"
                );
            }
            if screen.contains(wanted) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "never displayed {wanted}:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    require_tmux!();
    let mut env = create_test_env_with_sessions(1);
    let _native = env.view.session_feed.terminal_driver_for_test();
    let inst = env.view.instance_at(0);
    let id = inst.id.clone();
    let fixture = TmuxTestSession::from_name(crate::tmux::Session::generate_name(&id, &inst.title));
    let name = fixture.name();
    env.view
        .mutate_instance(&id, |inst| inst.tool = "claude".into());
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Error");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&id);
    env.view.split_terminal = false;
    env.view.vt_live_enabled = true;
    env.view.show_last_prompt = true;
    settle_server();
    let mut args: Vec<String> = [
        "new-session",
        "-d",
        "-s",
        name,
        "sh",
        "-c",
        "stty -echo; printf '%s\\n' '❯ default-question' 'DEFAULT_PANEL'; exec cat",
    ]
    .map(String::from)
    .into();
    crate::tmux::utils::append_pane_base_index_args(&mut args, name);
    assert!(crate::tmux::tmux_command()
        .args(args)
        .status()
        .unwrap()
        .success());
    let first = only_pane_id(name);
    let receipt = split_pane(
        name,
        "stty -echo; printf '%s\\n' '❯ receipt-question' 'RECEIPT_PANEL'; exec cat",
    );
    wait_for_pane_command(&first, "cat");
    wait_for_pane_command(&receipt, "cat");
    let present = crate::tmux::SessionCacheGuard::capture();
    present.force_present(&[name]);

    // Warm the actual window cache before pinning another pane in that same window.
    wait_for_screen(&mut env.view, "DEFAULT_PANEL", None);
    wait_for_screen(&mut env.view, "last prompt: default-question", None);
    let enter = |view: &mut HomeView, pane: &str| {
        view.enter_live_send_with(
            &id,
            name,
            LiveSendTarget::Agent,
            NativeLease::valid_for_test(),
            Some(crate::tmux::test_helpers::observe_test_agent(name, pane)),
        )
        .expect("enter recovered live send");
    };
    enter(&mut env.view, &receipt);
    wait_for_screen(&mut env.view, "RECEIPT_PANEL", Some("DEFAULT_PANEL"));
    wait_for_screen(
        &mut env.view,
        "last prompt: receipt-question",
        Some("default-question"),
    );
    for ch in "typed-marker".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    wait_for_screen(&mut env.view, "typed-marker", Some("DEFAULT_PANEL"));
    let tmux = crate::tmux::Session::from_name(name);
    assert!(tmux
        .capture_pane_at(&receipt, 30)
        .unwrap()
        .contains("typed-marker"));
    assert!(!tmux
        .capture_pane_at(&first, 30)
        .unwrap()
        .contains("typed-marker"));

    enter(&mut env.view, &first);
    wait_for_screen(&mut env.view, "DEFAULT_PANEL", Some("RECEIPT_PANEL"));
    env.view.preview_selection = Some(PreviewSelection {
        anchor: (0, 0),
        extent: (1, 0),
        finalized: true,
    });
    assert!(crate::tmux::tmux_command()
        .args(["kill-pane", "-t", &first])
        .status()
        .unwrap()
        .success());
    assert_eq!(only_pane_id(name), receipt);
    wait_for_screen(&mut env.view, "No output available", Some("RECEIPT_PANEL"));
    env.view.teardown_live_send();
    wait_for_screen(&mut env.view, "RECEIPT_PANEL", Some("DEFAULT_PANEL"));
}

#[test]
#[serial]
fn refresh_preserves_cache_when_live_capture_fails() {
    use crate::tui::home::live_send::LiveCaptureWorker;
    use std::time::Duration;

    let mut env = create_test_env_with_sessions(1);
    let id = install_live_for_first_session(&mut env);
    env.view.selected_session = Some(id.clone());
    let (capture_tx, capture_rx) = std::sync::mpsc::channel();
    let (worker, completed) =
        LiveCaptureWorker::spawn_with_capture_for_test(env.view.preview_wake.clone(), move || {
            (capture_rx.recv().unwrap_or(None), None)
        });
    env.view.preview_capture_worker = Some(worker);
    env.view.vt_live_enabled = false;
    let target = env.view.live_send.as_ref().unwrap().tmux_name.clone();
    env.view.sync_preview_capture_worker(Some(target));
    env.view.refresh_preview_cache_if_needed(80, 24);
    let generation = env
        .view
        .preview_capture_worker
        .as_ref()
        .unwrap()
        .current_generation_for_test();
    capture_tx
        .send(Some("hello from a successful capture".to_string()))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let successful = loop {
        let receipt = completed
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("successful capture completed");
        if receipt.0 == generation && receipt.1 > 0 {
            break receipt;
        }
    };
    env.view.refresh_preview_cache_if_needed(80, 24);
    assert_eq!(
        env.view.preview_cache.content,
        "hello from a successful capture"
    );
    assert_eq!(env.view.preview_cache.session_id, Some(id));

    // Release exactly one failed capture after accepting the successful frame.
    capture_tx.send(None).unwrap();
    let failed = completed
        .recv_timeout(Duration::from_secs(2))
        .expect("failed capture completed");
    assert_eq!(
        failed, successful,
        "failure belongs to the same target and budget"
    );
    env.view.refresh_preview_cache_if_needed(80, 24);
    assert_eq!(
        env.view.preview_cache.content, "hello from a successful capture",
        "completed failed capture must preserve the last-good cache"
    );
    assert_eq!(env.view.preview_cache.captured_lines, 1);
}

#[test]
#[serial]
fn accepted_capture_keeps_content_and_cursor_in_one_cache_frame() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().expect("selected session");
    env.view
        .sync_preview_capture_worker(Some("aoe_test_atomic_cursor".to_string()));
    let first = crate::tmux::PaneCursor {
        x: 1,
        y: 2,
        visible: true,
        pane_height: 24,
        history_size: 0,
        pane_width: 80,
        alternate_on: false,
        mouse_tracking: false,
        mouse_sgr: false,
        mouse_all: false,
        position_reliable: true,
        composite_pane0: None,
    };
    env.view
        .preview_capture_worker
        .as_ref()
        .expect("capture worker")
        .inject_frame_with_cursor_for_test(40, "stable content", Some(first));
    env.view.refresh_preview_cache_if_needed(80, 24);
    assert_eq!(env.view.preview_cache.session_id, Some(id));
    assert_eq!(env.view.preview_cache.content, "stable content");
    assert_eq!(env.view.preview_cache.cursor, Some(first));

    let second = crate::tmux::PaneCursor { x: 7, ..first };
    env.view
        .preview_capture_worker
        .as_ref()
        .expect("capture worker")
        .inject_frame_with_cursor_for_test(40, "stable content", Some(second));
    env.view.refresh_preview_cache_if_needed(80, 24);
    assert_eq!(env.view.preview_cache.cursor, Some(second));
    env.view
        .sync_preview_capture_worker(Some("aoe_test_atomic_other".to_string()));
    assert!(env.view.active_preview_cursor().is_none());
    env.view
        .sync_preview_capture_worker(Some("aoe_test_atomic_cursor".to_string()));
    // Simulate an old cache surviving an A -> B -> A switch. Matching the
    // target string is insufficient; the accepted generation must match.
    env.view.preview_cache.cursor = Some(second);
    assert!(env.view.active_preview_cursor().is_none());
}
#[test]
#[serial]
fn warm_predicates_stay_cold_without_a_live_pane() {
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PanePresence, Status};
    use crate::tui::home::live_send::LiveSendTarget;

    let mut env = create_test_env_with_sessions(1);
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");

    // Unknown session id: cold.
    assert_eq!(
        env.view
            .input_preparation_feedback("no-such-session", &LiveSendTarget::Agent),
        Some("Reviving session...")
    );

    // Live status but no tmux session behind it: cold.
    env.view
        .set_instance_status(&id, crate::session::Status::Idle);
    assert_eq!(
        env.view
            .input_preparation_feedback(&id, &LiveSendTarget::Agent),
        Some("Reviving session...")
    );

    // Non-live statuses are cold regardless of pane state.
    let cache = crate::tmux::SessionCacheGuard::capture();
    let inst = env.view.get_instance(&id).unwrap().clone();
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    cache.force_present(&[tmux_name.as_str()]);
    for status in [
        crate::session::Status::Stopped,
        crate::session::Status::Starting,
    ] {
        env.view.set_instance_status(&id, status);
        assert_eq!(
            env.view
                .input_preparation_feedback(&id, &LiveSendTarget::Agent),
            Some("Reviving session..."),
            "{status:?}"
        );
    }

    for (state, feedback, status) in [
        (PanePresence::Dead, "Reviving session...", Status::Starting),
        (
            PanePresence::Unknown,
            "Reviving session...",
            Status::Starting,
        ),
        (PanePresence::Alive, "Checking agent...", Status::Error),
    ] {
        env.view.set_instance_status(&id, Status::Error);
        env.view
            .mutate_instance(&id, |inst| inst.agent_pane.state = state);
        assert_eq!(
            env.view
                .input_preparation_feedback(&id, &LiveSendTarget::Agent),
            Some(feedback)
        );
        assert_eq!(env.view.get_instance(&id).unwrap().status, status);
    }

    for status in [
        crate::session::Status::Unknown,
        crate::session::Status::Idle,
        crate::session::Status::Waiting,
        crate::session::Status::Running,
    ] {
        env.view.set_instance_status(&id, status);
        assert!(
            env.view
                .input_preparation_feedback(&id, &LiveSendTarget::Agent)
                .is_none(),
            "status {status:?} with a live pane must count as warm"
        );
    }

    env.view
        .set_instance_status(&id, crate::session::Status::Stopped);
    assert!(env
        .view
        .input_preparation_feedback(&id, &LiveSendTarget::Terminal)
        .is_some());
    for state in [
        PanePresence::Absent,
        PanePresence::Dead,
        PanePresence::Unknown,
        PanePresence::Alive,
    ] {
        env.view.mutate_instance(&id, |instance| {
            instance.auxiliary = vec![AuxiliaryObservation {
                target: AuxiliaryTarget::Host { index: 0 },
                pane: crate::session::PaneObservation {
                    state,
                    tmux_session: Some("host".into()),
                    legacy_tool: None,
                },
            }];
        });
        assert_eq!(
            env.view
                .input_preparation_feedback(&id, &LiveSendTarget::Terminal)
                .is_none(),
            state == PanePresence::Alive,
            "{state:?}"
        );
    }
}

#[test]
#[serial]
fn passive_preview_sync_ignores_one_frame_toast_geometry() {
    // The handlers draw one frame with a transient toast whose bottom bar makes the output
    // rect a row shorter for that frame only. The passive sync must not chase it:
    // pre-debounce it resized the agent's pane down and back ~30ms apart, and the double
    // SIGWINCH made bottom-anchored agent UIs jump as live mode opened.
    let mut env = create_test_env_with_sessions(1);
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");
    env.view.selected_session = Some(id.clone());
    // Steady state: pane already synced to the toast-free geometry.
    let synced = crate::tui::home::PassiveSynced {
        cols: 141,
        rows: 43,
        window_rows: 43,
        adopted_at: std::time::Instant::now(),
    };
    env.view.passive_pane_synced.insert(id.clone(), synced);

    // Toast frame: one row shorter. Armed only; the synced geometry (and
    // with it the real pane) must stay untouched.
    env.view.refresh_preview_cache_if_needed(141, 42);
    assert_eq!(env.view.preview_pane_pending, Some((id.clone(), 141, 42)));
    assert_eq!(env.view.passive_pane_synced.get(&id), Some(&synced));

    // Post-toast frame: back in sync; the transient arm is dropped so a
    // later real change still needs two consecutive sightings.
    env.view.refresh_preview_cache_if_needed(141, 43);
    assert_eq!(env.view.preview_pane_pending, None);
    assert_eq!(env.view.passive_pane_synced.get(&id), Some(&synced));
}

#[test]
#[serial]
fn fleet_reconcile_presizes_open_sessions_once_per_epoch() {
    let mut env = create_test_env_with_sessions(3);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 3);
    let selected = ids[0].clone();
    env.view.selected_session = Some(selected.clone());
    let inner = ratatui::layout::Rect::new(0, 0, 141, 45);

    // First sighting of a fleet geometry arms only; nothing reaches the
    // worker until the same geometry holds for a second refresh.
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_fleet_armed.is_some());
    assert!(env.view.passive_pane_queued.is_empty());

    // Second sighting queues every open session except the excluded
    // (selected) one.
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(!env.view.passive_pane_queued.contains_key(&selected));
    for id in &ids[1..] {
        assert!(
            env.view.passive_pane_queued.contains_key(id),
            "open session {id} must be handed to the worker"
        );
    }

    // The fixture sessions have no tmux panes, so the worker declines each intent, and once
    // the declines are adopted the same epoch must not re-queue them.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        env.view
            .reconcile_passive_fleet(inner, false, true, Some(&selected));
        if ids[1..]
            .iter()
            .all(|id| env.view.passive_pane_declined.contains_key(id))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "declined completions never arrived"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(
        ids[1..]
            .iter()
            .all(|id| !env.view.passive_pane_queued.contains_key(id)),
        "a declined geometry must not be retried within its epoch"
    );

    // A different fleet geometry is a new epoch: arming clears the
    // declines and the follow-up refresh retries each session once.
    let inner2 = ratatui::layout::Rect::new(0, 0, 120, 38);
    env.view
        .reconcile_passive_fleet(inner2, false, true, Some(&selected));
    assert!(env.view.passive_pane_declined.is_empty());
    env.view
        .reconcile_passive_fleet(inner2, false, true, Some(&selected));
    for id in &ids[1..] {
        assert!(
            env.view.passive_pane_queued.contains_key(id),
            "a new epoch must retry {id} once"
        );
    }

    // Moving the selection is not an epoch: the armed key is pure geometry, so switching the
    // excluded session must not re-arm, and the previously excluded one fires on the same
    // refresh.
    let armed_before = env.view.passive_fleet_armed.clone();
    env.view.selected_session = Some(ids[1].clone());
    env.view
        .reconcile_passive_fleet(inner2, false, true, Some(&ids[1]));
    assert_eq!(env.view.passive_fleet_armed, armed_before);
    assert!(
        env.view.passive_pane_queued.contains_key(&ids[0]),
        "the newly deselected session must be handed to the worker without re-arming"
    );
}

#[test]
#[serial]
fn fleet_reconcile_reasserts_after_external_resize() {
    let _cache_guard = crate::tmux::PaneMetaCacheGuard::capture();
    let mut env = create_test_env_with_sessions(2);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let selected = ids[0].clone();
    env.view.selected_session = Some(selected.clone());
    let inner = ratatui::layout::Rect::new(0, 0, 141, 45);
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));

    // Pretend ids[1]'s resize was applied at its wanted geometry, read back from the armed
    // epoch so the fixture can't drift from the real layout math.
    let (cols, rows) = env
        .view
        .passive_fleet_armed
        .as_ref()
        .and_then(|armed| armed.iter().find(|(id, ..)| id == &ids[1]))
        .map(|&(_, cols, rows)| (cols, rows))
        .expect("armed epoch covers ids[1]");
    env.view.passive_pane_synced.insert(
        ids[1].clone(),
        crate::tui::home::PassiveSynced {
            cols,
            rows,
            window_rows: rows,
            adopted_at: std::time::Instant::now(),
        },
    );
    let title = env.view.get_instance(&ids[1]).unwrap().title.clone();
    let name = crate::tmux::Session::resolve_name_for_display(&ids[1], &title);

    // A fresher observation MATCHING the applied size is not a
    // contradiction: the session stays in sync, nothing queued.
    crate::tmux::test_inject_pane_window_size(&name, (cols, rows));
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_pane_synced.contains_key(&ids[1]));
    assert!(!env.view.passive_pane_queued.contains_key(&ids[1]));

    // Another client resizes the window (external attach, web live
    // view): the contradicted entry is dropped and the pane re-asserted.
    crate::tmux::test_inject_pane_window_size(&name, (cols + 10, rows));
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(!env.view.passive_pane_synced.contains_key(&ids[1]));
    assert!(env.view.passive_pane_queued.contains_key(&ids[1]));
}

#[test]
#[serial]
fn stale_observation_published_after_adoption_does_not_invalidate() {
    // The cache boundary of the timestamp race: a `list-panes` that read the pane before our
    // resize can publish after its adoption. The snapshot's time is the observation instant,
    // captured pre-fork, so the pre-resize sizes must read as older than the adoption and
    // leave the synced entry alone. Re-stamping `cache.time` at publication turns this
    // test red.
    let _cache_guard = crate::tmux::PaneMetaCacheGuard::capture();
    let mut env = create_test_env_with_sessions(2);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let selected = ids[0].clone();
    env.view.selected_session = Some(selected.clone());
    let inner = ratatui::layout::Rect::new(0, 0, 141, 45);
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    let (cols, rows) = env
        .view
        .passive_fleet_armed
        .as_ref()
        .and_then(|armed| armed.iter().find(|(id, ..)| id == &ids[1]))
        .map(|&(_, cols, rows)| (cols, rows))
        .expect("armed epoch covers ids[1]");

    // The listing reads the pane's pre-resize size...
    let listed_at = std::time::Instant::now();
    // ...then our resize applies and is adopted...
    env.view.passive_pane_synced.insert(
        ids[1].clone(),
        crate::tui::home::PassiveSynced {
            cols,
            rows,
            window_rows: rows,
            adopted_at: listed_at + std::time::Duration::from_millis(2),
        },
    );
    // ...and only then does the stale listing get published.
    let title = env.view.get_instance(&ids[1]).unwrap().title.clone();
    let name = crate::tmux::Session::resolve_name_for_display(&ids[1], &title);
    crate::tmux::test_inject_pane_window_size_at(&name, (cols + 10, rows), listed_at);

    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(
        env.view.passive_pane_synced.contains_key(&ids[1]),
        "a pre-resize observation must not invalidate the adopted size"
    );
    assert!(!env.view.passive_pane_queued.contains_key(&ids[1]));
}

#[test]
#[serial]
fn fleet_reconcile_retries_expired_declines() {
    let mut env = create_test_env_with_sessions(2);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let selected = ids[0].clone();
    env.view.selected_session = Some(selected.clone());
    let inner = ratatui::layout::Rect::new(0, 0, 141, 45);
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    let want = env
        .view
        .passive_fleet_armed
        .as_ref()
        .and_then(|armed| armed.iter().find(|(id, ..)| id == &ids[1]))
        .map(|&(_, cols, rows)| (cols, rows))
        .expect("armed epoch covers ids[1]");

    // A decline older than the retry window reads as absent, so the session recovers once
    // its blocking attach or size owner may have gone, instead of staying parked until a
    // geometry change.
    let expired = std::time::Instant::now()
        .checked_sub(
            crate::tui::home::render::PASSIVE_DECLINE_RETRY + std::time::Duration::from_secs(1),
        )
        .expect("test clock predates the retry window");
    env.view
        .passive_pane_declined
        .insert(ids[1].clone(), (want, expired));
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_pane_queued.contains_key(&ids[1]));

    // A fresh decline parks it again.
    env.view.passive_pane_queued.clear();
    env.view
        .passive_pane_declined
        .insert(ids[1].clone(), (want, std::time::Instant::now()));
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(!env.view.passive_pane_queued.contains_key(&ids[1]));
}

#[test]
#[serial]
fn fleet_reconcile_is_single_tui_only() {
    // With two TUIs alive, each would treat the other's fleet resizes as external and
    // re-assert its own geometry, oscillating every open pane. The presence count gates the
    // whole fleet pass; only the selected-session sync stays on.
    let mut env = create_test_env_with_sessions(2);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let selected = ids[0].clone();
    env.view.selected_session = Some(selected.clone());
    let inner = ratatui::layout::Rect::new(0, 0, 141, 45);

    env.view.active_tui_count = 2;
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_fleet_armed.is_none());
    assert!(env.view.passive_pane_queued.is_empty());

    // Back down to one TUI: the fleet resumes on the usual two-sighting
    // debounce.
    env.view.active_tui_count = 1;
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_fleet_armed.is_some());
    env.view
        .reconcile_passive_fleet(inner, false, true, Some(&selected));
    assert!(env.view.passive_pane_queued.contains_key(&ids[1]));
}

#[test]
#[serial]
fn refresh_terminal_cache_overwrites_on_empty_capture() {
    // Counterpart to `refresh_preserves_cache_when_live_capture_fails`: only the agent path
    // carries the live-send kill switch, so the terminal path must overwrite to empty and
    // surface "session looks gone". The empty frame arrives through the mailbox, since the
    // worker forwards empties for terminal panes, and paint applies it without a fork.
    let mut env = create_test_env_with_sessions(1);
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has one session");
    env.view.selected_session = Some(id.clone());
    env.view.terminal_preview_cache.content = "stale terminal output".to_string();
    env.view.terminal_preview_cache.captured_lines = 1;
    env.view.terminal_preview_cache.dimensions = (10, 10);
    env.view.terminal_preview_cache.session_id = Some(id.clone());

    env.view
        .sync_preview_capture_worker(Some("aoe_test_missing_terminal".to_string()));
    if let Some(worker) = env.view.preview_capture_worker.as_ref() {
        worker.inject_frame_for_test(40, "");
    }

    env.view.refresh_terminal_preview_cache_if_needed(80, 24);

    assert_eq!(
        env.view.terminal_preview_cache.content, "",
        "terminal cache must overwrite stale content (no kill switch outside the agent path)"
    );
    assert_eq!(env.view.terminal_preview_cache.dimensions, (80, 24));
    assert_eq!(env.view.terminal_preview_cache.session_id, Some(id));
}

mod paste_splitting {
    //! `split_paste_for_live_send` decomposes a pasted string into
    //! tmux operations the live-send worker can actually deliver.
    //! Single-line pastes stay on the simple `Literal` + `Named("Tab")`
    //! path so raw shells and bracketed-paste-unaware agents keep
    //! working. Multi-line pastes are dispatched as one `TmuxKey::Paste`
    //! payload without escape markers; tmux delegates bracketed-paste
    //! handling to `paste-buffer -p`, so the agent sees one paste instead
    //! of one `Enter` per line.

    use crate::tui::home::input::split_paste_for_live_send;
    use crate::tui::home::live_send::TmuxKey;

    fn lit(s: &str) -> TmuxKey {
        TmuxKey::Literal(s.to_string())
    }
    fn named(name: &str) -> TmuxKey {
        TmuxKey::Named(name.to_string())
    }

    /// Expected shape for a multi-line paste: one `Paste` action
    /// carrying the payload verbatim. No bracketed-paste markers
    /// appear here on purpose. tmux adds them via `paste-buffer -p`
    /// only for panes that set DECSET 2004, so a raw shell or SQL
    /// REPL no longer receives markers it would render as literal
    /// `00~` / `01~` text. Interior newlines stay `\n`; tmux
    /// translates them to CR when it performs the paste.
    fn paste(body: &str) -> Vec<TmuxKey> {
        vec![TmuxKey::Paste(body.to_string())]
    }

    #[test]
    fn paste_shapes_are_normalized_and_dispatched() {
        let cases = [
            ("printable", "hello world", vec![lit("hello world")]),
            ("multiline", "first\nsecond", paste("first\nsecond")),
            ("trailing newline", "only line\n", paste("only line\n")),
            ("leading newline", "\nbody", paste("\nbody")),
            // Windows and legacy-Mac line endings normalize to LF in the
            // payload; tmux translates LF to CR while performing the paste.
            ("crlf to lf", "a\r\nb", paste("a\nb")),
            ("bare cr to lf", "a\rb", paste("a\nb")),
            (
                "single-line tab",
                "a\tb",
                vec![lit("a"), named("Tab"), lit("b")],
            ),
            ("multiline tab", "a\tb\nc", paste("a\tb\nc")),
            // BEL and ESC have no safe mapping and are dropped.
            (
                "single-line control bytes",
                "a\x07b\x1bc",
                vec![lit("a"), lit("b"), lit("c")],
            ),
            ("multiline control bytes", "a\x07b\x1bc\nd", paste("abc\nd")),
            (
                "drag-select multiline",
                "alpha beta\nsecond line\nthird",
                paste("alpha beta\nsecond line\nthird"),
            ),
            ("multiline utf8", "café\n🚀", paste("café\n🚀")),
        ];

        for (name, input, expected) in cases {
            assert_eq!(split_paste_for_live_send(input), expected, "{name}");
        }
    }

    #[test]
    fn empty_paste_is_empty() {
        // An empty paste emits nothing at all: an empty tmux paste
        // would still flash through some agents' paste handlers.
        assert!(split_paste_for_live_send("").is_empty());
    }
}

/// Leader `t` re-enters live send on the other half of the agent/terminal pair, through
/// the same `EnterLiveSend` action as a fresh entry, and only a plain `t` counts.
#[test]
#[serial]
fn leader_t_swaps_live_target_between_agent_and_terminal() {
    use crate::tui::home::live_send::{parse_chord, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    let cases = [
        (
            "agent to terminal",
            LiveSendTarget::Agent,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Terminal),
        ),
        (
            "terminal to agent",
            LiveSendTarget::Terminal,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Agent),
        ),
        (
            "container to agent",
            LiveSendTarget::ContainerTerminal,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Agent),
        ),
        (
            "tool to terminal",
            LiveSendTarget::Tool("lazygit".into()),
            KeyModifiers::NONE,
            Some(LiveSendTarget::Terminal),
        ),
        (
            "modified t is not the swap",
            LiveSendTarget::Agent,
            KeyModifiers::CONTROL,
            None,
        ),
    ];
    for (name, from, modifiers, expected) in cases {
        let state = env.view.live_send.as_mut().expect("live");
        state.target = from;
        state.leader = parse_chord("C-b");
        env.view.pending_live_send_target = LiveSendTarget::Agent;
        let view_before = env.view.view_mode.clone();

        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            None,
        );
        let action = env
            .view
            .handle_key(KeyEvent::new(KeyCode::Char('t'), modifiers), None);

        match expected {
            Some(target) => {
                assert!(
                    matches!(&action, Some(Action::EnterLiveSend(sid)) if *sid == id),
                    "{name}: {action:?}"
                );
                assert_eq!(env.view.pending_live_send_target, target, "{name}");
            }
            None => assert!(action.is_none(), "{name}: {action:?}"),
        }
        assert!(
            env.view.live_send.is_some(),
            "{name}: live mode must survive"
        );
        assert_eq!(
            env.view.view_mode, view_before,
            "{name}: the view follows only once prepare_live_send succeeds"
        );
    }
}

#[test]
fn tool_admission_rejects_reserved_rows_and_uses_fresh_configuration() {
    use std::process::Command;
    if std::env::var_os("AOE_TEST_TOOL_ADMISSION_CHILD").is_none() {
        if !Command::new("tmux")
            .arg("-V")
            .status()
            .is_ok_and(|status| status.success())
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let home = TempDir::new().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tui::home::tests::live_send_mode::tool_admission_rejects_reserved_rows_and_uses_fresh_configuration", "--nocapture"])
            .env("AOE_TEST_TOOL_ADMISSION_CHILD", "1")
            .env("AOE_TMUX_SOCKET", home.path().join("tmux.sock"))
            .env("HOME", home.path())
            .env("SHELL", "/bin/sh")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut env = create_test_env_empty();
    let project = env._temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut instance = Instance::new("tool admission", project.to_str().unwrap());
    instance.source_profile = "test".into();
    let id = instance.id.clone();
    env.view.add_instance(instance.clone());
    let storage = Storage::open_unwatched("test").unwrap();
    instance
        .try_acquire_lifecycle_reservation(
            LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )
        .unwrap();
    storage
        .update(|rows, _| {
            rows.push(instance.clone());
            Ok(())
        })
        .unwrap();
    let stale_marker = project.join("stale-command");
    let fresh_marker = project.join("fresh-command");
    env.view.tool_configs.insert(
        "probe".into(),
        crate::session::config::ToolSessionConfig {
            command: format!(
                "printf stale > {}; exec sleep 120",
                crate::session::environment::shell_escape(&stale_marker.to_string_lossy())
            ),
            ..Default::default()
        },
    );
    crate::session::config::update_config(|config| {
        config.tools.insert(
            "probe".into(),
            crate::session::config::ToolSessionConfig {
                command: format!(
                    "printf fresh > {}; exec sleep 120",
                    crate::session::environment::shell_escape(&fresh_marker.to_string_lossy())
                ),
                ..Default::default()
            },
        );
    })
    .unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let name = crate::tmux::ToolSession::generate_name(&id, &instance.title, "probe");
    let _tool = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
    // The daemon prepares panes through `start_tool_with_size_in`, so the
    // reservation guard is asserted on that entry point.
    let mut reserved = env.view.get_instance(&id).cloned().expect("instance");
    assert!(
        reserved
            .start_tool_with_size_in("probe", None, &storage, None, None)
            .is_err(),
        "a reserved purge admitted a tool"
    );
    assert!(!crate::tmux::Session::from_name(&name).exists());
    storage
        .update(|rows, _| {
            rows[0].lifecycle_reservation = None;
            Ok(())
        })
        .unwrap();
    let mut released = env.view.get_instance(&id).cloned().expect("instance");
    released
        .start_tool_with_size_in("probe", None, &storage, None, None)
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !fresh_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the freshly configured command did not run"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(fresh_marker).unwrap(), b"fresh");
    assert!(
        !stale_marker.exists(),
        "the cached command ran instead of durable configuration"
    );
}

/// Tab on a structured row takes the same activation as Enter, so the System
/// Health takeover cannot stay painted over the view Tab just focused: the
/// next key must reach the composer, not a panel still on screen.
#[test]
#[serial]
fn tab_on_a_structured_row_dismisses_the_system_health_panel() {
    let mut inst = Instance::new("acp", "/tmp/acp");
    inst.view = crate::session::View::Structured;
    let mut env = seeded_env(test_home(), &[inst.clone()], true);
    env.view.select_session_by_id(&inst.id);
    env.view.view_mode = ViewMode::Structured;
    env.view.system_health_open = true;

    let action = env
        .view
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), None);

    assert!(
        matches!(&action, Some(Action::OpenStructuredView(id)) if id == &inst.id),
        "Tab on a structured row opens its view, got {action:?}"
    );
    assert!(
        !env.view.system_health_open,
        "the health takeover must not cover the composer the press focuses"
    );
}

/// A session with a send preparing for its agent: the Daemon's snapshot applied, native
/// interaction held open by the returned driver, and `message` submitted to `ids[0]`.
fn a_pending_send(
    sessions: usize,
    message: &str,
) -> (
    TestEnv,
    impl FnMut(
        Result<crate::daemon::RuntimeCursor, String>,
        Option<crate::daemon::TerminalTarget>,
    ) -> Option<crate::tui::session_feed::SessionRequest>,
    Vec<String>,
) {
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(sessions);
    let native = env.view.session_feed.engagement_native_driver_for_test();
    let ids: Vec<String> = (0..sessions)
        .map(|i| env.view.instance_at(i).id.clone())
        .collect();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &ids[0], "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&ids[0]);
    assert!(env.view.send_drafts.is_empty());
    env.view
        .prepare_send_target(&ids[0], LiveSendTarget::Agent, message.into(), None)
        .expect("the send prepares");
    assert!(env.view.info_dialog.is_none());
    (env, native, ids)
}

/// Opens the send dialog for `id` as m does, adds `typed`, and returns what Enter sends.
fn send_from_dialog(env: &mut TestEnv, id: &str, typed: &str) -> Option<Action> {
    use crate::tui::home::live_send::LiveSendTarget;
    env.view
        .open_send_dialog_for(id.to_owned(), id, LiveSendTarget::Agent, None);
    env.view
        .send_message_dialog
        .as_mut()
        .expect("the send dialog opens")
        .handle_paste(typed);
    env.view.handle_key(key(KeyCode::Enter), None)
}

#[test]
#[serial]
fn recovered_send_keeps_the_draft_when_the_agent_changes_before_delivery() {
    use crate::tui::session_feed::{NativeLease, RecoveryPane};

    let mut env = create_test_env_with_sessions(1);
    let _native = env.view.session_feed.engagement_native_driver_for_test();
    let inst = env.view.instance_at(0);
    let id = inst.id.clone();
    let receipt = RecoveryPane {
        generation: inst.lifecycle_generation,
        identity: crate::tmux::test_helpers::test_agent_identity("%42"),
    };
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows[0].lifecycle_generation += 1;
            Ok(())
        })
        .unwrap();
    env.view.finish_send(
        &id,
        "unused",
        crate::tui::home::live_send::LiveSendTarget::Agent,
        "hello",
        &NativeLease::valid_for_test(),
        Some(&receipt),
    );
    assert_reopens_with_hello(
        &mut env,
        &id,
        "replaced agent",
        "The agent changed before the message was sent. Try again.",
        false,
    );
}

/// A send refused before or at delivery, or dropped by something the person didn't do, keeps
/// its text: once the refusal is dismissed, the send dialog reopens for the same session with
/// that text, and Enter sends it again. A trashed row's refusal is the end instead.
#[test]
#[serial]
fn a_refused_send_keeps_its_text() {
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::send::{NATIVE_UNAVAILABLE, SESSION_GONE, TRASH_READ_ONLY};
    #[derive(Clone, Copy)]
    enum Refused {
        /// `deliver_to_live_pane` refused, such as for a person's draft.
        AtDelivery,
        /// The row is archived when the receipt arrives.
        StartBlocked,
        /// The row is gone when the receipt arrives.
        SessionGone,
        /// The stored row is gone, so the input lock refuses.
        InputLock,
        /// The pane preparation at submit refuses a trashed row.
        Prepare,
        /// The Daemon refuses the agent preparation for an archived row.
        Daemon,
        /// The command channel closed before the receipt was handled.
        NativeAtReceipt,
        /// The receipt's lease was issued under a native grant that has since changed.
        RevokedAtReceipt,
        /// Native interaction ends while the pane is still preparing.
        NativeWhilePreparing,
        /// The native grant changes while the pane is still preparing.
        RevokedWhilePreparing,
        /// The Daemon disconnects while the pane is still preparing.
        DisconnectedWhilePreparing,
        /// The row is trashed while the pane is still preparing.
        TrashedWhilePreparing,
        /// The selected row is trashed while preparing, through the read-only enforcement.
        SelectedTrashedWhilePreparing,
        /// The row is gone while the pane is still preparing.
        GoneWhilePreparing,
        /// A dialog the person didn't open is on screen while the pane is still preparing.
        InfoDialogShowing,
        /// "Reload Failed" is on screen when the send is refused, then clears itself on
        /// recovery; another session's send is refused meanwhile.
        ReloadFailedShowing,
        /// A paste opens this session's send dialog behind the refusal.
        SendDialogOpenedBehind,
        /// Another session's send dialog is opened behind the refusal.
        OtherSendDialogOpenedBehind,
        /// A paste opens this session's send dialog while the pane prepares, and the native
        /// grant changes before the next reconcile, so the send is refused under that dialog.
        SendDialogOpenedBefore,
        /// "Reload Failed" is on screen when a trashed row's send is refused, so no draft holds
        /// its text when the dialog clears on recovery.
        ReloadFailedShowingTrashed,
        /// The row is trashed and restored while the refusal is on screen.
        TrashedAndRestoredUnderTheRefusal,
    }
    for (case, refused, refusal) in [
        (
            "at-delivery",
            Refused::AtDelivery,
            "The agent's input box holds text someone typed",
        ),
        (
            "start-blocked",
            Refused::StartBlocked,
            &*crate::session::StartBlocked::Archived.to_string(),
        ),
        ("session-gone", Refused::SessionGone, SESSION_GONE),
        ("input-lock", Refused::InputLock, "session no longer exists"),
        ("prepare", Refused::Prepare, TRASH_READ_ONLY),
        (
            "daemon",
            Refused::Daemon,
            &*crate::session::StartBlocked::Archived.to_string(),
        ),
        (
            "native-unavailable-at-receipt",
            Refused::NativeAtReceipt,
            NATIVE_UNAVAILABLE,
        ),
        (
            "revoked-at-receipt",
            Refused::RevokedAtReceipt,
            NATIVE_UNAVAILABLE,
        ),
        (
            "native-drops-while-preparing",
            Refused::NativeWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "revoked-while-preparing",
            Refused::RevokedWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "daemon-disconnects-while-preparing",
            Refused::DisconnectedWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "row-trashed-while-preparing",
            Refused::TrashedWhilePreparing,
            TRASH_READ_ONLY,
        ),
        (
            "selected-row-trashed-while-preparing",
            Refused::SelectedTrashedWhilePreparing,
            TRASH_READ_ONLY,
        ),
        (
            "row-gone-while-preparing",
            Refused::GoneWhilePreparing,
            SESSION_GONE,
        ),
        (
            "info-dialog-already-showing",
            Refused::InfoDialogShowing,
            "An unrelated error",
        ),
        (
            "reload-failed-showing",
            Refused::ReloadFailedShowing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "send-dialog-opened-behind-the-refusal",
            Refused::SendDialogOpenedBehind,
            NATIVE_UNAVAILABLE,
        ),
        (
            "other-send-dialog-opened-behind-the-refusal",
            Refused::OtherSendDialogOpenedBehind,
            NATIVE_UNAVAILABLE,
        ),
        (
            "send-dialog-opened-before-the-refusal",
            Refused::SendDialogOpenedBefore,
            NATIVE_UNAVAILABLE,
        ),
        (
            "reload-failed-showing-trashed",
            Refused::ReloadFailedShowingTrashed,
            TRASH_READ_ONLY,
        ),
        (
            "trashed-and-restored-under-the-refusal",
            Refused::TrashedAndRestoredUnderTheRefusal,
            NATIVE_UNAVAILABLE,
        ),
    ] {
        let preparing = matches!(
            refused,
            Refused::NativeWhilePreparing
                | Refused::RevokedWhilePreparing
                | Refused::DisconnectedWhilePreparing
                | Refused::TrashedWhilePreparing
                | Refused::SelectedTrashedWhilePreparing
                | Refused::GoneWhilePreparing
                | Refused::InfoDialogShowing
                | Refused::ReloadFailedShowing
                | Refused::SendDialogOpenedBehind
                | Refused::OtherSendDialogOpenedBehind
                | Refused::SendDialogOpenedBefore
                | Refused::ReloadFailedShowingTrashed
                | Refused::TrashedAndRestoredUnderTheRefusal
        );
        if preparing {
            let sessions = if matches!(
                refused,
                Refused::ReloadFailedShowing | Refused::OtherSendDialogOpenedBehind
            ) {
                2
            } else {
                1
            };
            let (mut env, native, ids) = a_pending_send(sessions, "hello");
            let id = ids[0].clone();
            let trashed = |row: &mut Instance| row.trashed_at = Some(crate::time::Timestamp::now());
            match refused {
                Refused::NativeWhilePreparing => {
                    drop(native);
                    env.view.apply_session_feed();
                }
                Refused::RevokedWhilePreparing => {
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::DisconnectedWhilePreparing => {
                    env.view.set_sidebar_source(
                        crate::tui::session_feed::SidebarSource::Disconnected,
                        Some("connect ECONNREFUSED"),
                    );
                }
                Refused::TrashedWhilePreparing => {
                    env.view.mutate_instance(&id, trashed);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::SelectedTrashedWhilePreparing => {
                    env.view.mutate_instance(&id, trashed);
                    env.view.enforce_trash_read_only();
                }
                Refused::GoneWhilePreparing => {
                    env.view.instances.shift_remove(&id);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::InfoDialogShowing => {
                    env.view.info_dialog = Some(InfoDialog::new("Error", refusal));
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::SendDialogOpenedBehind
                | Refused::OtherSendDialogOpenedBehind
                | Refused::SendDialogOpenedBefore => {
                    // handle_paste isn't gated on the info dialog and doesn't reconcile; its
                    // Agent route needs a live pane, so open the dialog the way it would.
                    let (owner, paste) = match refused {
                        Refused::OtherSendDialogOpenedBehind => (ids[1].clone(), "x"),
                        _ => (id.clone(), "more"),
                    };
                    let open = |env: &mut TestEnv| {
                        env.view.open_send_dialog_for(
                            owner.clone(),
                            &owner,
                            LiveSendTarget::Agent,
                            Some(paste),
                        )
                    };
                    let before = matches!(refused, Refused::SendDialogOpenedBefore);
                    if before {
                        open(&mut env);
                    }
                    // The revoke is checked before the open dialog would supersede the send.
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(env.view.info_dialog.is_some(), "{case}: the refusal shows");
                    if !before {
                        open(&mut env);
                    }
                    let _ = env.view.handle_key(key(KeyCode::Enter), None);
                    assert!(
                        env.view.info_dialog.is_none(),
                        "{case}: the refusal is dismissed"
                    );
                    let expected = if owner == id { "hello\nmore" } else { "x" };
                    assert_eq!(
                        env.view.handle_key(key(KeyCode::Enter), None),
                        Some(Action::SendMessage(owner.clone(), expected.into())),
                        "{case}: the open dialog kept its text, once"
                    );
                    if owner != id {
                        assert_eq!(
                            send_from_dialog(&mut env, &id, ""),
                            Some(Action::SendMessage(id.clone(), "hello".into())),
                            "{case}: the refused text is its session's draft"
                        );
                    }
                    continue;
                }
                Refused::ReloadFailedShowing => {
                    let other = ids[1].clone();
                    env.view.info_dialog = Some(InfoDialog::new(
                        super::super::watchers::RELOAD_FAILED_TITLE,
                        "x",
                    ));
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    // A second refusal replaces the first one waiting under the dialog.
                    env.view
                        .refuse_send(&other, LiveSendTarget::Agent, "two", "second", refusal);
                    assert!(env.view.try_clear_recovered_reload_dialog(), "{case}");
                    assert!(env.view.info_dialog.is_none(), "{case}");
                    assert!(env.view.send_message_dialog.is_none(), "{case}");
                    assert!(
                        env.view.refused_send.is_none(),
                        "{case}: nothing waits to reopen later"
                    );
                    assert!(
                        env.view
                            .status_flash_text()
                            .is_some_and(|text| text.contains("wasn't sent")),
                        "{case}: the flash says the send failed"
                    );
                    for (session, text) in [(&id, "hello"), (&other, "second")] {
                        assert_eq!(
                            send_from_dialog(&mut env, session, ""),
                            Some(Action::SendMessage(session.clone(), text.into())),
                            "{case}: both refused texts are their sessions' drafts"
                        );
                    }
                    continue;
                }
                Refused::ReloadFailedShowingTrashed => {
                    env.view.info_dialog = Some(InfoDialog::new(
                        super::super::watchers::RELOAD_FAILED_TITLE,
                        "x",
                    ));
                    env.view.mutate_instance(&id, trashed);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(
                        env.view.send_drafts.is_empty(),
                        "{case}: a trashed row keeps no draft"
                    );
                    assert!(env.view.try_clear_recovered_reload_dialog(), "{case}");
                    assert!(
                        !env.view
                            .status_flash_text()
                            .is_some_and(|text| text.contains("draft")),
                        "{case}: nothing claims a draft"
                    );
                    assert_refusal_is_the_end(&mut env, case, refusal);
                    continue;
                }
                Refused::TrashedAndRestoredUnderTheRefusal => {
                    use crate::tui::session_feed::SessionFeedResult;
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(env.view.info_dialog.is_some(), "{case}: the refusal shows");
                    for trash in [true, false] {
                        let SessionFeedResult::Snapshot(mut snapshot) =
                            super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                        else {
                            unreachable!()
                        };
                        let next = std::sync::Arc::make_mut(&mut snapshot);
                        next.contents.sessions[0].trashed_at =
                            trash.then(|| crate::time::Timestamp::now().to_rfc3339());
                        next.contents.sessions[0].lifecycle_generation += 1;
                        env.view
                            .session_feed
                            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                        env.view.apply_session_feed();
                    }
                    assert!(
                        env.view
                            .get_instance(&id)
                            .is_some_and(|row| !row.is_trashed()),
                        "{case}: the row is restored"
                    );
                    assert!(
                        env.view.send_drafts.is_empty(),
                        "{case}: trash took the draft"
                    );
                    let _ = env.view.handle_key(key(KeyCode::Enter), None);
                    assert!(env.view.info_dialog.is_none(), "{case}");
                    assert!(
                        env.view.send_message_dialog.is_none(),
                        "{case}: the trashed text doesn't come back"
                    );
                    continue;
                }
                _ => unreachable!(),
            }
            // Dropping the driver drops the queued preparation unanswered, so its outcome is unknown.
            let unknown = matches!(refused, Refused::NativeWhilePreparing);
            if matches!(
                refused,
                Refused::TrashedWhilePreparing | Refused::SelectedTrashedWhilePreparing
            ) {
                assert_refusal_is_the_end(&mut env, case, refusal);
            } else {
                assert_reopens_with_hello(&mut env, &id, case, refusal, unknown);
            }
            continue;
        }
        // The Daemon's refusal needs a stored row its snapshot can carry.
        let mut env = match refused {
            Refused::Daemon => create_test_env_with_sessions(1),
            _ => create_test_env_empty(),
        };
        // Keeps the command channel open, so native interaction is available.
        let mut native = env.view.session_feed.engagement_native_driver_for_test();
        let mut inst = Instance::new("session-one", "/tmp/test");
        let id = match refused {
            Refused::Daemon => env.view.instance_at(0).id.clone(),
            _ => inst.id.clone(),
        };
        match refused {
            Refused::StartBlocked => inst.archived_at = Some(crate::time::Timestamp::now()),
            Refused::Prepare => inst.trashed_at = Some(crate::time::Timestamp::now()),
            _ => {}
        }
        if !matches!(refused, Refused::SessionGone | Refused::Daemon) {
            env.view.add_instance(inst);
        }
        let lease = match refused {
            Refused::RevokedAtReceipt => {
                let lease = env.view.session_feed.native_lease_for_test();
                env.view.session_feed.suspend_for_dashboard();
                assert!(lease.revoked(), "{case}");
                lease
            }
            _ => crate::tui::session_feed::NativeLease::valid_for_test(),
        };
        match refused {
            Refused::AtDelivery => {
                env.view
                    .refuse_send(&id, LiveSendTarget::Agent, "session-one", "hello", refusal)
            }
            Refused::Prepare => {
                let prepared =
                    env.view
                        .prepare_send_target(&id, LiveSendTarget::Agent, "hello".into(), None);
                assert!(prepared.is_err(), "{case}: prepared");
            }
            Refused::Daemon => {
                // Expanded, so the archived row can be selected.
                env.view.archived_section_collapsed = false;
                let snapshot = super::session_feed_tests::archived_daemon_snapshot(&env.view, &id);
                env.view.session_feed.publish_for_test(snapshot);
                env.view.apply_session_feed();
                assert!(env
                    .view
                    .get_instance(&id)
                    .is_some_and(|row| row.is_archived()));
                env.view.select_session_by_id(&id);
                env.view
                    .prepare_send_target(&id, LiveSendTarget::Agent, "hello".into(), None)
                    .expect("an archived row passes the local checks");
                assert!(env.view.info_dialog.is_none(), "{case}: refused locally");
                let target = crate::daemon::TerminalTarget {
                    tmux_session: "unused".into(),
                    status: crate::daemon::TerminalTargetStatus::Alive,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                };
                assert!(
                    native(Err(refusal.into()), Some(target)).is_some(),
                    "{case}: no preparation was submitted"
                );
                env.view.apply_session_feed();
                assert!(env.view.take_native_attachment().is_none(), "{case}");
            }
            Refused::NativeAtReceipt => {
                drop(native);
                env.view
                    .finish_send(&id, "unused", LiveSendTarget::Agent, "hello", &lease, None);
            }
            _ => env
                .view
                .finish_send(&id, "unused", LiveSendTarget::Agent, "hello", &lease, None),
        }
        if matches!(refused, Refused::SessionGone) {
            assert!(
                env.view.send_drafts.is_empty(),
                "{case}: a row that is gone keeps no draft"
            );
        }
        if matches!(refused, Refused::Prepare) {
            assert_refusal_is_the_end(&mut env, case, refusal);
        } else {
            assert_reopens_with_hello(&mut env, &id, case, refusal, false);
        }
    }
}

/// A trashed row is read-only, so its refusal is the end: dismissing it reopens no send dialog.
fn assert_refusal_is_the_end(env: &mut TestEnv, case: &str, refusal: &str) {
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.message()),
        Some(refusal),
        "{case}: the refusal shows"
    );
    let _ = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.info_dialog.is_none(), "{case}");
    assert!(
        env.view.send_message_dialog.is_none(),
        "{case}: no send dialog reopens for a read-only row"
    );
    assert!(env.view.refused_send.is_none(), "{case}");
    assert!(
        env.view.send_drafts.is_empty(),
        "{case}: a read-only row keeps no draft"
    );
}

/// The refusal shows over a waiting send dialog, and dismissing it reopens the dialog with
/// "hello" for `id`, which Enter sends again. With `unknown`, the send's preparation has an
/// unknown outcome, whose confirmation takes the first Enter; unlocking it leaves the dialog.
fn assert_reopens_with_hello(
    env: &mut TestEnv,
    id: &str,
    case: &str,
    refusal: &str,
    unknown: bool,
) {
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.message()),
        Some(refusal),
        "{case}: the refusal shows"
    );
    assert!(
        env.view.send_message_dialog.is_none(),
        "{case}: the send dialog waits under the refusal"
    );
    let _ = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.info_dialog.is_none(), "{case}");
    assert!(
        env.view.send_message_dialog.is_some(),
        "{case}: the send dialog reopens"
    );
    let confirm = |env: &TestEnv| {
        env.view
            .confirm_dialog
            .as_ref()
            .map(|dialog| dialog.action().to_owned())
    };
    if unknown {
        assert_eq!(
            confirm(env).as_deref(),
            Some("resolve_indeterminate"),
            "{case}: the preparation's unknown outcome asks to be resolved"
        );
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(id),
            "{case}"
        );
        assert!(
            env.view.handle_key(key(KeyCode::Enter), None).is_none(),
            "{case}: Unlock"
        );
        assert!(
            env.view.pending_indeterminate_resolution.is_none(),
            "{case}: unlocked"
        );
        assert!(
            env.view
                .send_message_dialog
                .as_ref()
                .is_some_and(|dialog| !dialog.is_empty()),
            "{case}: the send dialog keeps its text"
        );
    }
    assert_eq!(confirm(env), None, "{case}");
    let resent = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        matches!(&resent, Some(Action::SendMessage(session, message)) if session == id && message == "hello"),
        "{case}: {resent:?}"
    );
}

/// A send the person's own action supersedes keeps its text without a dialog: the next send
/// dialog for that session opens with it, and one already open for it receives it too.
#[test]
#[serial]
fn a_superseded_send_keeps_its_text_as_a_draft() {
    use crate::tui::home::live_send::LiveSendTarget;
    #[derive(Clone, Copy)]
    enum By {
        SelectingAnotherRow,
        Esc,
        TogglingTheView,
        TogglingTheTerminalMode,
        SwitchingTheProfile,
        StartingAnotherPreparation,
        OpeningTheSendDialogAgain,
        TypingInTheSendDialogAgain,
        TypingAfterAMultiLineSend,
        TypingThenMovingTheCursor,
    }
    for (case, by, sent_text) in [
        ("select-another-row", By::SelectingAnotherRow, "hello"),
        ("esc", By::Esc, "hello"),
        ("toggle-view", By::TogglingTheView, "hello"),
        ("toggle-terminal-mode", By::TogglingTheTerminalMode, "hello"),
        ("switch-profile", By::SwitchingTheProfile, "hello"),
        (
            "another-preparation",
            By::StartingAnotherPreparation,
            "hello",
        ),
        ("send-dialog-again", By::OpeningTheSendDialogAgain, "hello"),
        // The old text goes on the line above what was typed, and the cursor stays at the end
        // of the typing, so the next keystroke ("!") lands there.
        (
            "send-dialog-again-after-typing",
            By::TypingInTheSendDialogAgain,
            "hello\nmore!",
        ),
        // The cursor moves down by every line the old text adds, not by one.
        (
            "send-dialog-again-after-typing-multi-line",
            By::TypingAfterAMultiLineSend,
            "hello\nworld\nmore!",
        ),
        // The cursor stays inside the typing, not just at its end.
        (
            "send-dialog-again-cursor-inside-typing",
            By::TypingThenMovingTheCursor,
            "hello\nmo!re",
        ),
    ] {
        let typed = matches!(
            by,
            By::TypingInTheSendDialogAgain
                | By::TypingAfterAMultiLineSend
                | By::TypingThenMovingTheCursor
        );
        let old = if matches!(by, By::TypingAfterAMultiLineSend) {
            "hello\nworld"
        } else {
            "hello"
        };
        let (mut env, _native, ids) = a_pending_send(2, old);
        let id = ids[0].clone();
        match by {
            By::SelectingAnotherRow => env.view.select_session_by_id(&ids[1]),
            By::Esc => {
                let _ = env.view.handle_key(key(KeyCode::Esc), None);
            }
            By::TogglingTheView => env.view.view_mode = ViewMode::Terminal,
            By::TogglingTheTerminalMode => env.view.toggle_terminal_mode(&id),
            By::SwitchingTheProfile => {
                let _ = env.view.switch_profile(Some("other".into()));
            }
            By::StartingAnotherPreparation => {
                let _ = env
                    .view
                    .prepare_live_send_target(&id, LiveSendTarget::Agent, None);
            }
            By::OpeningTheSendDialogAgain
            | By::TypingInTheSendDialogAgain
            | By::TypingAfterAMultiLineSend
            | By::TypingThenMovingTheCursor => {
                env.view
                    .open_send_dialog_for(id.clone(), &id, LiveSendTarget::Agent, None);
                if typed {
                    let dialog = env.view.send_message_dialog.as_mut().expect("open");
                    dialog.handle_paste("more");
                    if matches!(by, By::TypingThenMovingTheCursor) {
                        for _ in 0..2 {
                            let _ = dialog.handle_key(key(KeyCode::Left));
                        }
                    }
                }
            }
        }
        env.view.reconcile_native_attachment();
        assert!(
            env.view.info_dialog.is_none(),
            "{case}: a superseded send shows nothing"
        );
        let sent = if typed || matches!(by, By::OpeningTheSendDialogAgain) {
            assert_eq!(
                env.view
                    .send_drafts
                    .get(&(id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some(old),
                "{case}: the open dialog took the text, and it is the draft too"
            );
            if typed {
                let dialog = env.view.send_message_dialog.as_mut().expect("open");
                dialog.handle_paste("!");
            } else {
                assert!(
                    env.view
                        .send_message_dialog
                        .as_ref()
                        .is_some_and(|dialog| !dialog.is_empty()),
                    "{case}: the open dialog holds the text"
                );
                // Esc closes the dialog; the draft brings the text back.
                let _ = env.view.handle_key(key(KeyCode::Esc), None);
                assert!(env.view.send_message_dialog.is_none(), "{case}");
                env.view
                    .open_send_dialog_for(id.clone(), &id, LiveSendTarget::Agent, None);
            }
            env.view.handle_key(key(KeyCode::Enter), None)
        } else {
            assert_eq!(
                env.view
                    .send_drafts
                    .get(&(id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some("hello"),
                "{case}: the text is the session's draft"
            );
            send_from_dialog(&mut env, &id, "")
        };
        assert!(
            matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == sent_text),
            "{case}: {sent:?}"
        );
    }
}

/// A session's send draft is its own: another session's dialog opens without it, a submitted
/// send takes it (so a delivered one leaves none, and a superseded one puts it back once), and
/// it goes when the row is trashed or purged, not when another profile is shown. A paste that
/// opens the dialog goes on the line after the draft.
#[test]
#[serial]
fn a_send_draft_belongs_to_its_session_until_sent() {
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::session_feed::SessionFeedResult;
    for case in [
        "another-session",
        "submitted",
        "paste-opener",
        "row-trashed",
        "row-purged",
        "row-in-another-profile",
    ] {
        let (mut env, mut native, ids) = a_pending_send(2, "hello");
        let (id, other) = (ids[0].clone(), ids[1].clone());
        env.view.select_session_by_id(&other);
        env.view.reconcile_native_attachment();
        let draft_key = (id.clone(), LiveSendTarget::Agent);
        assert!(env.view.send_drafts.contains_key(&draft_key), "{case}");
        let typed_only = |sent: &Option<Action>, to: &str| matches!(sent, Some(Action::SendMessage(session, message)) if session == to && message == "x");
        match case {
            "another-session" => {
                let sent = send_from_dialog(&mut env, &other, "x");
                assert!(typed_only(&sent, &other), "{case}: {sent:?}");
                let sent = send_from_dialog(&mut env, &id, "");
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "hello"),
                    "{case}: {sent:?}"
                );
            }
            "submitted" => {
                let sent = send_from_dialog(&mut env, &id, "");
                let Some(Action::SendMessage(_, message)) = sent else {
                    panic!("{case}: {sent:?}");
                };
                // The superseded preparation stays pending until the runtime answers it and a
                // snapshot at that cursor applies; a resend before then is refused, text kept.
                let SessionFeedResult::Snapshot(snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let target = crate::daemon::TerminalTarget {
                    tmux_session: "unused".into(),
                    status: crate::daemon::TerminalTargetStatus::Alive,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                };
                assert!(
                    native(Ok(snapshot.cursor.clone()), Some(target)).is_some(),
                    "{case}: the first preparation was pending"
                );
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    !env.view.session_feed.any_pending(),
                    "{case}: answered and settled"
                );
                env.view.select_session_by_id(&id);
                env.view
                    .prepare_send_target(&id, LiveSendTarget::Agent, message, None)
                    .expect("the resend prepares");
                assert!(
                    env.view.send_drafts.is_empty(),
                    "{case}: the submitted send took the draft"
                );
                env.view.select_session_by_id(&other);
                env.view.reconcile_native_attachment();
                assert_eq!(
                    env.view.send_drafts.get(&draft_key).map(String::as_str),
                    Some("hello"),
                    "{case}: superseded again, the text comes back once"
                );
            }
            "paste-opener" => {
                // Terminal view: an Agent paste needs a live tmux pane to resolve a target,
                // and unit tests have none. The draft is the terminal pane's.
                env.view.view_mode = ViewMode::Terminal;
                env.view.select_session_by_id(&id);
                env.view
                    .send_drafts
                    .insert((id.clone(), LiveSendTarget::Terminal), "term".into());
                env.view.handle_paste("status?");
                assert_eq!(
                    (
                        env.view.pending_send_session.as_deref(),
                        &env.view.pending_send_target
                    ),
                    (Some(id.as_str()), &LiveSendTarget::Terminal),
                    "{case}: the paste opens the selected session's dialog"
                );
                let sent = env.view.handle_key(key(KeyCode::Enter), None);
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "term\nstatus?"),
                    "{case}: {sent:?}"
                );
            }
            "row-trashed" | "row-purged" => {
                let SessionFeedResult::Snapshot(mut snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let next = std::sync::Arc::make_mut(&mut snapshot);
                if case == "row-trashed" {
                    next.contents.sessions[0].trashed_at =
                        Some(crate::time::Timestamp::now().to_rfc3339());
                    next.contents.sessions[0].lifecycle_generation += 1;
                } else {
                    next.contents.sessions.retain(|row| row.id != id);
                }
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    !env.view.send_drafts.contains_key(&draft_key),
                    "{case}: the draft goes with the row"
                );
                let sent = send_from_dialog(&mut env, &id, "x");
                assert!(typed_only(&sent, &id), "{case}: {sent:?}");
            }
            "row-in-another-profile" => {
                let SessionFeedResult::Snapshot(mut snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let rows = snapshot.contents.sessions.clone();
                let next = std::sync::Arc::make_mut(&mut snapshot);
                next.contents.sessions[0].profile = "elsewhere".into();
                env.view.active_profile = Some(next.contents.sessions[1].profile.clone());
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    env.view.get_instance(&id).is_none() && env.view.get_instance(&other).is_some(),
                    "{case}: the snapshot applied and left the row out of this profile"
                );
                assert_eq!(
                    env.view.send_drafts.get(&draft_key).map(String::as_str),
                    Some("hello"),
                    "{case}: the draft stays with its live row"
                );
                // Back in the row's profile, a newer snapshot shows it again and the draft sends.
                env.view.active_profile = Some(rows[0].profile.clone());
                let back = super::fixture_snapshot(
                    rows,
                    "test",
                    "test",
                    env.view.session_feed.next_revision_for_test(),
                );
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(back)));
                env.view.apply_session_feed();
                assert!(
                    env.view.get_instance(&id).is_some(),
                    "{case}: the row is back"
                );
                let sent = send_from_dialog(&mut env, &id, "");
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "hello"),
                    "{case}: {sent:?}"
                );
            }
            _ => unreachable!(),
        }
    }
}
