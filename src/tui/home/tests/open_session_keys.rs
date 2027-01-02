/// Tests for the keys that open a Session.
use super::*;

fn add_session(view: &mut HomeView, title: &str) -> String {
    let mut inst = Instance::new(title, "/tmp/test");
    inst.source_profile = "test".to_string();
    let id = inst.id.clone();
    view.add_instance(inst);
    id
}

/// Enter enters live mode in every view and Tab attaches the pane on screen. Structured rows
/// open their own view with either key. `[keybinds]` can swap the two.
#[test]
#[serial]
fn enter_goes_live_and_tab_attaches_unless_keybinds_swap_them() {
    use crate::tui::home::{keybinds, ViewMode};
    #[derive(Debug)]
    enum Expect {
        Live,
        Attach,
        AttachTerminal,
        Structured,
    }
    use Expect::*;
    use KeyCode::{Enter, Tab};
    let swapped = crate::session::Config {
        keybinds: [("activate", "Tab"), ("activate-alt", "Enter")]
            .map(|(action, key)| (action.to_string(), vec![key.to_string()]))
            .into(),
        ..Default::default()
    };
    let cases = [
        (false, ViewMode::Structured, Enter, Live),
        (false, ViewMode::Structured, Tab, Attach),
        (false, ViewMode::Terminal, Enter, Live),
        (false, ViewMode::Terminal, Tab, AttachTerminal),
        (false, ViewMode::Structured, Enter, Structured),
        (false, ViewMode::Structured, Tab, Structured),
        (true, ViewMode::Structured, Tab, Live),
        (true, ViewMode::Structured, Enter, Attach),
    ];
    for (swap, view_mode, code, expect) in cases {
        let mut env = create_test_env_empty();
        let (keymap, warnings) = if swap {
            keybinds::from_config(&swapped)
        } else {
            Default::default()
        };
        assert!(warnings.is_empty(), "{warnings:?}");
        keybinds::install(keymap);
        let id = add_session(&mut env.view, "session-one");
        if matches!(expect, Structured) {
            env.view.mutate_instance(&id, |inst| {
                inst.runtime = crate::session::View::Structured;
            });
        }
        env.view.flat_items = env.view.build_flat_items();
        env.view.cursor = 0;
        env.view.update_selected();
        env.view.view_mode = view_mode.clone();
        let action = env.view.handle_key(key(code), None);
        keybinds::install(keybinds::Keymap::default());
        let ok = match (&expect, &action) {
            (Live, Some(Action::EnterLiveSend(got)))
            | (Attach, Some(Action::AttachSession(got)))
            | (AttachTerminal, Some(Action::AttachTerminal(got, _)))
            | (Structured, Some(Action::OpenStructuredView(got))) => *got == id,
            _ => false,
        };
        assert!(
            ok,
            "swap {swap} {view_mode:?} {code:?}: expected {expect:?}, got {action:?}"
        );
    }
}

#[test]
#[serial]
fn m_in_terminal_view_targets_terminal_pane() {
    // #1554: 'm' from Terminal view opened a compose dialog targeting the agent pane,
    // sending shell commands into the agent's input box. `pending_send_target` now reflects
    // view_mode at open time, so `execute_send_message` routes to the terminal pane.
    let mut env = create_test_env_empty();
    let _id = add_session(&mut env.view, "session-one");
    env.view.flat_items = env.view.build_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();
    env.view.view_mode = crate::tui::home::ViewMode::Terminal;
    let _ = env.view.handle_key(key(KeyCode::Char('m')), None);
    assert!(
        env.view.send_message_dialog.is_some(),
        "Terminal view 'm' must open the compose dialog even when \
         the paired tmux pane hasn't spawned yet"
    );
    assert_eq!(
        env.view.pending_send_target,
        crate::tui::home::live_send::LiveSendTarget::Terminal,
        "compose dialog opened from Terminal view must target the terminal pane"
    );
}

fn structured_session_env() -> (TestEnv, String) {
    let mut env = create_test_env_empty();
    let id = add_session(&mut env.view, "acp-one");
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    env.view.flat_items = env.view.build_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();
    (env, id)
}

/// The switch-view context entry offers the opposite view: terminal for a structured row,
/// structured for an ACP-capable terminal row when the opt-in is on, and nothing for rows
/// mid-lifecycle. Accepting the switch confirm dispatches it for the stashed id.
#[test]
#[serial]
fn switch_view_target_gates_by_view_and_state() {
    use crate::session::config::update_config;
    let (mut env, id) = structured_session_env();
    let action = env.view.prompt_switch_view_for_selected();
    assert!(
        matches!(action, Some(Action::OpenStructuredView(ref sid)) if *sid == id),
        "a switch to terminal runs the Daemon preflight first, got {action:?}"
    );
    assert!(
        env.view.confirm_dialog.is_none(),
        "the Daemon's plan decides the dialog"
    );
    update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Terminal;
    })
    .unwrap();
    assert_eq!(env.view.session_switch_view_target(&id), Some(true));
    // Terminal row with an ACP-capable tool (claude): offer structured.
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Terminal;
    });
    assert_eq!(env.view.session_switch_view_target(&id), Some(false));
    let action = env.view.prompt_switch_view_for_selected();
    assert!(
        action.is_none(),
        "the structured switch confirms first, got {action:?}"
    );
    assert!(env.view.confirm_dialog.is_some());
    let action = env.view.dispatch_confirm_submit("switch_view");
    assert!(
        matches!(action, Some(Action::SwitchSessionView(ref sid, true, None)) if *sid == id),
        "expected SwitchSessionView({id}, true), got {action:?}"
    );
    // Mid-lifecycle rows are excluded.
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Creating;
    });
    assert_eq!(env.view.session_switch_view_target(&id), None);
}

/// A pending agent switch is judged by its destination agent, both ways: a
/// terminal-capable destination offers the switch even when the old tool has no
/// command, and an ACP-only destination hides it even when the old tool does.
#[test]
#[serial]
fn worker_open_uses_the_destination_agent_while_a_rebind_is_pending() {
    use crate::tui::home::WorkerOpen;
    let (mut env, id) = structured_session_env();
    env.view.mutate_instance(&id, |inst| {
        inst.tool = "worker-only".into();
        inst.agent_name = Some("claude".into());
        inst.terminal_rebind_pending = true;
    });
    assert_eq!(env.view.worker_open(&id), WorkerOpen::Switch);
    assert_eq!(env.view.session_switch_view_target(&id), Some(true));
    env.view.mutate_instance(&id, |inst| {
        inst.tool = "claude".into();
        inst.agent_name = Some("worker-only".into());
    });
    assert_eq!(env.view.worker_open(&id), WorkerOpen::WebOnly);
    assert_eq!(env.view.session_switch_view_target(&id), None);
}

/// If the Session's view changes while the Switch view dialog is open (for
/// example a switch completes in the Web dashboard), confirming must not reverse
/// it from the updated row.
#[test]
#[serial]
fn switch_view_confirmation_is_rejected_after_the_view_changes() {
    use crate::session::config::update_config;
    let (mut env, id) = structured_session_env();
    update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Terminal;
    })
    .unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Terminal;
    });
    let action = env.view.prompt_switch_view_for_selected();
    assert!(
        action.is_none(),
        "the structured switch confirms first, got {action:?}"
    );
    assert!(env.view.confirm_dialog.is_some());
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    let action = env.view.dispatch_confirm_submit("switch_view");
    assert!(
        action.is_none(),
        "a stale confirmation must not reverse the switch, got {action:?}"
    );
    assert!(env.view.pending_switch_view_session.is_none());
}

/// Pressing m on a worker row refuses entry without draining the buffered paste:
/// the paste stays in the home buffer, so the user can still see and use it.
#[test]
#[serial]
fn send_message_on_a_worker_row_keeps_buffered_paste() {
    let (mut env, id) = structured_session_env();
    env.view.pending_paste = Some("queued draft".to_string());
    let action = env.view.handle_key(key(KeyCode::Char('m')), None);
    assert!(
        matches!(action, Some(Action::OpenStructuredView(ref sid)) if *sid == id),
        "expected OpenStructuredView({id}), got {action:?}"
    );
    assert_eq!(env.view.pending_paste.as_deref(), Some("queued draft"));
    assert!(env.view.pending_paste_for_structured_view.is_empty());
}

/// In the paired Terminal view `m` composes that terminal, the pane on screen;
/// only Structured view on screen refuses entry.
#[test]
#[serial]
fn send_message_in_a_paired_terminal_view_composes_the_terminal() {
    let (mut env, _id) = structured_session_env();
    env.view.view_mode = crate::tui::home::ViewMode::Terminal;
    env.view.pending_paste = Some("queued draft".to_string());
    let action = env.view.handle_key(key(KeyCode::Char('m')), None);
    assert!(action.is_none(), "{action:?}");
    assert!(env.view.send_message_dialog.is_some());
    assert_eq!(
        env.view.pending_send_target,
        crate::tui::home::live_send::LiveSendTarget::Terminal
    );
    assert!(env.view.pending_paste_for_structured_view.is_empty());
}

/// A failed fork, a mid-lifecycle row and a Daemon that refuses writes hold
/// the switch offer; a healthy row still offers it.
#[test]
#[serial]
fn worker_open_holds_the_switch_when_it_cannot_be_honoured() {
    use crate::tui::home::WorkerOpen;
    let (mut env, id) = structured_session_env();
    env.view.mutate_instance(&id, |inst| {
        inst.tool = "claude".into();
        inst.status = crate::session::Status::Stopped;
    });
    assert_eq!(env.view.worker_open(&id), WorkerOpen::Switch);
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Error;
        inst.fork_pending = Some("parent".into());
    });
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ForkFailed);
    env.view
        .mutate_instance(&id, |inst| inst.status = crate::session::Status::Stopped);
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ForkFailed);
    // Read-only and City Hall refuse the switch before the fork branch, so the
    // failed-fork message never offers a Restart they cannot use.
    env.view.session_feed.set_read_only_for_test(true);
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ReadOnly);
    env.view.session_feed.set_read_only_for_test(false);
    env.view.session_feed.set_cityhall_for_test(true);
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ReadOnly);
    env.view.session_feed.set_cityhall_for_test(false);
    env.view.mutate_instance(&id, |inst| {
        inst.fork_pending = None;
        inst.status = crate::session::Status::Creating;
    });
    assert_eq!(env.view.worker_open(&id), WorkerOpen::InTransition);
    env.view
        .mutate_instance(&id, |inst| inst.status = crate::session::Status::Stopped);
    env.view.session_feed.set_read_only_for_test(true);
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ReadOnly);
    env.view.session_feed.set_read_only_for_test(false);
    env.view.session_feed.set_cityhall_for_test(true);
    assert_eq!(env.view.worker_open(&id), WorkerOpen::ReadOnly);
}

/// A whitespace-only Enter freezes nothing: the composer trims the text and
/// sends nothing, so a frozen segment of spaces would stop the replay on every
/// mount and hold back the segments after it.
#[test]
fn a_whitespace_only_enter_freezes_no_segment() {
    let mut pending = crate::tui::home::PendingStructuredInput::default();
    pending.push_str("   ");
    pending.submit();
    let (completed, draft) = pending.into_parts();
    assert!(completed.is_empty(), "no segment for what submits nothing");
    assert_eq!(
        draft.text, "   ",
        "the text stays the draft the reader can edit"
    );
}

/// With no TUI structured view to deliver a per-Session draft, `m` on a
/// Structured row keeps the buffered paste in the home buffer instead of
/// moving it into a draft that nothing can drain.
#[test]
#[serial]
fn send_message_keeps_buffered_paste_per_session() {
    let (mut env, id_a) = structured_session_env();
    env.view.pending_paste = Some("session a draft".to_string());
    env.view.handle_key(key(KeyCode::Char('m')), None);
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("session a draft"),
        "the buffered paste stays in the home buffer"
    );
    assert!(
        env.view.pending_paste_for_structured_view.is_empty(),
        "no per-Session draft is created for {id_a}"
    );
    let other = add_session(&mut env.view, "acp-two");
    env.view.mutate_instance(&other, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    env.view.flat_items = env.view.build_flat_items();
    env.view.pending_paste = Some("session b draft".to_string());
    // Select the other structured session and press 'm' again.
    env.view.select_session_by_id(&other);
    env.view.handle_key(key(KeyCode::Char('m')), None);
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("session b draft"),
        "the new target's paste stays in the home buffer"
    );
    assert!(
        env.view.pending_paste_for_structured_view.is_empty(),
        "no per-Session draft is created for {other}"
    );
}
