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

#[test]
#[serial]
fn trash_footer_scroll_preserves_sidebar_selection() {
    for strict in [false, true] {
        let mut env = create_test_env_with_sessions(2);
        let id = env.view.instance_at(0).id.clone();
        env.view.mutate_instance(&id, |inst| {
            inst.trashed_at = Some(crate::time::Timestamp::now())
        });
        env.view.trashed_section_collapsed = false;
        env.view.rebuild_flat_items();
        env.view.select_session_by_id(&id);
        env.view.strict_hotkeys = strict;
        render_at(&mut env, 200, 30);
        env.view.preview_text_view = super::super::PreviewTextView {
            pane: ratatui::layout::Rect::new(30, 1, 80, 10),
            first_line: 190,
            total_lines: 200,
        };
        let cursor = env.view.cursor;
        for code in [KeyCode::PageUp, KeyCode::PageDown] {
            let (_, rect) = env
                .view
                .footer_buttons
                .iter()
                .find(|(key, _)| key.code == code)
                .copied()
                .unwrap();
            let key = env.view.footer_button_at(rect.x, rect.y).unwrap();
            assert_eq!(env.view.handle_key(key, None), None);
            assert_eq!(env.view.cursor, cursor);
            assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
            assert!(!env.view.retained_reader_focused());
            if code == KeyCode::PageUp {
                assert!(
                    env.view.retained_scroll_offset > 0,
                    "Earlier must scroll retained content"
                );
            } else {
                assert_eq!(env.view.retained_scroll_offset, 0);
            }
        }
    }
}

/// Strict-hotkey mode shifts the chords: Diff becomes Ctrl+D and Delete
/// becomes an uppercase 'D', and the buttons synthesize those exactly.
/// Rendered wide enough that every hint fits beside the tips badge.
#[test]
#[serial]
fn strict_mode_buttons_carry_shifted_chords() {
    let mut env = create_test_env_with_sessions(3);
    env.view.strict_hotkeys = true;
    render_at(&mut env, 160, 12);

    let diff = button_key(&env, KeyCode::Char('d')).expect("Diff button (strict ^D)");
    assert_eq!(
        diff.modifiers,
        KeyModifiers::CONTROL,
        "strict Diff is Ctrl+D"
    );
    assert!(
        button_key(&env, KeyCode::Char('D')).is_some(),
        "strict Delete is an uppercase D"
    );
}

/// Live mode replaces footer buttons with the configured chord hints.
#[test]
#[serial]
fn live_send_banner_names_space_chords_and_hides_buttons() {
    let mut env = create_test_env_with_sessions(3);
    render_at(&mut env, 120, 12);
    assert!(!env.view.footer_buttons.is_empty());

    env.view.cursor = 1;
    env.view.update_selected();
    let id = match env.view.flat_items.get(1) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected a session at flat_items[1]"),
    };
    env.view.live_send = Some(crate::tui::home::live_send::LiveSendState {
        session_id: id,
        title: "s".to_string(),
        tmux_name: "fake".to_string(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list("M-Space,C-q"),
        leader: crate::tui::home::live_send::parse_chord("C-Space"),
    });
    let screen = render_home_to_string(&mut env.view, 120, 12);
    assert!(screen.contains("Alt+Space / Ctrl+Q to exit"), "{screen}");
    assert!(screen.contains("Ctrl+Space menu"), "{screen}");
    assert!(
        env.view.footer_buttons.is_empty(),
        "live-send banner replaces the footer toolbar"
    );
    assert_eq!(env.view.footer_button_at(0, 11), None);

    env.view.live_send_pending_leader = true;
    let screen = render_home_to_string(&mut env.view, 120, 12);
    assert!(screen.contains("Ctrl+Space:"), "{screen}");
}

/// The running server status outlasts the other priority-0 hints: at 48 columns with tips
/// and a committed search, the search cue fills the space `?` would need, not the status.
#[test]
#[serial]
fn running_web_status_survives_a_committed_search_on_a_narrow_footer() {
    let mut env = create_test_env_with_sessions(3);
    // A healthy runtime, so the R entry carries the Web dashboard rather than a Daemon limit.
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.tips_unseen = 3;
    for c in ['/', 's', 'e', 's', 's'] {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    let shown = |env: &TestEnv, code| env.view.footer_buttons.iter().any(|(k, _)| k.code == code);
    render_at(&mut env, 48, 12);
    assert!(shown(&env, KeyCode::Char('n')), "search cue kept");
    assert!(!shown(&env, KeyCode::Char('R')), "idle hint drops first");
    env.view.serve_running = true;
    render_at(&mut env, 48, 12);
    assert!(shown(&env, KeyCode::Char('R')), "running status kept");
    assert!(shown(&env, KeyCode::Enter), "Enter kept");
}

/// The web dashboard entry and New survive the narrow footers the bar is tuned for: with a
/// tips badge showing, `R` (strict: Ctrl+R), New and Msg stay at 80 and 60 columns, and
/// Pin, now below them, is the one that drops.
#[test]
#[serial]
fn web_entry_and_new_survive_narrow_footers() {
    let mut env = create_test_env_with_sessions(1);
    env.view.tips_unseen = 3;
    let plain = |c| (KeyCode::Char(c), KeyModifiers::NONE);
    for (strict, width, pin_kept) in [
        (false, 120, true),
        (false, 80, false),
        (false, 60, false),
        (true, 80, false),
    ] {
        env.view.strict_hotkeys = strict;
        render_at(&mut env, width, 12);
        let shown = |(code, modifiers): (KeyCode, KeyModifiers)| {
            env.view
                .footer_buttons
                .iter()
                .any(|(k, _)| k.code == code && k.modifiers == modifiers)
        };
        let (web, new, msg, pin) = if strict {
            (
                (KeyCode::Char('r'), KeyModifiers::CONTROL),
                plain('N'),
                plain('M'),
                plain('F'),
            )
        } else {
            (plain('R'), plain('n'), plain('m'), plain('f'))
        };
        let case = format!("strict={strict} width={width}");
        assert!(shown(web), "web entry kept: {case}");
        assert!(shown(new), "New kept: {case}");
        assert!(shown(msg), "Msg kept: {case}");
        assert_eq!(shown(pin), pin_kept, "Pin: {case}");
    }
}

/// R opens Connections rather than going straight to the Web dashboard; Enter on the Web
/// dashboard row reaches today's flow. The footer no longer carries a separate runtime label.
#[test]
#[serial]
fn r_opens_connections_and_enter_reaches_the_web_dashboard() {
    let mut env = create_test_env_with_sessions(1);
    // A healthy runtime, so the hub has just the Web dashboard row.
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    let screen = render_home_to_string(&mut env.view, 160, 12);
    for gone in ["Runtime ready", "Runtime read-only", "Connecting runtime"] {
        assert!(!screen.contains(gone), "{gone}\n{screen}");
    }

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), None);
    assert!(env.view.connections_view.is_some(), "R opens Connections");
    assert!(
        env.view.serve_view.is_none(),
        "not the Web dashboard flow directly"
    );
    let screen = render_home_to_string(&mut env.view, 160, 40);
    assert!(screen.contains("Connections"), "{screen}");
    // The open hub follows the dashboard rather than its state when R was pressed.
    env.view.serve_running = true;
    let screen = render_home_to_string(&mut env.view, 160, 40);
    assert!(!screen.contains("Off \u{00B7} use AoE"), "{screen}");

    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.connections_view.is_none());
    assert!(
        env.view.serve_view.is_some(),
        "Enter opens the Web dashboard flow"
    );
}

/// A connected Daemon on another aoe version keeps the home screen; the footer and the
/// Connections row say so, and a City Hall client is left alone.
#[test]
#[serial]
fn a_connected_daemon_on_another_version_shows_outdated_without_a_takeover() {
    use crate::tui::dialogs::{DaemonAttention as A, SkewRemedy};
    use crate::tui::session_feed::{SidebarSource, VersionMismatch};
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    let skew = A::VersionSkew(SkewRemedy::Command);
    env.view
        .session_feed
        .set_version_mismatch_for_test(Some(VersionMismatch {
            attention: skew,
            detail: "v1.22.0, AoE is v1.22.1".into(),
        }));
    assert_eq!(env.view.daemon_attention(), Some(skew));

    let screen = render_home_to_string(&mut env.view, 160, 40);
    assert!(screen.contains("Daemon outdated"), "{screen}");
    assert!(!screen.contains("Not responding"), "{screen}");

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), None);
    let screen = render_home_to_string(&mut env.view, 160, 40);
    for shown in ["Outdated", "v1.22.0, AoE is v1.22.1", "aoe serve --restart"] {
        assert!(screen.contains(shown), "{shown:?}\n{screen}");
    }
    assert!(!screen.contains("[ r"), "{screen}");

    env.view.session_feed.set_cityhall_for_test(true);
    assert_eq!(env.view.daemon_attention(), None);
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

/// The committed-search cue and New follow the effective keys. An overridden search-next is
/// what "next" sends and New keeps the bare `n` it no longer shares; an unbound search-next
/// leaves an Esc button that clears the search.
#[test]
#[serial]
fn committed_search_footer_follows_keybind_overrides() {
    use crate::tui::home::keybinds;
    for next in [vec!["F8".to_string()], vec![]] {
        let mut env = create_test_env_with_sessions(3);
        let config = crate::session::Config {
            keybinds: [("search-next".to_string(), next.clone())].into(),
            ..Default::default()
        };
        let (keymap, warnings) = keybinds::from_config(&config);
        assert!(warnings.is_empty(), "{warnings:?}");
        keybinds::install(keymap);
        for c in ['/', 's', 'e', 's', 's'] {
            env.view.handle_key(key(KeyCode::Char(c)), None);
        }
        env.view.handle_key(key(KeyCode::Enter), None);
        assert!(env.view.search_matches.len() > 1, "{next:?}");
        render_at(&mut env, 200, 12);

        if next.is_empty() {
            let esc = button_key(&env, KeyCode::Esc).expect("Esc clears the search");
            env.view.handle_key(esc, None);
            assert!(env.view.search_query.value().is_empty(), "Esc cleared");
        } else {
            assert!(button_key(&env, KeyCode::Char('n')).is_some());
            let next = button_key(&env, KeyCode::F(8)).expect("next sends F8");
            env.view.handle_key(next, None);
            assert_eq!(env.view.search_match_index, 1, "F8 cycled");
            render_at(&mut env, 200, 12);
        }
        let new = button_key(&env, KeyCode::Char('n')).expect("New keeps bare n");
        env.view.handle_key(new, None);
        assert!(env.view.new_dialog.is_some(), "{next:?}: New opened");
    }
}

/// With new-session unbound, New falls back to new-from-selection only while a session or
/// group is selected, since that action creates nothing without one.
#[test]
#[serial]
fn new_button_falls_back_only_with_a_selection() {
    use crate::tui::home::keybinds;
    for sessions in [0, 3] {
        let mut env = if sessions == 0 {
            create_test_env_empty()
        } else {
            create_test_env_with_sessions(sessions)
        };
        let config = crate::session::Config {
            keybinds: [("new-session".to_string(), vec![])].into(),
            ..Default::default()
        };
        let (keymap, warnings) = keybinds::from_config(&config);
        assert!(warnings.is_empty(), "{warnings:?}");
        keybinds::install(keymap);
        render_at(&mut env, 200, 12);
        let selected = env.view.selected_session.is_some() || env.view.selected_group.is_some();
        assert_eq!(selected, sessions > 0, "fixture selection");
        assert_eq!(
            button_key(&env, KeyCode::Char('N')).is_some(),
            selected,
            "{sessions} sessions"
        );
    }
}

/// The footer's `web ↗` link shows only while the dashboard is served and the runtime is
/// connected, never names the URL, records an OSC 8 target, and only fills leftover width:
/// where it doesn't fit, the footer is what it was without it.
#[test]
#[serial]
fn web_link_shows_only_for_a_served_dashboard_and_never_displaces_the_footer() {
    use crate::tui::session_feed::SidebarSource;
    let url = "http://127.0.0.1:8080/?token=secret";
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    // (running, url, connected, shown)
    for (running, has_url, connected, shown) in [
        (true, true, true, true),
        (false, true, true, false),
        (true, false, true, false),
        (true, true, false, false),
    ] {
        let case = format!("running={running} url={has_url} connected={connected}");
        env.view.serve_running = running;
        env.view.serve_url = has_url.then(|| url.to_owned());
        let source = if connected {
            SidebarSource::Daemon
        } else {
            SidebarSource::Disconnected
        };
        env.view.set_sidebar_source(source, None);
        let screen = render_home_to_string(&mut env.view, 200, 12);
        assert_eq!(screen.contains("web \u{2197}"), shown, "{case}\n{screen}");
        assert_eq!(env.view.web_link_rect.is_some(), shown, "{case}");
        assert!(!screen.contains("secret"), "{case}\n{screen}");
        let cells = env.view.hyperlink_cells.lock().unwrap();
        assert_eq!(!cells.is_empty(), shown, "{case}: OSC 8 target");
    }

    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    for width in [200, 80, 60] {
        env.view.serve_url = None;
        render_at(&mut env, width, 12);
        let without = env.view.footer_buttons.clone();
        env.view.serve_url = Some(url.to_owned());
        render_at(&mut env, width, 12);
        let with: Vec<_> = env.view.footer_buttons.clone();
        assert_eq!(with, without, "width={width}: other entries unchanged");
        assert_eq!(
            env.view.web_link_rect.is_some(),
            width == 200,
            "width={width}"
        );
    }
}

/// Clicking the link, or picking "Open web dashboard" in the palette, opens the probed URL
/// through `open_url` and flashes without the token. A click elsewhere opens nothing.
#[test]
#[serial]
fn web_link_click_and_palette_entry_open_the_dashboard() {
    use crate::tui::session_feed::SidebarSource;
    let url = "http://127.0.0.1:8080/?token=secret";
    let dir = tempfile::tempdir().unwrap();
    let opened = dir.path().join("opened.txt");
    let _env = crate::session::test_support::EnvGuard::set(&[("AOE_OPEN_URL_TO", &opened)]);
    let read = || std::fs::read_to_string(&opened).unwrap_or_default();
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.serve_url = Some(url.to_owned());
    render_at(&mut env, 200, 12);

    let rect = env.view.web_link_rect.expect("link drawn");
    assert!(!env
        .view
        .handle_web_link_click(rect.x, rect.y.saturating_sub(1)));
    assert_eq!(read(), "");
    assert!(env.view.handle_web_link_click(rect.right() - 1, rect.y));
    assert_eq!(read(), format!("{url}\n"));
    let flash = env.view.status_flash_text().unwrap_or_default().to_owned();
    assert_eq!(flash, "opened the web dashboard");

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "open web dashboard".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.command_palette.is_none());
    assert_eq!(read(), format!("{url}\n{url}\n"));

    // With no dashboard served the palette offers no such entry.
    env.view.serve_running = false;
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "open web dashboard".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    let screen = render_home_to_string(&mut env.view, 200, 30);
    assert!(!screen.contains("Open web dashboard"), "{screen}");
}
