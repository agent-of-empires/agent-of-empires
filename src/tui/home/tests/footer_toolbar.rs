//! The footer hint bar is a clickable toolbar: each shortcut renders a
//! hit rect paired with the key it synthesizes, a click dispatches that
//! key through the normal handler, and hover highlights the button.
use super::*;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn render_at(env: &mut TestEnv, w: u16, h: u16) {
    let theme = crate::tui::styles::load_theme("empire");
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            env.view.render(f, area, &theme, None);
        })
        .unwrap();
}

fn button_key(env: &TestEnv, code: KeyCode) -> Option<KeyEvent> {
    env.view
        .footer_buttons
        .iter()
        .find(|(k, _)| k.code == code)
        .map(|(k, _)| *k)
}

/// Each rendered shortcut produces a hit rect carrying the equivalent key: a click inside
/// one resolves to that key and dispatching it runs the keypress's action, hover tracks the
/// button under the pointer, and an open non-live overlay (help) blocks footer and sidebar
/// clicks behind it.
#[test]
#[serial]
fn buttons_map_clicks_hover_and_yield_to_overlays() {
    let mut env = create_test_env_with_sessions(3);
    render_at(&mut env, 120, 12);

    // New / View / Group / Cmds are always present in the home view.
    assert_eq!(
        button_key(&env, KeyCode::Char('n')).map(|k| k.modifiers),
        Some(KeyModifiers::NONE),
        "New maps to a plain 'n'"
    );
    let cmds = button_key(&env, KeyCode::Char('k')).expect("Cmds button present");
    assert_eq!(cmds.modifiers, KeyModifiers::CONTROL, "Cmds maps to Ctrl+K");

    let (new_key, new_rect) = env
        .view
        .footer_buttons
        .iter()
        .find(|(k, _)| k.code == KeyCode::Char('n'))
        .cloned()
        .expect("New button rect");
    assert_eq!(
        env.view
            .footer_button_at(new_rect.x, new_rect.y)
            .map(|k| k.code),
        Some(KeyCode::Char('n'))
    );
    assert!(
        env.view
            .footer_button_at(new_rect.x, new_rect.y + 5)
            .is_none(),
        "a click off the footer row hits no button"
    );

    let (hover_key, rect) = env.view.footer_buttons[1];
    assert!(env.view.footer_hover.is_none());
    assert!(
        env.view.handle_hover(rect.x + 1, rect.y),
        "moving onto a button is a hover change"
    );
    assert_eq!(env.view.footer_hover, Some(hover_key));
    assert!(
        !env.view.handle_hover(rect.x, rect.y),
        "same button, no change"
    );
    assert!(env.view.handle_hover(rect.x, rect.y.saturating_sub(5)));
    assert!(
        env.view.footer_hover.is_none(),
        "leaving the footer clears hover"
    );

    assert!(env.view.new_dialog.is_none());
    env.view.handle_key(new_key, None);
    assert!(
        env.view.new_dialog.is_some(),
        "clicking New opens the new-session dialog"
    );
    env.view.new_dialog = None;

    env.view.show_help = true;
    assert!(
        env.view.has_non_live_send_overlay(),
        "help screen is a non-live overlay"
    );
    assert!(
        env.view.footer_button_at(new_rect.x, new_rect.y).is_none(),
        "footer click is blocked while an overlay owns the screen"
    );
    assert!(
        !env.view.handle_sidebar_collapse_click(0, 0),
        "sidebar toggle is blocked while an overlay owns the screen"
    );
}

/// A creation in flight outranks a version skew, so `r` cannot restart the Daemon under it.
#[test]
#[serial]
fn a_pending_creation_hides_a_version_skew_and_the_r_restart() {
    use crate::tui::dialogs::{DaemonAttention as A, SkewRemedy};
    use crate::tui::session_feed::{SidebarSource, VersionMismatch};
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    let daemon = crate::daemon::DaemonIncarnation::sample("old");
    env.view
        .session_feed
        .set_version_mismatch_for_test(Some(VersionMismatch {
            attention: A::VersionSkew(SkewRemedy::Restart(daemon)),
            detail: "v1.0.0, AoE is v1.0.1".into(),
        }));
    env.view.pending_creation = Some(crate::tui::home::PendingCreation {
        request: crate::tui::home::CreationRequest {
            data: Default::default(),
            trust_hooks: None,
            trust_review: None,
            skip_on_create: false,
        },
        daemon_id: None,
        request_key: "creation".into(),
        origin_epoch: "test".into(),
        cancel_requested: false,
        cancel_sent: false,
        outcome_unknown: false,
        confirmation: None,
        reload_retry_at: None,
    });
    assert_eq!(env.view.daemon_attention(), None);

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), None);
    assert!(env.view.connections_view.is_some());
    let action = env.view.handle_key(key(KeyCode::Char('r')), None);
    assert!(
        !matches!(action, Some(Action::RestartDaemon(_))),
        "{action:?}"
    );
}

/// With the Daemon offline, the home screen is the Connections hub in its offline state:
/// what still works, why, and today's r to reconnect.
#[test]
#[serial]
fn an_offline_daemon_takes_over_the_home_screen_as_connections() {
    let mut env = create_test_env_with_sessions(1);
    env.view.set_sidebar_source(
        crate::tui::session_feed::SidebarSource::Disconnected,
        Some("connect ECONNREFUSED"),
    );
    let screen = render_home_to_string(&mut env.view, 120, 30);
    for shown in [
        "Connections",
        "Not responding",
        "keep running in tmux",
        "connect ECONNREFUSED",
        "[ r Reconnect ]",
    ] {
        assert!(screen.contains(shown), "{shown:?}\n{screen}");
    }
    assert!(!screen.contains("Runtime unavailable"), "{screen}");
}

/// A worker row in Structured view offers the switch to terminal; a Web-only row
/// names that it opens only in the Web dashboard; in Terminal view it goes live.
#[test]
#[serial]
fn opening_hints_follow_the_view_on_screen() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    for (mode, label, live) in [
        (ViewMode::Structured, "Switch", false),
        (ViewMode::Terminal, "Attach", true),
    ] {
        env.view.view_mode = mode;
        let shown = render_home_to_string(&mut env.view, 160, 24);
        let footer = shown.lines().last().unwrap_or_default();
        assert!(footer.contains(label), "{footer}");
        assert_eq!(footer.contains("Live"), live, "{footer}");
    }
    env.view
        .mutate_instance(&id, |inst| inst.tool = "worker-only".into());
    env.view.view_mode = ViewMode::Structured;
    let shown = render_home_to_string(&mut env.view, 160, 24);
    let footer = shown.lines().last().unwrap_or_default();
    assert!(footer.contains("Web only"), "{footer}");
    assert!(!footer.contains("Switch"), "{footer}");

    // A pending fork holds the switch in both the footer and the context menu.
    env.view.mutate_instance(&id, |inst| {
        inst.tool = "claude".into();
        inst.fork_pending = Some("parent-acp".into());
        inst.acp_session_id = None;
    });
    let shown = render_home_to_string(&mut env.view, 160, 24);
    let footer = shown.lines().last().unwrap_or_default();
    assert!(!footer.contains("Switch"), "{footer}");
    assert_eq!(env.view.session_switch_view_target(&id), None);

    // A worker row cannot send buffered paste, so the hint is informational.
    env.view.pending_paste = Some("queued draft".into());
    let shown = render_home_to_string(&mut env.view, 160, 24);
    let footer = shown.lines().last().unwrap_or_default();
    assert!(footer.contains("12 buffered"), "{footer}");
    assert!(!footer.contains("send 12"), "{footer}");
    assert!(
        button_key(&env, KeyCode::Char('m')).is_none(),
        "a worker row must not bind m to send"
    );
}

/// The stopped worker placeholder points at the Web dashboard when this build
/// and plugin can open it, otherwise at the complete CLI attach command.
#[test]
#[serial]
fn stopped_worker_preview_names_the_available_destination() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
        inst.status = crate::session::Status::Stopped;
    });
    let shown = render_home_to_string(&mut env.view, 160, 24);
    assert!(shown.contains("Stopped"), "{shown}");
    if crate::tui::home::input::dashboard_available() {
        assert!(shown.contains("Web dashboard"), "{shown}");
    } else {
        assert!(shown.contains(&format!("`aoe acp attach {id}`")), "{shown}");
        assert!(!shown.contains("Web dashboard"), "{shown}");
    }
}

/// The structured preview placeholder names the available destination with
/// Web enabled or disabled.
#[test]
#[serial]
fn structured_preview_placeholder_names_the_available_destination() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
    });
    let shown = render_home_to_string(&mut env.view, 160, 24);
    assert!(shown.contains("Structured view"), "{shown}");
    if crate::tui::home::dashboard_available() {
        assert!(shown.contains("the Web dashboard"), "{shown}");
    } else {
        assert!(shown.contains(&format!("`aoe acp attach {id}`")), "{shown}");
        assert!(!shown.contains("the Web dashboard"), "{shown}");
    }
}

/// A paired Tool view has no compose target for a worker Session, so the
/// stored paste is informational and `m` is unbound.
#[test]
#[serial]
fn worker_footer_tool_view_keeps_paste_informational() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.selected_session.clone().unwrap();
    env.view.mutate_instance(&id, |inst| {
        inst.runtime = crate::session::View::Structured;
        inst.tool = "claude".into();
    });
    env.view.view_mode = ViewMode::Tool("tool".into());
    env.view.pending_paste = Some("queued draft".into());
    let shown = render_home_to_string(&mut env.view, 160, 24);
    let footer = shown.lines().last().unwrap_or_default();
    assert!(footer.contains("12 buffered"), "{footer}");
    assert!(!footer.contains("send 12"), "{footer}");
    assert!(button_key(&env, KeyCode::Char('m')).is_none());
}
