//! Left-click on a session row selects it, like arrow-key navigation. Clicks outside the
//! inner list rect, on a row past the last item, or while a dialog is open are no-ops.

use super::*;
use crate::tui::home::{RowClick, RowClickTarget};

fn setup_inner(env: &mut TestEnv) {
    render_geometry(&mut env.view);
}

#[test]
#[serial]
fn click_selects_session_at_clicked_row() {
    // A single click selects the row and requests live mode. Re-clicking the selected row
    // past the double-click threshold is a fresh single click: it re-requests live mode and
    // never attaches.
    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    env.view.cursor = 0;
    env.view.update_selected();
    let expected = Some(crate::tui::app::Action::EnterLiveSend(
        match &env.view.flat_items[2] {
            Item::Session { id, .. } => id.clone(),
            _ => panic!("flat_items[2] should be a session"),
        },
    ));

    let t0 = std::time::Instant::now();
    assert_eq!(env.view.handle_click_at(t0, 5, 3), expected);
    assert_eq!(env.view.cursor, 2);
    setup_inner(&mut env);
    let t1 = t0 + std::time::Duration::from_millis(1500);
    assert_eq!(env.view.handle_click_at(t1, 5, 3), expected);
    assert_eq!(env.view.cursor, 2);
}

#[test]
#[serial]
fn single_click_on_archived_row_selects_without_reviving() {
    // A parked (archived) session has had its pane killed, so a single click is a "let me
    // look" gesture: no EnterLiveSend to respawn the pane and no auto-unarchive. Bringing it
    // back stays explicit.
    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    // Keep archived rows visible so the archived row is clickable.
    env.view.archived_section_collapsed = false;

    // Archive the row at cursor 0.
    env.view.cursor = 0;
    env.view.update_selected();
    let archived_id = env.view.selected_session.clone().unwrap();
    with_canonical_archive(&mut env, |env| {
        env.view.toggle_archive_at_cursor().unwrap();
    });
    assert!(
        env.view.get_instance(&archived_id).unwrap().is_archived(),
        "precondition: the session must be archived"
    );

    // Locate the archived row in the flat list and click it.
    let idx = env
        .view
        .flat_items
        .iter()
        .position(|it| matches!(it, Item::Session { id, .. } if id == &archived_id))
        .expect("archived session must render under the expanded Archived section");
    // Archived rows live in the pinned shelf, so render a real frame to populate
    // `shelf_inner_area` and click the shelf row rather than the faked list rect.
    render_geometry(&mut env.view);
    let row = shelf_row_for_idx(&env.view, idx);
    let action = env.view.handle_click(5, row);

    assert_eq!(
        action, None,
        "single click on an archived row must not request live-send"
    );
    assert!(
        env.view.live_send.is_none(),
        "single click on an archived row must not enter live-send mode"
    );
    assert!(
        env.view.get_instance(&archived_id).unwrap().is_archived(),
        "single click on an archived row must not unarchive it"
    );
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(archived_id.as_str()),
        "single click should still select the archived row"
    );
}

#[test]
#[serial]
fn trash_inspection_never_requests_interaction() {
    use crate::session::config::ToolSessionConfig;
    use crate::tui::home::{live_send::LiveSendState, ViewMode};
    for archived in [false, true] {
        let mut env = create_test_env_with_sessions(3);
        let mut commands = env.view.session_feed.request_driver_for_test();
        let id = env.view.instance_at(0).id.clone();
        env.view.mutate_instance(&id, |inst| {
            inst.trashed_at = Some(crate::time::Timestamp::now());
            inst.archived_at = archived.then(crate::time::Timestamp::now);
        });
        env.view.trashed_section_collapsed = false;
        env.view.rebuild_flat_items();
        let idx = env
            .view
            .flat_items
            .iter()
            .position(
                |item| matches!(item, Item::Session { id: candidate, .. } if candidate == &id),
            )
            .unwrap();
        render_geometry(&mut env.view);
        let row = shelf_row_for_idx(&env.view, idx);
        env.view.live_send = Some(LiveSendState {
            session_id: Some("previous".into()),
            title: "previous".into(),
            tmux_name: "unused".into(),
            target: crate::tui::home::live_send::LiveSendTarget::Agent,
            exit_chords: Vec::new(),
            leader: None,
        });
        let now = std::time::Instant::now();
        assert_eq!(env.view.handle_click_at(now, 5, row), None);
        assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
        assert!(env.view.live_send.is_none());
        setup_inner(&mut env);
        assert_eq!(
            env.view
                .handle_click_at(now + std::time::Duration::from_millis(100), 5, row),
            None
        );
        for mode in [
            ViewMode::Structured,
            ViewMode::Terminal,
            ViewMode::Tool("probe".into()),
        ] {
            env.view.view_mode = mode;
            assert_eq!(env.view.activate_selected_session(), None);
            assert_eq!(env.view.tab_attach_action(), None);
            assert_eq!(env.view.start_live_send(), None);
            assert_eq!(env.view.handle_key(key(KeyCode::Enter), None), None);
            assert_eq!(env.view.handle_key(key(KeyCode::Tab), None), None);
            env.view.handle_paste("must not become a prompt");
            assert!(env.view.send_message_dialog.is_none());
            assert!(env.view.pending_paste.is_none());
        }
        env.view.view_mode = ViewMode::Structured;
        for background in [false, true] {
            env.view.tool_configs.insert(
                "probe".into(),
                ToolSessionConfig {
                    command: "never execute".into(),
                    background,
                    ..Default::default()
                },
            );
            env.view.tool_hotkey_cache =
                vec![("probe".into(), KeyCode::Char('g'), KeyModifiers::ALT)];
            assert_eq!(
                env.view
                    .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT), None),
                None
            );
            assert_eq!(env.view.view_mode, ViewMode::Structured);
        }
        for code in [KeyCode::Char('m'), KeyCode::Char('r'), KeyCode::Char('t')] {
            assert_eq!(env.view.handle_key(key(code), None), None);
        }
        assert!(env.view.send_message_dialog.is_none());
        assert!(env.view.restart_dialog.is_none());
        assert!(env.view.tool_picker_dialog.is_none());
        assert!(env.view.pending_native_attachment.is_none());
        assert!(commands(Err("unexpected interaction".into())).is_none());
        env.view.strict_hotkeys = true;
        env.view.handle_key(key(KeyCode::Char('a')), None);
        assert!(
            env.view.pending_paste.is_none(),
            "Trash typing must not become a future prompt"
        );
        assert!(env.view.get_instance(&id).unwrap().is_trashed());
    }
}

#[test]
#[serial]
fn trash_transition_discards_edit_dialog_and_stale_menu_actions() {
    use crate::tui::{
        dialogs::ContextMenuAction,
        home::bindings::{self, ActionId},
    };
    for action in [ActionId::Rename, ActionId::SetWorktreeName] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        env.view.mutate_instance(&id, |inst| {
            inst.status = Status::Stopped;
            inst.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "fixture".into(),
                main_repo_path: "/tmp".into(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
        });
        env.view.select_session_by_id(&id);
        env.view
            .handle_key(bindings::key_event(action, false).unwrap(), None);
        assert!(env.view.rename_dialog.is_some() || env.view.worktree_name_dialog.is_some());
        env.view.mutate_instance(&id, |inst| {
            inst.trashed_at = Some(crate::time::Timestamp::now())
        });
        env.view.enforce_trash_read_only();
        assert!(env.view.rename_dialog.is_none());
        assert!(env.view.worktree_name_dialog.is_none());
        let mut commands = env.view.session_feed.request_driver_for_test();
        assert!(env
            .view
            .rename_selected("new title", None, None, false)
            .is_err());
        assert!(env
            .view
            .set_worktree_name_for_selected("new-name", false)
            .is_err());
        assert!(commands(Err("unexpected edit".into())).is_none());
        env.view.context_menu = Some(crate::tui::dialogs::ContextMenuDialog::for_session(
            (1, 1),
            false,
            None,
            None,
            false,
            None,
        ));
        env.view.enforce_trash_read_only();
        assert!(env.view.context_menu.is_none());
        env.view.context_menu = Some(crate::tui::dialogs::ContextMenuDialog::for_trashed_session(
            (1, 1),
            false,
        ));
        env.view.enforce_trash_read_only();
        assert!(
            env.view.context_menu.is_some(),
            "management remains available"
        );
        env.view.context_menu = None;
        env.view
            .dispatch_context_menu_action(ContextMenuAction::Rename);
        assert!(env.view.rename_dialog.is_none());
    }
}

/// A click on the live row leaves live mode, whatever the row's view. The second click of a
/// double-click doesn't, and a double-click on the live row ends live too.
#[test]
#[serial]
fn a_click_on_the_live_row_leaves_unless_it_ends_a_double_click() {
    use std::time::{Duration, Instant};
    for structured in [false, true] {
        let mut env = create_test_env_with_sessions(3);
        setup_inner(&mut env);
        env.view.cursor = 2;
        env.view.update_selected();
        let id = env.view.selected_session.clone().unwrap();
        if structured {
            env.view
                .mutate_instance(&id, |inst| inst.runtime = crate::session::View::Structured);
        }
        let live = Some(live_send_state(&id, "row-2", "aoe_test_live_row"));
        let t0 = Instant::now();

        env.view.live_send = live.clone();
        env.view.last_click = Some(RowClick {
            at: t0,
            row: 3,
            target: RowClickTarget::Session("another-session".into()),
        });
        setup_inner(&mut env);
        assert_eq!(env.view.handle_click_at(t0, 5, 3), None);
        assert!(env.view.live_send.is_none(), "structured {structured}");

        setup_inner(&mut env);
        let second = env
            .view
            .handle_click_at(t0 + Duration::from_millis(100), 5, 3);
        if structured {
            assert_eq!(second, Some(Action::OpenStructuredView(id)));
            continue;
        }
        assert_eq!(second, Some(Action::EnterLiveSend(id)));
        env.view.live_send = live;
        setup_inner(&mut env);
        let third = env
            .view
            .handle_click_at(t0 + Duration::from_millis(200), 5, 3);
        assert_eq!(third, None);
        assert!(env.view.live_send.is_some(), "the old double-click habit");
    }
}

/// Presses on the preview frame and the divider keep live mode, and so do the pointer and
/// the wheel anywhere. Every press beside them leaves, unless an overlay takes it.
#[test]
#[serial]
fn a_press_leaves_live_mode_only_away_from_the_preview() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
    let mut env = create_test_env_with_sessions(2);
    let id = env.view.selected_session.clone().unwrap();
    let live = Some(live_send_state(&id, "live", "aoe_test_click_away"));
    env.view.live_send = live.clone();
    render_geometry(&mut env.view);
    let (list, outer, pane) = (
        env.view.list_area,
        env.view.preview_outer_area,
        env.view.preview_pane_area,
    );
    let divider = env.view.divider_col.unwrap();

    let view = &mut env.view;
    for (col, row) in [
        (outer.x, outer.y),
        (outer.right() - 1, outer.bottom() - 1),
        (pane.x + 5, pane.y + 5),
        (divider, list.y + 3),
    ] {
        assert!(!view.leave_live_on_click_away(col, row), "{col},{row}");
    }
    let now = std::time::Instant::now();
    let press = MouseEventKind::Down(MouseButton::Left);
    for _ in 0..2 {
        let (col, row) = (pane.x + 5, pane.y + 5);
        let action = view.preview_double_click_action_at(now, press, KeyModifiers::NONE, col, row);
        assert_eq!(action, None);
    }
    for (col, row) in [(pane.x + 5, pane.y + 5), (divider, list.y + 3)] {
        view.handle_drag_start(col, row);
        view.handle_drag_move(col + 4, row + 1);
        view.handle_drag_end();
    }
    view.handle_hover(list.x + 2, list.y + 1);
    view.handle_scroll_down(list.x + 2, list.y + 1);
    let still = view.live_send.as_ref();
    assert_eq!(still.and_then(|s| s.session_id.as_ref()), Some(&id));

    for (place, col, row) in [
        ("header", list.x + 3, list.y),
        ("empty list space", list.x + 3, list.bottom() - 3),
        ("footer", 2, 39),
    ] {
        view.live_send = live.clone();
        view.show_help = true;
        assert!(
            !view.leave_live_on_click_away(col, row),
            "help over {place}"
        );
        view.show_help = false;
        render_geometry(view);
        assert!(view.leave_live_on_click_away(col, row), "{place}");
        assert!(view.live_send.is_none(), "{place}");
        assert!(!view.leave_live_on_click_away(col, row), "{place} twice");
    }
}

/// The second click of a double-click can land before the first one went live.
#[test]
#[serial]
fn a_second_click_joins_the_live_entry_still_being_prepared() {
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(1);
    setup_inner(&mut env);
    let _driver = env.view.session_feed.engagement_native_driver_for_test();
    let id = env.view.selected_session.clone().unwrap();
    for _ in 0..2 {
        env.view
            .prepare_live_send_target(&id, LiveSendTarget::Agent, None)
            .unwrap();
        assert!(env.view.pending_native_attachment.is_some());
    }
    setup_inner(&mut env);
    // One too slow for a double-click asks again, without dropping what is under way.
    let action = env.view.handle_click(5, 1);
    assert_eq!(action, Some(Action::EnterLiveSend(id)));
    assert!(env.view.pending_native_attachment.is_some());
}

/// A cold Session takes a moment to go live. A press away in between must win.
#[test]
#[serial]
fn a_press_away_drops_a_live_entry_still_being_prepared() {
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(1);
    let _driver = env.view.session_feed.engagement_native_driver_for_test();
    let id = env.view.selected_session.clone().unwrap();
    render_geometry(&mut env.view);
    env.view
        .prepare_live_send_target(&id, LiveSendTarget::Agent, None)
        .unwrap();
    assert!(env.view.pending_native_attachment.is_some());
    let list = env.view.list_area;
    assert!(env.view.leave_live_on_click_away(list.x + 3, list.y));
    assert!(env.view.pending_native_attachment.is_none());
}

#[test]
#[serial]
fn structured_click_leaves_a_relay_on_another_session() {
    // Structured view has no pane to relay into, so a click only selects. A relay
    // still aimed at the row the user left would keep eating their keystrokes.
    use crate::tui::home::live_send::{LiveSendState, LiveSendTarget};
    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    env.view.cursor = 0;
    env.view.update_selected();
    let left_behind = env.view.selected_session.clone().unwrap();
    let target = match &env.view.flat_items[2] {
        Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[2] should be a session"),
    };
    env.view.mutate_instance(&target, |inst| {
        inst.runtime = crate::session::View::Structured
    });
    env.view.view_mode = ViewMode::Structured;
    env.view.live_send = Some(LiveSendState {
        session_id: Some(left_behind),
        title: "previous".into(),
        tmux_name: "aoe_test_structured".into(),
        target: LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });

    let now = std::time::Instant::now();
    assert_eq!(env.view.handle_click_at(now, 5, 3), None);
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(target.as_str()),
        "the click still selects the row"
    );
    assert!(
        env.view.live_send.is_none(),
        "keystrokes must follow the selection"
    );

    // The next key has to reach the UI: a relay left on the row the user left is
    // handled before anything else and swallows it, so the help toggle only
    // lands when the click really ended the relay.
    env.view.handle_key(key(KeyCode::Char('?')), None);
    assert!(
        env.view.show_help,
        "the next key must reach the UI, not the previous session's relay"
    );
}

#[test]
#[serial]
fn two_clicks_on_different_rows_do_not_activate() {
    use std::time::{Duration, Instant};

    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    env.view.cursor = 0;
    env.view.update_selected();

    let id_row2 = match &env.view.flat_items[1] {
        crate::session::Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[1] should be a session"),
    };
    let id_row3 = match &env.view.flat_items[2] {
        crate::session::Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[2] should be a session"),
    };

    let t0 = Instant::now();
    let first = env.view.handle_click_at(t0, 5, 2);
    assert_eq!(
        first,
        Some(crate::tui::app::Action::EnterLiveSend(id_row2)),
        "first click enters live mode for its row"
    );
    setup_inner(&mut env);
    let t1 = t0 + Duration::from_millis(100);
    let second = env.view.handle_click_at(t1, 5, 3);
    assert_eq!(
        second,
        Some(crate::tui::app::Action::EnterLiveSend(id_row3)),
        "different-row second click is a fresh single click that switches the live target"
    );
    assert_eq!(env.view.cursor, 2);
}

#[test]
#[serial]
fn double_click_activates_clicked_row_even_if_cursor_moved_between_clicks() {
    use std::time::{Duration, Instant};

    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    env.view.cursor = 0;
    env.view.update_selected();

    // Capture the id at flat_items[2] so we know which session
    // the row-3 click is targeting.
    let clicked_id = match &env.view.flat_items[2] {
        crate::session::Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[2] should be a session"),
    };

    let t0 = Instant::now();
    let first = env.view.handle_click_at(t0, 5, 3);
    assert_eq!(
        first,
        Some(crate::tui::app::Action::EnterLiveSend(clicked_id.clone()))
    );
    assert_eq!(env.view.cursor, 2);

    // Simulate the cursor drifting away between clicks, as an arrow press or an async list
    // refresh would.
    env.view.cursor = 0;
    env.view.update_selected();
    setup_inner(&mut env);

    let t1 = t0 + Duration::from_millis(150);
    let action = env.view.handle_click_at(t1, 5, 3);
    assert_eq!(
        action,
        Some(crate::tui::app::Action::EnterLiveSend(clicked_id)),
        "double-click must activate the row that was clicked, \
         not whatever the cursor drifted to"
    );
    assert_eq!(
        env.view.cursor, 2,
        "double-click should also re-sync cursor onto the clicked row"
    );
}

/// Already live on session A, clicking a different row emits `EnterLiveSend(B)` so the
/// caller can switch the live target.
#[test]
#[serial]
fn click_on_other_session_while_live_switches_target() {
    use crate::tui::home::live_send::LiveSendState;

    let mut env = create_test_env_with_sessions(3);
    setup_inner(&mut env);
    env.view.cursor = 0;
    env.view.update_selected();

    let id_a = match &env.view.flat_items[1] {
        crate::session::Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[1] should be a session"),
    };
    let id_b = match &env.view.flat_items[2] {
        crate::session::Item::Session { id, .. } => id.clone(),
        _ => panic!("flat_items[2] should be a session"),
    };

    // Simulate already being in live mode for session A.
    env.view.live_send = Some(LiveSendState {
        session_id: Some(id_a.clone()),
        title: "session1".to_string(),
        tmux_name: format!("aoe_test_{}", id_a),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });

    // Click session B's row.
    let action = env.view.handle_click(5, 3);
    assert_eq!(
        action,
        Some(crate::tui::app::Action::EnterLiveSend(id_b)),
        "clicking a different session row while live must switch the live target"
    );
    assert!(
        env.view.live_send.is_none(),
        "keys typed before the new session is ready must not reach the old one"
    );
}

/// Creating, deleting and structured (ACP) sessions can't host live mode, so a single click
/// only selects the row and ends live mode on another; the first two are not attachable by
/// double-click either.
#[test]
#[serial]
fn click_on_session_that_cannot_go_live_only_selects() {
    use std::time::{Duration, Instant};

    let cases: [(&str, fn(&mut Instance)); 3] = [
        ("creating", |inst| {
            inst.status = crate::session::Status::Creating
        }),
        ("deleting", |inst| {
            inst.status = crate::session::Status::Deleting
        }),
        ("structured", |inst| {
            inst.runtime = crate::session::View::Structured
        }),
    ];
    for (label, mutate) in cases {
        let mut env = create_test_env_with_sessions(3);
        setup_inner(&mut env);
        env.view.cursor = 0;
        env.view.update_selected();
        let target_id = match &env.view.flat_items[2] {
            Item::Session { id, .. } => id.clone(),
            _ => panic!("flat_items[2] should be a session"),
        };
        env.view.mutate_instance(&target_id, mutate);
        setup_inner(&mut env);
        let previous = env.view.selected_session.clone().unwrap();
        env.view.live_send = Some(live_send_state(&previous, "previous", "aoe_test_previous"));

        let t0 = Instant::now();
        assert!(
            env.view.handle_click_at(t0, 5, 3).is_none(),
            "{label}: click is a selection only"
        );
        assert_eq!(env.view.cursor, 2, "{label}");
        assert!(
            env.view.live_send.is_none(),
            "{label}: keys would go to the previous row"
        );
        if label != "structured" {
            setup_inner(&mut env);
            let t1 = t0 + Duration::from_millis(150);
            assert!(
                env.view.handle_click_at(t1, 5, 3).is_none(),
                "{label}: not attachable, so a double-click does nothing"
            );
        }
    }
}

#[tokio::test]
#[serial]
async fn click_on_group_row_toggles_collapsed() {
    let mut env = create_test_env_with_mixed_sessions();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    setup_inner(&mut env);

    // Find the first group row in flat_items; record initial collapsed.
    let (group_idx, group_path) = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .find_map(|(i, item)| match item {
            crate::session::Item::Group { path, .. } => Some((i, path.clone())),
            _ => None,
        })
        .expect("mixed env should produce at least one group row");

    let click_row = env.view.list_inner_area.y + group_idx as u16;
    let was_collapsed = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Group {
                path, collapsed, ..
            } if path == &group_path => Some(*collapsed),
            _ => None,
        })
        .unwrap();

    let group = crate::daemon::GroupLocation {
        profile: env.view.profile_for_cursor(group_idx).unwrap(),
        path: group_path.clone(),
    };
    let first_click = std::time::Instant::now();
    super::pickers_groups_sort::settle_namespace(
        &state,
        &mut env.view,
        crate::daemon::NamespaceMutation::CollapseGroup(crate::daemon::CollapseGroupBody {
            group,
            collapsed: !was_collapsed,
        }),
        |view| {
            view.live_send = Some(live_send_state("live", "live", "aoe_test_group_click"));
            render_geometry(view);
            assert!(
                view.handle_click_at(first_click, 5, click_row).is_none(),
                "single click on a group should not activate"
            );
            assert!(view.live_send.is_none(), "a group click leaves live mode");
            Ok(())
        },
    )
    .await
    .unwrap();

    let now_collapsed = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Group {
                path, collapsed, ..
            } if path == &group_path => Some(*collapsed),
            _ => None,
        })
        .expect("group row should still be present after toggle");
    assert_ne!(was_collapsed, now_collapsed, "group collapsed state flips");
    render_geometry(&mut env.view);
    let mut commands = env.view.session_feed.namespace_driver_for_test();
    assert!(env
        .view
        .handle_click_at(
            first_click + std::time::Duration::from_millis(100),
            5,
            click_row
        )
        .is_none());
    assert!(commands(Err("unexpected second collapse".into())).is_none());
}

#[test]
#[serial]
fn sidebar_click_survives_structured_preview_focus_handoff() {
    use crate::session::config::NarrowLayout;
    use crate::tui::structured_view::embedded::EmbeddedView;

    for right_click in [false, true] {
        let mut env = create_test_env_with_sessions(3);
        let selected = env.view.selected_session.clone().unwrap();
        env.view.mutate_instance(&selected, |row| {
            row.runtime = crate::session::View::Structured
        });
        env.view.set_view_mode(ViewMode::Structured);
        let mut preview = EmbeddedView::offline_for_test(&selected, None);
        preview.activate();
        env.view.structured_preview = Some(preview);
        env.view.narrow_layout = NarrowLayout::OnePane;
        render_home_to_string(&mut env.view, 60, 40);
        assert!(env.view.list_inner_area.is_empty());
        env.view.structured_preview.as_mut().unwrap().deactivate();
        assert!(env.view.handle_click(5, 3).is_none());
        assert!(!env.view.handle_right_click(5, 3));
        assert_eq!(
            env.view.selected_session.as_deref(),
            Some(selected.as_str())
        );

        env.view.structured_preview.as_mut().unwrap().activate();
        render_geometry(&mut env.view);
        let list = env.view.list_inner_area;
        assert!(!list.is_empty());
        env.view.structured_preview.as_mut().unwrap().deactivate();
        if right_click {
            assert!(env.view.handle_right_click(list.x, list.y + 2));
            assert!(env.view.context_menu.is_some());
        } else {
            env.view.handle_click(list.x, list.y + 2);
        }
        assert_eq!(
            env.view.cursor, 2,
            "focus handoff must not discard the row click"
        );
    }
}

#[test]
#[serial]
fn reordered_row_does_not_inherit_another_sessions_double_click() {
    let mut env = create_test_env_with_sessions(3);
    env.view.sort_order = crate::session::config::SortOrder::Custom;
    let ids: Vec<_> = env.view.instances().map(|row| row.id.clone()).collect();
    for (index, id) in ids.iter().enumerate() {
        env.view
            .mutate_instance(id, |row| row.sort_index = Some(index as u32));
    }
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    let list = env.view.list_inner_area;
    let first_click = std::time::Instant::now();
    assert_eq!(
        env.view.handle_click_at(first_click, list.x, list.y + 2),
        Some(Action::EnterLiveSend(ids[2].clone()))
    );
    env.view
        .mutate_instance(&ids[1], |row| row.sort_index = Some(2));
    env.view
        .mutate_instance(&ids[2], |row| row.sort_index = Some(1));
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    assert_eq!(
        env.view.handle_click_at(
            first_click + std::time::Duration::from_millis(100),
            list.x,
            list.y + 2,
        ),
        Some(Action::EnterLiveSend(ids[1].clone())),
        "the newly displayed session receives a single click, not an attach"
    );
}
