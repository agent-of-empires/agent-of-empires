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
    env.view.prompt_switch_view_for_selected();
    assert!(
        env.view.confirm_dialog.is_some(),
        "switch must confirm first (history is destroyed)"
    );
    let action = env.view.dispatch_confirm_submit("switch_view");
    assert!(
        matches!(action, Some(Action::SwitchSessionView(ref sid)) if *sid == id),
        "expected SwitchSessionView({id}), got {action:?}"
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
    // Mid-lifecycle rows are excluded.
    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Creating;
    });
    assert_eq!(env.view.session_switch_view_target(&id), None);
}

/// A second buffered paste for the same structured session appends instead of replacing:
/// the earlier paste belongs to a failed activation still waiting to drain.
#[test]
#[serial]
fn send_message_merges_buffered_paste_for_same_session() {
    let (mut env, id) = structured_session_env();
    env.view.pending_paste = Some("first ".to_string());
    env.view.handle_key(key(KeyCode::Char('m')), None);
    env.view.pending_paste = Some("second".to_string());
    env.view.handle_key(key(KeyCode::Char('m')), None);
    assert_eq!(
        env.view
            .pending_paste_for_structured_view
            .get(&id)
            .map(crate::tui::home::PendingStructuredInput::text),
        Some("first second".to_string()),
        "same-target paste must merge into the buffered text"
    );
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

/// A paste captured for another structured session gets its own entry, so the earlier
/// target's unsent draft survives and neither session's draft leaks into the other.
#[test]
#[serial]
fn send_message_keeps_buffered_paste_per_session() {
    let (mut env, id_a) = structured_session_env();
    env.view.pending_paste = Some("session a draft".to_string());
    env.view.handle_key(key(KeyCode::Char('m')), None);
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
        env.view
            .pending_paste_for_structured_view
            .get(&other)
            .map(crate::tui::home::PendingStructuredInput::text),
        Some("session b draft".to_string()),
        "the new target owns its own draft"
    );
    assert_eq!(
        env.view
            .pending_paste_for_structured_view
            .get(&id_a)
            .map(crate::tui::home::PendingStructuredInput::text),
        Some("session a draft".to_string()),
        "the previous target's unsent draft must survive the switch"
    );
}
