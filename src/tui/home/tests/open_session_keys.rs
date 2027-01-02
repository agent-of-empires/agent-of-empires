/// Tests for the keys that open a Session.
use super::*;
use crate::tui::home::input::STRUCTURED_VIEW_IS_IN_WEB;

fn add_session(view: &mut HomeView, title: &str) -> String {
    let mut inst = Instance::new(title, "/tmp/test");
    inst.source_profile = "test".to_string();
    let id = inst.id.clone();
    view.add_instance(inst);
    id
}

/// Enter enters live mode and Tab attaches the pane on screen. `[keybinds]` can swap the two.
#[test]
#[serial]
fn enter_goes_live_and_tab_attaches_unless_keybinds_swap_them() {
    use crate::tui::home::{keybinds, PaneView};
    #[derive(Debug)]
    enum Expect {
        Live,
        Attach,
        AttachTerminal,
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
        (false, PaneView::Agent, Enter, Live),
        (false, PaneView::Agent, Tab, Attach),
        (false, PaneView::Terminal, Enter, Live),
        (false, PaneView::Terminal, Tab, AttachTerminal),
        (true, PaneView::Agent, Tab, Live),
        (true, PaneView::Agent, Enter, Attach),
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
        env.view.flat_items = env.view.build_flat_items();
        env.view.cursor = 0;
        env.view.update_selected();
        env.view.view_mode = view_mode.clone();
        let action = env.view.handle_key(key(code), None);
        keybinds::install(keybinds::Keymap::default());
        let ok = match (&expect, &action) {
            (Live, Some(Action::EnterLiveSend(got)))
            | (Attach, Some(Action::AttachSession(got)))
            | (AttachTerminal, Some(Action::AttachTerminal(got, _))) => *got == id,
            _ => false,
        };
        assert!(
            ok,
            "swap {swap} {view_mode:?} {code:?}: expected {expect:?}, got {action:?}"
        );
    }
}

/// A worker-runtime row has no terminal in the TUI: Enter, Tab and m refuse
/// and point at the Web dashboard without consuming buffered paste.
#[test]
#[serial]
fn worker_row_refuses_opening_and_keeps_buffered_paste() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    env.view.flat_items = env.view.build_flat_items();
    env.view.select_session_by_id(&id);
    env.view.pending_paste = Some("draft".to_string());
    for code in [KeyCode::Enter, KeyCode::Tab, KeyCode::Char('m')] {
        env.view.status_flash = None;
        assert_eq!(env.view.handle_key(key(code), None), None, "{code:?}");
        assert_eq!(
            env.view.status_flash_text(),
            Some(STRUCTURED_VIEW_IS_IN_WEB),
            "{code:?}"
        );
    }
    assert_eq!(env.view.pending_paste.as_deref(), Some("draft"));
}

#[test]
#[serial]
fn worker_row_renders_web_badge_and_placeholder() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    env.view.flat_items = env.view.build_flat_items();
    env.view.select_session_by_id(&id);
    let shown = render_home_to_string(&mut env.view, 160, 24);
    assert!(shown.contains("[Web]"), "{shown}");
    assert!(shown.contains(STRUCTURED_VIEW_IS_IN_WEB), "{shown}");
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
    env.view.view_mode = crate::tui::home::PaneView::Terminal;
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
