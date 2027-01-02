//! Wheel events stay confined to the pane the mouse is over: a wheel over the preview
//! never moves the list cursor, at a scroll boundary or with nothing selected (#1361).

use super::*;
use ratatui::layout::Rect;

fn setup_panes(env: &mut TestEnv) {
    env.view.list_area = Rect::new(0, 0, 30, 40);
    env.view.preview_area = Rect::new(30, 0, 100, 40);
}

type PreviewFixture = (
    TestEnv,
    Box<dyn FnMut(Result<crate::daemon::MutationReceipt<crate::daemon::TerminalTarget>, String>)>,
);

/// A live-send env whose preview-capture worker reports the given cursor, so the
/// alternate-screen wheel-forwarding branch runs without a real full-screen pane.
fn live_env_with_cursor(cursor: crate::tmux::PaneCursor) -> PreviewFixture {
    use crate::tui::home::live_send::{LiveSendState, LiveSendTarget, LiveSendWorker};
    let mut env = create_test_env_with_sessions(3);
    setup_panes(&mut env);
    env.view.cursor = 1;
    env.view.update_selected();
    env.view.live_send = Some(LiveSendState {
        session_id: Some("fake".to_string()),
        title: "fake".to_string(),
        tmux_name: "fake".to_string(),
        target: LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });
    env.view.live_send_worker = Some(LiveSendWorker::spawn(
        "fake".to_string(),
        None,
        crate::tui::session_feed::NativeLease::valid_for_test(),
        None,
        false,
    ));
    env.view
        .sync_preview_capture_worker(Some("fake".to_string()));
    env.view.preview_cache.session_id = env.view.selected_session.clone();
    env.view.preview_cache.dimensions = (80, 24);
    env.view.preview_cache.captured_lines = 200;
    env.view.preview_scroll_offset = 10;
    env.view.preview_cache.cursor = Some(cursor);
    env.view.preview_cache.capture_target = Some("fake".to_string());
    env.view.preview_cache.capture_generation = env
        .view
        .preview_capture_worker
        .as_ref()
        .expect("capture worker")
        .current_generation_for_test();
    let native_driver = Box::new(env.view.session_feed.terminal_driver_for_test());
    (env, native_driver)
}

/// Like `live_env_with_cursor` but without entering live-send: the session is merely
/// previewed, with the capture worker and target set so `forward_wheel_to_preview` takes
/// the passive one-shot path.
fn passive_env_with_cursor(cursor: crate::tmux::PaneCursor) -> PreviewFixture {
    let mut env = create_test_env_with_sessions(3);
    setup_panes(&mut env);
    env.view.cursor = 1;
    env.view.update_selected();
    env.view
        .sync_preview_capture_worker(Some("fake".to_string()));
    env.view.preview_cache.session_id = env.view.selected_session.clone();
    env.view.preview_cache.dimensions = (80, 24);
    env.view.preview_cache.captured_lines = 200;
    env.view.preview_scroll_offset = 10;
    env.view.preview_capture_target = Some("fake".to_string());
    env.view.preview_cache.cursor = Some(cursor);
    env.view.preview_cache.input_receipt = Some(synthetic_preview_receipt());
    env.view.preview_cache.capture_target = Some("fake".to_string());
    env.view.preview_cache.capture_generation = env
        .view
        .preview_capture_worker
        .as_ref()
        .expect("capture worker")
        .current_generation_for_test();
    let native_driver = Box::new(env.view.session_feed.terminal_driver_for_test());
    (env, native_driver)
}

fn synthetic_preview_receipt() -> std::sync::Arc<crate::session::LegacyToolObservation> {
    use crate::session::{LegacyToolIdentity, LegacyToolObservation, TmuxServerIdentity};
    std::sync::Arc::new(LegacyToolObservation {
        identity: LegacyToolIdentity {
            session_id: "$0".into(),
            pane_id: "%0".into(),
            pane_pid: None,
        },
        server: std::sync::Arc::new(TmuxServerIdentity {
            socket: "/nonexistent/aoe-preview-fixture".into(),
            pid: 0,
            birth: crate::process::ProcessBirthIdentity {
                boot_id: "fixture".into(),
                start_id: "fixture".into(),
            },
        }),
    })
}

fn alt_screen_cursor(
    alternate_on: bool,
    mouse_tracking: bool,
    mouse_sgr: bool,
) -> crate::tmux::PaneCursor {
    crate::tmux::PaneCursor {
        x: 0,
        y: 0,
        visible: true,
        pane_height: 24,
        history_size: 1800,
        pane_width: 80,
        alternate_on,
        mouse_tracking,
        mouse_sgr,
        mouse_all: false,
        position_reliable: true,
        composite_pane0: None,
    }
}

/// The wheel is forwarded (pinning the preview to the live edge) over any full-screen
/// mouse-tracking pane, passive or live, SGR or legacy X10. A normal-screen pane keeps the
/// capture-window scroll, since its scrollback is useful, and scrolling never exits live mode.
#[test]
#[serial]
fn wheel_over_preview_forwards_only_for_alternate_screen() {
    // (label, passive preview, cursor, forwards)
    let cases = [
        (
            "passive full-screen SGR",
            true,
            alt_screen_cursor(true, true, true),
            true,
        ),
        (
            "live full-screen legacy mouse",
            false,
            alt_screen_cursor(true, true, false),
            true,
        ),
        (
            "live normal screen",
            false,
            alt_screen_cursor(false, true, true),
            false,
        ),
    ];
    for (label, passive, cursor, forwards) in cases {
        let (mut env, _native_driver) = if passive {
            passive_env_with_cursor(cursor)
        } else {
            live_env_with_cursor(cursor)
        };
        assert_eq!(env.view.live_send.is_none(), passive, "{label}");
        assert!(env.view.handle_scroll_up(50, 10), "{label}");
        if forwards {
            assert_eq!(env.view.preview_scroll_offset, 0, "{label}: pinned");
        } else {
            assert!(
                env.view.preview_scroll_offset > 10,
                "{label}: capture scroll"
            );
            assert!(env.view.live_send.is_some(), "{label}: still live");
        }
    }
}

/// Over a mouse-tracking agent, live or passive, a press is forwarded and its button tracked
/// so the drag and release keep forwarding (live: even outside the preview rect) and the
/// release can't be stranded. Forwarding never starts an aoe text selection.
#[test]
#[serial]
fn forward_mouse_to_preview_tracks_press_through_release() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    for (passive, (x, y), button, tracked) in [
        (false, (1, 1), MouseButton::Left, 0),
        (true, (55, 12), MouseButton::Middle, 1),
        (true, (55, 12), MouseButton::Right, 2),
    ] {
        let cursor = alt_screen_cursor(true, true, true);
        let (mut env, _native_driver) = if passive {
            passive_env_with_cursor(cursor)
        } else {
            live_env_with_cursor(cursor)
        };
        let steps = [
            (MouseEventKind::Down(button), (50, 10), Some(tracked)),
            (MouseEventKind::Drag(button), (x, y), Some(tracked)),
        ];
        for (kind, (col, row), held) in steps {
            assert!(
                env.view
                    .forward_mouse_to_preview(kind, KeyModifiers::NONE, col, row),
                "{button:?}: {kind:?}"
            );
            assert_eq!(env.view.mouse_forward_btn, held, "{button:?}: {kind:?}");
        }
        env.view.invalidate_presentation();
        let event = |kind| MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!env
            .view
            .finish_preview_mouse_release(event(MouseEventKind::Down(MouseButton::Left))));
        let unrelated = if button == MouseButton::Right {
            MouseButton::Middle
        } else {
            MouseButton::Right
        };
        assert!(!env
            .view
            .finish_preview_mouse_release(event(MouseEventKind::Up(unrelated))));
        assert_eq!(env.view.mouse_forward_btn, Some(tracked));
        let release = event(MouseEventKind::Up(MouseButton::Left));
        assert!(env.view.finish_preview_mouse_release(release), "{button:?}");
        assert_eq!(env.view.mouse_forward_btn, None);
        assert!(!env.view.finish_preview_mouse_release(release));
        assert!(env.view.drag_state.is_none());
        assert!(env.view.preview_selection.is_none());
    }
}

/// Events fall through to aoe when there is no forwardable press: Shift+press (so aoe's own
/// drag-to-copy runs), any press to a non-mouse agent, and a drag or release with no
/// forwarded press in flight (forwarding must not start mid-gesture).
#[test]
#[serial]
fn forward_mouse_to_preview_falls_through_without_a_forwardable_press() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
    let cases = [
        (
            "shift press",
            alt_screen_cursor(true, true, true),
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::SHIFT,
        ),
        (
            "non-mouse agent",
            alt_screen_cursor(true, false, false),
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
        ),
        (
            "orphan drag",
            alt_screen_cursor(true, true, true),
            MouseEventKind::Drag(MouseButton::Left),
            KeyModifiers::NONE,
        ),
        (
            "orphan release",
            alt_screen_cursor(true, true, true),
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
        ),
    ];
    for (label, cursor, kind, modifiers) in cases {
        let (mut env, _native_driver) = live_env_with_cursor(cursor);
        assert!(
            !env.view.forward_mouse_to_preview(kind, modifiers, 50, 10),
            "{label}"
        );
        assert_eq!(env.view.mouse_forward_btn, None, "{label}");
    }
}

#[test]
#[serial]
fn hover_never_reaches_a_stale_preview_before_repaint() {
    for change in ["selection", "trash", "grant"] {
        let mut cursor = alt_screen_cursor(true, true, true);
        cursor.mouse_all = true;
        let (mut env, _native_driver) = passive_env_with_cursor(cursor);
        let id = env.view.selected_session.clone().unwrap();
        env.view.preview_cache.session_id = Some(id.clone());
        env.view.preview_text_view.pane = env.view.preview_area;
        assert!(env.view.forward_hover_to_preview(50, 10));
        match change {
            "trash" => {
                env.view.mutate_instance(&id, |row| {
                    row.trashed_at = Some(crate::time::Timestamp::now())
                });
                env.view.enforce_trash_read_only();
            }
            "selection" => {
                env.view.cursor += 1;
                env.view.update_selected();
                assert_ne!(env.view.selected_session.as_deref(), Some(id.as_str()));
            }
            "grant" => env.view.session_feed.set_native_permission_for_test(false),
            _ => unreachable!(),
        }
        assert!(
            !env.view.forward_hover_to_preview(51, 10),
            "change={change}"
        );
        assert!(env.view.hover_forward_cell.is_none());
    }
}

#[test]
#[serial]
fn preview_mouse_gestures_never_retarget_after_a_rejected_press() {
    use crossterm::event::{MouseButton, MouseEventKind};
    for forwarded_press in [false, true] {
        let cursor = alt_screen_cursor(true, true, true);
        let (mut env, _native_driver) = passive_env_with_cursor(cursor);
        env.view.preview_text_view.pane = env.view.preview_area;
        if forwarded_press {
            assert!(env.view.forward_mouse_to_preview(
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                50,
                10,
            ));
        }
        env.view.cursor += 1;
        env.view.update_selected();
        if !forwarded_press {
            assert!(!env.view.forward_mouse_to_preview(
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                50,
                10,
            ));
            assert!(env.view.mouse_forward_btn.is_none());
        }
        let target = format!("aoe_absent_gesture_{}", uuid::Uuid::new_v4());
        env.view.sync_preview_capture_worker(Some(target.clone()));
        assert!(env.view.mouse_forward_btn.is_none());
        env.view.preview_cache.session_id = env.view.selected_session.clone();
        env.view.preview_cache.capture_target = Some(target);
        env.view.preview_cache.capture_generation = env
            .view
            .preview_capture_worker
            .as_ref()
            .unwrap()
            .current_generation_for_test();
        env.view.preview_cache.cursor = Some(cursor);
        for kind in [
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            assert!(!env
                .view
                .forward_mouse_to_preview(kind, KeyModifiers::NONE, 51, 10));
        }
    }
}

#[test]
#[serial]
fn queued_preview_input_cannot_inherit_a_regranted_native_capability() {
    let (env, _native_driver) = passive_env_with_cursor(alt_screen_cursor(true, true, true));
    let lease = env.view.session_feed.native_input_lease().unwrap();
    env.view.session_feed.set_native_permission_for_test(false);
    env.view.session_feed.set_native_permission_for_test(true);
    assert!(env.view.session_feed.native_interaction_available());
    assert!(!crate::tui::home::live_send::send_key_oneshot(
        &format!("aoe_absent_grant_probe_{}", uuid::Uuid::new_v4()),
        synthetic_preview_receipt(),
        crate::tui::home::live_send::TmuxKey::Named("Enter".into()),
        lease,
    ));
}

/// Wheel over the list pane still moves the list cursor (regression
/// guard so the fix above doesn't accidentally kill list scrolling).
#[test]
#[serial]
fn wheel_over_list_still_moves_list_cursor() {
    let mut env = create_test_env_with_sessions(3);
    env.view.cursor = 0;
    env.view.update_selected();
    render_geometry(&mut env.view);
    let list = env.view.list_inner_area;

    let handled = env.view.handle_scroll_down(list.x, list.y);
    assert!(handled);
    assert_eq!(env.view.cursor, 1, "wheel over list should advance cursor");
    render_geometry(&mut env.view);

    let handled = env.view.handle_scroll_up(list.x, list.y);
    assert!(handled);
    assert_eq!(env.view.cursor, 0, "wheel over list should retreat cursor");
}

/// List-pane wheel scroll stays suppressed in live mode: changing the selection would
/// silently aim the next keystroke at a different pane than the preview shows.
#[test]
#[serial]
fn wheel_over_list_in_live_mode_does_not_change_selection() {
    use crate::tui::home::live_send::LiveSendState;
    let mut env = create_test_env_with_sessions(3);
    setup_panes(&mut env);
    env.view.cursor = 1;
    env.view.update_selected();
    env.view.live_send = Some(LiveSendState {
        session_id: Some("fake".to_string()),
        title: "fake".to_string(),
        tmux_name: "fake".to_string(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });

    let handled = env.view.handle_scroll_down(5, 10);
    assert!(!handled, "list scroll must be a no-op in live mode");
    assert_eq!(env.view.cursor, 1, "selection must not change in live mode");
}

/// A live-send env with the default Ctrl+B leader armed and the cursor on a real session,
/// so leader-menu keys route through `handle_live_send_key`.
fn live_env_with_leader() -> TestEnv {
    use crate::tui::home::live_send::LiveSendState;
    let mut env = create_test_env_with_sessions(3);
    setup_panes(&mut env);
    env.view.cursor = 1;
    env.view.update_selected();
    let id = match env.view.flat_items.get(1) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("fixture should have a session at flat_items[1]"),
    };
    let title = env.view.get_instance(&id).unwrap().title.clone();
    let tmux_name = crate::tmux::Session::generate_name(&id, &title);
    crate::tmux::test_inject_session_into_cache(&tmux_name);
    env.view.live_send = Some(LiveSendState {
        session_id: Some(id),
        title,
        tmux_name,
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: crate::tui::home::live_send::parse_chord(
            crate::tui::home::live_send::DEFAULT_LEADER,
        ),
    });
    env
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

/// Committing a palette command while live exits live mode first, so the preview can never
/// show one session while keystrokes target another. Cancelling is covered separately and
/// must stay live.
#[test]
#[serial]
fn palette_command_while_live_exits_live() {
    let mut env = live_env_with_leader();
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    // Open the palette from within live mode via the leader.
    env.view.handle_key(ctrl('b'), None);
    env.view.handle_key(key(KeyCode::Char('k')), None);
    assert!(env.view.command_palette.is_some());
    assert!(env.view.live_send.is_some(), "palette opens over live mode");

    // Filter to a jump entry and commit it.
    for ch in "jump".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);

    assert!(
        env.view.live_send.is_none(),
        "committing a palette command must drop out of live mode"
    );
    assert!(env.view.command_palette.is_none());
    assert!(
        !env.view.sidebar_collapsed,
        "sidebar was never collapsed, so it stays expanded"
    );
}

#[test]
#[serial]
fn handle_scroll_n_batches_step_and_ignores_zero() {
    let mut env = create_test_env_with_sessions(3);
    setup_panes(&mut env);
    env.view.cursor = 1;
    env.view.update_selected();
    env.view.preview_cache.session_id = env.view.selected_session.clone();
    env.view.preview_cache.dimensions = (80, 24);
    env.view.preview_cache.captured_lines = 200;
    env.view.preview_scroll_offset = 0;
    assert!(!env.view.handle_scroll_up_n(50, 10, 0));
    assert_eq!(env.view.preview_scroll_offset, 0);
    assert!(env.view.handle_scroll_up_n(50, 10, 4));
    assert_eq!(env.view.preview_scroll_offset, 12);
    assert!(!env.view.handle_scroll_down_n(50, 10, 0));
    assert_eq!(env.view.preview_scroll_offset, 12);
    assert!(env.view.handle_scroll_down_n(50, 10, 2));
    assert_eq!(env.view.preview_scroll_offset, 6);
    assert!(env.view.can_coalesce_preview_wheel(50, 10));
    env.view.suggestions_focused = true;
    let feed = &env.view.suggestions_feed;
    env.view.suggestions_view = Some(crate::tui::suggestions::SuggestionsView::new(feed));
    assert!(!env.view.can_coalesce_preview_wheel(50, 10));
}
