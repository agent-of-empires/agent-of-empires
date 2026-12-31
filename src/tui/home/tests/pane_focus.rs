//! A left click in a pane without the keyboard prepares that pane for live mode.

use super::session_feed_tests::{daemon_snapshot, observed_legacy_tool};
use super::split_terminal::split_env;
use super::*;
use crate::session::{AuxiliaryTarget, PanePresence, Status};
use crate::tui::home::live_send::LiveSendTarget;
use crate::tui::home::pane_focus::HeldInput;
use crate::tui::home::panes::{NativePane, PaneIntent};
use crate::tui::home::TerminalMode;
use crate::tui::session_feed::{CapturedRequest, SessionFeedResult, SessionRequest};
use crossterm::event::{MouseButton, MouseEventKind};

/// A drawn split whose agent and terminal both run, in `mode`.
fn running_split(mode: ViewMode) -> (TestEnv, crate::tmux::SessionCacheGuard) {
    let cache = crate::tmux::SessionCacheGuard::capture();
    let (mut env, agent, term) = split_env(false, true);
    cache.force_present(&[&agent, &term]);
    let id = env.view.selected_session.clone().unwrap();
    let snapshot = daemon_snapshot(&env.view, &id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Idle;
        inst.agent_pane.state = PanePresence::Alive;
        inst.agent_pane.tmux_session = Some(agent.clone());
    });
    env.view.view_mode = mode;
    render_home_to_string(&mut env.view, 120, 40);
    (env, cache)
}

/// The middle of the upper (agent) or lower (terminal) half.
fn cell_in(view: &HomeView, lower: bool) -> (u16, u16) {
    let outer = view.preview_outer_area;
    let quarter = outer.height / 4;
    let row = if lower { quarter * 3 } else { quarter };
    (outer.x + outer.width / 2, outer.y + row)
}

fn press(view: &mut HomeView, modifiers: KeyModifiers, (col, row): (u16, u16)) -> bool {
    view.track_pane_press(MouseEventKind::Down(MouseButton::Left), modifiers, col, row)
}

#[test]
#[serial]
fn a_click_focuses_a_running_pane_and_starts_nothing_else() {
    type Setup = fn(&mut HomeView, &str);
    fn live(view: &mut HomeView, id: &str) {
        view.live_send = Some(live_send_state(id, "splitter", "aoe_test_focus"));
    }
    fn set(view: &mut HomeView, id: &str, change: fn(&mut Instance)) {
        view.mutate_instance(id, change);
    }
    let (agent, shell) = (ViewMode::Structured, ViewMode::Terminal);
    let cases: [(&str, &ViewMode, bool, bool, Setup); 13] = [
        ("focused half", &agent, false, true, |_, _| {}),
        ("other half", &agent, true, true, |_, _| {}),
        ("agent from the terminal", &shell, false, true, |_, _| {}),
        ("other half of a live split", &agent, true, true, live),
        ("the live half", &agent, false, false, live),
        ("live, terminal gone", &agent, true, false, |view, id| {
            set(view, id, |i| i.auxiliary[0].pane.state = PanePresence::Dead);
            live(view, id);
        }),
        ("starting", &agent, false, true, |view, id| {
            set(view, id, |i| i.status = Status::Starting)
        }),
        ("error, still running", &agent, false, true, |view, id| {
            set(view, id, |i| i.status = Status::Error)
        }),
        ("stopped", &agent, false, false, |view, id| {
            set(view, id, |i| i.status = Status::Stopped)
        }),
        ("dead agent pane", &agent, false, false, |view, id| {
            set(view, id, |i| i.agent_pane.state = PanePresence::Dead)
        }),
        ("archived", &agent, false, false, |view, id| {
            set(view, id, |i| {
                i.archived_at = Some(crate::time::Timestamp::now())
            })
        }),
        ("read-only Daemon", &agent, false, false, |view, _| {
            view.session_feed.set_native_permission_for_test(false)
        }),
        ("dialog", &agent, false, false, |view, _| {
            view.show_help = true
        }),
    ];
    for (name, mode, lower, focuses, setup) in cases {
        let (mut env, _cache) = running_split(mode.clone());
        let view = &mut env.view;
        let mut sent = view.session_feed.capture_request_driver_for_test();
        let id = view.selected_session.clone().unwrap();
        setup(view, &id);
        let was_live = view.live_send.is_some();
        let cell = cell_in(view, lower);

        assert_eq!(press(view, KeyModifiers::NONE, cell), focuses, "{name}");
        assert_eq!(view.focus_pressed_pane(cell.0, cell.1), focuses, "{name}");

        let target = sent().map(|command| match command.request {
            SessionRequest::EnsureAgent {
                only_if_running: true,
                ..
            } => None,
            SessionRequest::EnsureAuxiliary {
                target,
                only_if_running: true,
                ..
            } => Some(target),
            _ => panic!("{name}: not a request for a running pane"),
        });
        let wanted = lower.then_some(AuxiliaryTarget::Host { index: 0 });
        assert_eq!(target, focuses.then_some(wanted), "{name}");
        assert_eq!(view.live_send.is_some(), was_live && !focuses, "{name}");
        assert!(view.info_dialog.is_none(), "{name}");
    }
}

#[test]
#[serial]
fn a_shift_press_a_drag_and_a_moved_selection_do_not_focus() {
    let (mut env, _cache) = running_split(ViewMode::Structured);
    let view = &mut env.view;
    let _sent = view.session_feed.capture_request_driver_for_test();
    let (col, row) = cell_in(view, false);
    assert!(!press(view, KeyModifiers::SHIFT, (col, row)));
    assert!(!view.focus_pressed_pane(col, row), "shift");

    assert!(press(view, KeyModifiers::NONE, (col, row)));
    let drag = MouseEventKind::Drag(MouseButton::Left);
    view.track_pane_press(drag, KeyModifiers::NONE, col + 3, row);
    view.track_pane_press(drag, KeyModifiers::NONE, col, row);
    assert!(!view.focus_pressed_pane(col, row), "dragged and came back");

    assert!(press(view, KeyModifiers::NONE, (col, row)));
    let id = view.selected_session.clone().unwrap();
    let mut other = view.get_instance(&id).unwrap().clone();
    other.id = "another-running-session".into();
    view.selected_session = Some(other.id.clone());
    view.add_instance(other);
    assert!(!view.focus_pressed_pane(col, row), "another session");
}

/// A snapshot moves the selection when the selected session is gone.
#[test]
#[serial]
fn a_press_before_the_new_selection_is_drawn_does_not_focus_it() {
    let rows = ["first", "second"].map(|title| Instance::new(title, "/tmp/click"));
    let [drawn, next] = [rows[0].id.clone(), rows[1].id.clone()];
    let mut env = seeded_env(test_home(), &rows, true);
    let view = &mut env.view;
    let running = |view: &mut HomeView, id: &str| {
        view.mutate_instance(id, |inst| {
            inst.status = Status::Idle;
            inst.agent_pane.state = PanePresence::Alive;
        });
    };
    let mut sent = view.session_feed.capture_request_driver_for_test();
    running(view, &drawn);
    running(view, &next);
    view.select_session_by_id(&drawn);
    render_home_to_string(view, 120, 40);
    let cell = cell_in(view, false);

    let SessionFeedResult::Snapshot(mut snapshot) = daemon_snapshot(view, &next, "Idle") else {
        unreachable!()
    };
    let sessions = &mut Arc::make_mut(&mut snapshot).contents.sessions;
    sessions.retain(|row| row.id == next);
    view.session_feed
        .publish_for_test(SessionFeedResult::Snapshot(snapshot));
    view.apply_session_feed();
    running(view, &next);
    assert_eq!(view.selected_session.as_ref(), Some(&next));
    assert!(!press(view, KeyModifiers::NONE, cell));
    assert!(!view.focus_pressed_pane(cell.0, cell.1));
    assert!(sent().is_none());

    render_home_to_string(view, 120, 40);
    assert!(press(view, KeyModifiers::NONE, cell));
    assert!(view.focus_pressed_pane(cell.0, cell.1));
    assert_eq!(sent().unwrap().id, next);
}

/// The receipt for the split's terminal, running as `pid`.
pub(in crate::tui) fn terminal_receipt(
    view: &HomeView,
    id: &str,
    pid: u32,
) -> crate::daemon::TerminalTarget {
    let pane = &view.get_instance(id).unwrap().auxiliary[0].pane;
    crate::daemon::TerminalTarget {
        tmux_session: pane.tmux_session.clone().unwrap(),
        status: crate::daemon::TerminalTargetStatus::Alive,
        agent_process_confirmed: false,
        agent_pane_id: None,
        agent_pane_identity: None,
        input_pane: Some(pane_running(pid)),
        lifecycle_generation: 0,
        profile: "test".into(),
    }
}

pub(super) fn pane_running(pid: u32) -> crate::session::LegacyToolObservation {
    observed_legacy_tool(crate::session::LegacyToolIdentity {
        session_id: "$1".into(),
        pane_id: "%1".into(),
        pane_pid: Some(pid),
    })
}

/// The characters live mode owes the pane it just entered.
pub(in crate::tui) fn held_text(view: &mut HomeView) -> String {
    let held = view.take_held_input();
    held.iter()
        .map(|input| match input {
            HeldInput::Key(key) => key.code.to_string(),
            HeldInput::Paste(text) => text.clone(),
        })
        .collect()
}

/// A click may not start the pane, opening it may, so neither uses the other's request. A click
/// behind an opening that failed gets its error. `q` is typed before the first answer and `z`
/// after it: both reach the pane only if every answer names the same one.
#[test]
#[serial]
fn a_click_and_an_opening_of_the_same_pane_ask_one_after_the_other() {
    let cases = [
        ("the click is refused", true, None, ""),
        ("the pane is another one by then", true, Some(1), ""),
        ("the same pane twice", true, Some(2), "qz"),
        ("the opening fails", false, None, ""),
        ("the opening, then the click", false, Some(2), "qz"),
    ];
    for (name, click_first, first_pid, typed) in cases {
        let (mut env, _cache) = running_split(ViewMode::Terminal);
        let view = &mut env.view;
        let mut sent = view.session_feed.capture_request_driver_for_test();
        let mut asked = || {
            let sent = sent()?;
            let SessionRequest::EnsureAuxiliary {
                only_if_running, ..
            } = &sent.request
            else {
                panic!("{name}");
            };
            Some((*only_if_running, sent))
        };
        let answer = |view: &mut HomeView, request: CapturedRequest, pid: Option<u32>| {
            let id = request.id.clone();
            let revision = view.session_feed.next_revision_for_test();
            let snapshot = daemon_snapshot(view, &id, "Idle");
            let epoch = "test".into();
            let cursor = crate::daemon::RuntimeCursor { epoch, revision };
            match pid {
                Some(pid) => request.prepared(cursor, terminal_receipt(view, &id, pid)),
                None => request.finish(Err("refused".into())),
            }
            view.session_feed.publish_for_test(snapshot);
            view.apply_session_feed();
            view.take_native_attachment()
        };
        let id = view.selected_session.clone().unwrap();
        let cell = cell_in(view, true);
        let click = |view: &mut HomeView| {
            assert!(press(view, KeyModifiers::NONE, cell));
            assert!(view.focus_pressed_pane(cell.0, cell.1));
            assert!(view.hold_key(key(KeyCode::Char('q'))));
        };
        if click_first {
            click(view);
            view.prepare_live_send_target(&id, LiveSendTarget::Terminal, None)
                .unwrap();
        } else {
            let pane = NativePane::Auxiliary(AuxiliaryTarget::Host { index: 0 });
            view.prepare_native_attachment(&id, pane, None, PaneIntent::Preview)
                .unwrap();
            click(view);
        }
        let (only_if_running, first) = asked().expect(name);
        assert_eq!(only_if_running, click_first, "{name}");
        assert!(asked().is_none(), "{name}: one at a time");
        assert!(answer(view, first, first_pid).is_none(), "{name}");

        let shows_error = first_pid.is_none() && !click_first;
        assert_eq!(view.info_dialog.is_some(), shows_error, "{name}");
        let Some((only_if_running, second)) = asked() else {
            assert!(shows_error, "{name}");
            continue;
        };
        assert_eq!(only_if_running, !click_first, "{name}");
        assert!(view.hold_key(key(KeyCode::Char('z'))), "{name}");
        assert!(answer(view, second, Some(2)).is_some(), "{name}");
        view.live_send = Some(live_send_state(&id, "splitter", "aoe_test_focus"));
        assert_eq!(held_text(view), typed, "{name}");
    }
}

#[test]
#[serial]
fn runtime_confirmation_waits_for_clicked_and_opened_native_panes() {
    use crate::daemon::SessionMutation;
    for click in [true, false] {
        let (mut env, _cache) = running_split(ViewMode::Terminal);
        let view = &mut env.view;
        let mut sent = view.session_feed.capture_request_driver_for_test();
        let id = view.selected_session.clone().unwrap();
        let other = "unrelated-session";
        if click {
            let cell = cell_in(view, true);
            assert!(press(view, KeyModifiers::NONE, cell));
            assert!(view.focus_pressed_pane(cell.0, cell.1));
            assert!(view.hold_key(key(KeyCode::Char('q'))));
            assert!(view.hold_paste("paste"));
        } else {
            view.prepare_live_send_target(&id, LiveSendTarget::Terminal, None)
                .unwrap();
        }
        let preparation = sent().unwrap();
        assert_eq!(preparation.id, id);
        assert!(
            matches!(&preparation.request, SessionRequest::EnsureAuxiliary { only_if_running, .. } if *only_if_running == click)
        );
        view.session_feed
            .submit(other.into(), SessionMutation::Stop)
            .unwrap();
        let lost = sent().unwrap();
        assert_eq!(lost.id, other);
        drop(lost);
        // Same order as App: feed, then native continuation, then held input.
        view.apply_session_feed();
        assert!(view.confirm_dialog.is_none());
        assert!(view.take_native_attachment().is_none());
        assert!(view.pending_native_attachment.is_some());
        let revision = view.session_feed.next_revision_for_test();
        let snapshot = daemon_snapshot(view, &id, "Idle");
        preparation.prepared(
            crate::daemon::RuntimeCursor {
                epoch: "test".into(),
                revision,
            },
            terminal_receipt(view, &id, 7),
        );
        view.session_feed.publish_for_test(snapshot);
        view.apply_session_feed();
        assert!(view.confirm_dialog.is_none());
        let ready = view
            .take_native_attachment()
            .expect("native continuation survives");
        assert_eq!(ready.id, id);
        assert!(ready.lease.is_valid());
        if click {
            assert!(matches!(
                ready.intent,
                PaneIntent::Focus(LiveSendTarget::Terminal)
            ));
        } else {
            assert!(matches!(
                ready.intent,
                PaneIntent::LiveSend(LiveSendTarget::Terminal)
            ));
        }
        // Stand in only for App's live worker after the genuine ready receipt.
        view.live_send = Some(live_send_state(&id, "splitter", "aoe_test_focus"));
        assert_eq!(held_text(view), if click { "qpaste" } else { "" });
        view.apply_session_feed();
        assert_eq!(
            view.pending_indeterminate_resolution.as_deref(),
            Some(other)
        );
        assert!(!view.session_feed.can_submit(other));
    }
}

#[test]
#[serial]
fn runtime_confirmation_waits_for_tab_attachment_but_not_background_preview() {
    use crate::daemon::SessionMutation;
    for attach in [true, false] {
        let (mut env, _cache) = running_split(ViewMode::Terminal);
        let view = &mut env.view;
        let mut sent = view.session_feed.capture_request_driver_for_test();
        let id = view.selected_session.clone().unwrap();
        let other = "unrelated-session";
        view.session_feed
            .submit(other.into(), SessionMutation::Stop)
            .unwrap();
        let lost = sent().unwrap();
        assert_eq!(lost.id, other);
        drop(lost);
        view.apply_session_feed_before_input();
        assert!(view.confirm_dialog.is_none());
        let intent = if attach {
            assert!(matches!(view.handle_key(key(KeyCode::Tab), None),
                Some(Action::AttachTerminal(owner, TerminalMode::Host)) if owner == id));
            PaneIntent::Attach
        } else {
            PaneIntent::Preview
        };
        // Same native preparation App admits for AttachTerminal.
        view.prepare_native_attachment(
            &id,
            NativePane::Auxiliary(AuxiliaryTarget::Host { index: 0 }),
            None,
            intent,
        )
        .unwrap();
        let preparation = sent().unwrap();
        assert_eq!(preparation.id, id);
        view.apply_session_feed();
        if !attach {
            assert_eq!(
                view.pending_indeterminate_resolution.as_deref(),
                Some(other)
            );
            continue;
        }
        assert!(view.confirm_dialog.is_none());
        assert!(view.take_native_attachment().is_none());
        assert!(view.pending_native_attachment.is_some());
        let revision = view.session_feed.next_revision_for_test();
        let snapshot = daemon_snapshot(view, &id, "Idle");
        preparation.prepared(
            crate::daemon::RuntimeCursor {
                epoch: "test".into(),
                revision,
            },
            terminal_receipt(view, &id, 7),
        );
        view.session_feed.publish_for_test(snapshot);
        view.apply_session_feed();
        assert!(view.confirm_dialog.is_none());
        let ready = view
            .take_native_attachment()
            .expect("Tab's ready attachment survives");
        assert_eq!(ready.id, id);
        assert!(ready.lease.is_valid());
        assert!(matches!(ready.intent, PaneIntent::Attach));
        view.apply_session_feed();
        assert_eq!(
            view.pending_indeterminate_resolution.as_deref(),
            Some(other)
        );
    }
}

#[test]
#[serial]
fn a_click_does_not_drop_a_message_waiting_for_its_pane() {
    let (mut env, _cache) = running_split(ViewMode::Structured);
    let view = &mut env.view;
    let _sent = view.session_feed.capture_request_driver_for_test();
    let id = view.selected_session.clone().unwrap();
    view.prepare_send_target(&id, LiveSendTarget::Agent, "hello".into(), None)
        .unwrap();
    for lower in [false, true] {
        let cell = cell_in(view, lower);
        assert!(!press(view, KeyModifiers::NONE, cell));
        assert!(!view.focus_pressed_pane(cell.0, cell.1));
    }
    assert!(view.send_drafts.is_empty());
    assert!(view.pending_native_attachment.is_some());
}

#[test]
#[serial]
fn input_typed_before_the_clicked_pane_is_ready_is_only_for_that_pane() {
    let clicked = || {
        let (mut env, cache) = running_split(ViewMode::Structured);
        let sent = env.view.session_feed.capture_request_driver_for_test();
        let cell = cell_in(&env.view, true);
        press(&mut env.view, KeyModifiers::NONE, cell);
        assert!(env.view.focus_pressed_pane(cell.0, cell.1));
        (env, cache, sent)
    };
    let q = key(KeyCode::Char('q'));

    let (mut env, _cache, _sent) = clicked();
    let view = &mut env.view;
    assert!(view.hold_key(q) && view.hold_key(key(KeyCode::Esc)) && view.hold_paste("text"));
    assert!(view.take_held_input().is_empty(), "still preparing");
    let id = view.selected_session.clone().unwrap();
    let mut live = live_send_state(&id, "splitter", "aoe_test_focus");
    live.target = LiveSendTarget::Terminal;
    view.pending_native_attachment = None;
    view.live_send = Some(live);
    assert!(matches!(
        view.take_held_input().as_slice(),
        [HeldInput::Key(first), HeldInput::Key(_), HeldInput::Paste(text)]
            if *first == q && text == "text"
    ));

    let (mut env, _cache, _sent) = clicked();
    let view = &mut env.view;
    assert!(view.hold_key(q));
    assert!(view.hold_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)));
    assert!(!view.entering_live(), "the exit chord gives up the click");
    assert!(view.take_held_input().is_empty());
    assert!(!view.hold_key(q), "Home has its keys back");
}

/// A session takes one request at a time, so the pane clicked last waits for the first answer.
#[test]
#[serial]
fn a_click_in_the_other_pane_waits_for_the_first_request() {
    for answer in ["prepared", "refused", "started, then refused"] {
        let (mut env, _cache) = running_split(ViewMode::Structured);
        let view = &mut env.view;
        let mut sent = view.session_feed.capture_request_driver_for_test();
        let id = view.selected_session.clone().unwrap();
        for lower in [true, false, true, false] {
            let cell = cell_in(view, lower);
            assert!(press(view, KeyModifiers::NONE, cell));
            assert!(view.focus_pressed_pane(cell.0, cell.1));
            assert!(view.info_dialog.is_none(), "every click is accepted");
        }
        assert!(view.hold_key(key(KeyCode::Char('q'))));
        let first = sent().unwrap();
        assert!(matches!(
            first.request,
            SessionRequest::EnsureAuxiliary { .. }
        ));
        assert!(sent().is_none(), "the agent waits");

        let revision = view.session_feed.next_revision_for_test();
        let snapshot = daemon_snapshot(view, &id, "Idle");
        let epoch = "test".into();
        let cursor = crate::daemon::RuntimeCursor { epoch, revision };
        match answer {
            "refused" => first.finish(Err("ended".into())),
            answer => first.commit(cursor, answer != "prepared"),
        }
        view.session_feed.publish_for_test(snapshot);
        view.apply_session_feed();
        assert!(matches!(
            sent().expect(answer).request,
            SessionRequest::EnsureAgent {
                only_if_running: true,
                ..
            }
        ));
        assert!(view.take_native_attachment().is_none());
        assert!(view.info_dialog.is_none() && view.entering_live());
        assert!(view.hold_key(key(KeyCode::Char('q'))), "keys still held");
    }
}
