//! Key handling, cursor and page navigation, and watcher refresh.

use super::*;

#[test]
fn duplicate_session_ids_are_excluded_from_home_map() {
    let mut first = Instance::new("first", "/tmp/first");
    first.id = "duplicate-id".to_string();
    first.source_profile = "alpha".to_string();
    let mut second = first.clone();
    second.source_profile = "beta".to_string();
    let unique = Instance::new("unique", "/tmp/unique");
    let unique_id = unique.id.clone();

    let map = HomeView::build_instances_map(vec![first, unique, second]);

    assert!(!map.contains_key("duplicate-id"));
    assert!(map.contains_key(&unique_id));
}

#[test]
#[serial]
fn rewire_disk_subscriptions_is_noop_without_tokio_runtime() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let _storage = Storage::new_unwatched("test").unwrap();
    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    let current = vec!["test".to_string()];

    assert!(
        view.disk_watch.handles.is_empty(),
        "construction outside a tokio runtime must not prewire subscriptions"
    );
    view.rewire_disk_subscriptions(&current);
    assert!(
        view.disk_watch.handles.is_empty(),
        "rewire outside a tokio runtime must stay a no-op for lib tests"
    );
    assert!(
        !view
            .disk_watch
            .dirty
            .load(std::sync::atomic::Ordering::Acquire),
        "the noop branch must leave disk_dirty clear outside a runtime"
    );
}

/// Watcher refreshes stash the latest theme for the tick loop and never reopen the hotkey
/// warning; interactive refreshes do the reverse.
#[test]
#[serial]
fn refresh_origin_controls_hotkey_warning_and_theme_stash() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let _storage = Storage::new_unwatched("test").unwrap();
    let global_config = crate::session::get_app_dir().unwrap().join("config.toml");
    let write_config = |theme: &str| {
        std::fs::write(
            &global_config,
            format!(
                "[theme]\nname = \"{theme}\"\n\n[tools.alpha]\ncommand = \"alpha\"\nhotkey = \"Ctrl+g\"\n"
            ),
        )
        .unwrap();
    };
    write_config("dracula");

    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["alpha"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    assert!(
        view.info_dialog.is_some(),
        "precondition: initial load shows warning dialog"
    );
    assert!(
        view.pending_watcher_theme.is_none(),
        "HomeView::new must not stash a pending watcher theme"
    );
    view.info_dialog = None;

    view.refresh_from_config(crate::tui::home::ConfigRefreshOrigin::Watcher);
    assert!(
        view.info_dialog.is_none(),
        "watcher-driven refresh must not reopen the hotkey warning dialog"
    );
    assert_eq!(view.pending_watcher_theme.as_deref(), Some("dracula"));

    write_config("empire");
    view.refresh_from_config(crate::tui::home::ConfigRefreshOrigin::Watcher);
    assert_eq!(
        view.pending_watcher_theme.as_deref(),
        Some("empire"),
        "a second watcher refresh must overwrite the stale stash"
    );
    assert_eq!(view.take_pending_watcher_theme().as_deref(), Some("empire"));
    assert!(
        view.take_pending_watcher_theme().is_none(),
        "take must drain the stash so one refresh dispatches at most one set_theme"
    );

    view.refresh_from_config(crate::tui::home::ConfigRefreshOrigin::Interactive);
    assert!(
        view.info_dialog.is_some(),
        "interactive refresh must still surface the hotkey warning dialog"
    );
    assert!(
        view.pending_watcher_theme.is_none(),
        "interactive refresh must not stash a pending theme"
    );
}

#[test]
#[serial]
fn watcher_refresh_stashes_global_theme_not_profile_override() {
    use crate::session::config::profile_config::{save_profile_config, ProfileConfig};
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let _storage = Storage::new_unwatched("test").unwrap();

    let global_config = crate::session::get_app_dir().unwrap().join("config.toml");
    std::fs::write(&global_config, "[theme]\nname = \"dracula\"\n").unwrap();

    let profile_overrides: ProfileConfig =
        serde_json::from_value(serde_json::json!({"theme": {"name": "empire"}}))
            .expect("legacy hand-edited overrides may carry a theme key even though theme is global by contract");
    save_profile_config("test", &profile_overrides).unwrap();

    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    assert!(
        view.pending_watcher_theme.is_none(),
        "precondition: HomeView::new must not stash a pending watcher theme"
    );

    view.refresh_from_config(crate::tui::home::ConfigRefreshOrigin::Watcher);
    assert_eq!(
        view.pending_watcher_theme.as_deref(),
        Some("dracula"),
        "watcher path must stash the global theme name via resolve_theme_name; a stale per-profile theme override (legacy or hand-edited) must not mask the global value"
    );
}

#[test]
#[serial]
fn preview_info_follows_flag_and_never_auto_shows_in_live() {
    // Info-header visibility is purely the persisted `show_preview_info` toggle, so live
    // mode must not change it in either direction.
    use crate::tui::home::live_send::{LiveSendState, LiveSendTarget};
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    env.view.view_mode = ViewMode::Structured;
    let theme = load_theme("empire");

    let render_to_string = |view: &mut HomeView| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                view.render(f, area, &theme, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    };

    let live_state = || LiveSendState {
        session_id: id.clone(),
        title: "session0".to_string(),
        tmux_name: "aoe_test_live".to_string(),
        target: LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    };

    // Hidden via the toggle: gone outside live...
    env.view.show_preview_info = false;
    let hidden_not_live = render_to_string(&mut env.view);
    assert!(
        !hidden_not_live.contains("Profile:"),
        "header must be hidden when the flag is off.\n{hidden_not_live}"
    );
    // ...and STILL gone after going live (the regression the user reported:
    // it must never magically re-show).
    env.view.live_send = Some(live_state());
    let hidden_live = render_to_string(&mut env.view);
    assert!(
        !hidden_live.contains("Profile:"),
        "a hidden header must not re-appear in live mode.\n{hidden_live}"
    );

    // Shown via the toggle: present both outside and inside live mode.
    env.view.live_send = None;
    env.view.show_preview_info = true;
    let shown_not_live = render_to_string(&mut env.view);
    assert!(
        shown_not_live.contains("Profile:"),
        "header must render when the flag is on.\n{shown_not_live}"
    );
    env.view.live_send = Some(live_state());
    let shown_live = render_to_string(&mut env.view);
    assert!(
        shown_live.contains("Profile:"),
        "a shown header stays shown in live mode (flag, not mode, governs it).\n{shown_live}"
    );
}

/// The app-level global keybindings defer Ctrl+C to live-send via this
/// predicate (#2894). It is true only while live mode owns the keyboard: an
/// overlay opened on top of live mode takes focus back, and Ctrl+C should
/// then behave normally.
#[test]
#[serial]
fn is_live_send_capturing_tracks_state_and_overlays() {
    use crate::tui::home::live_send::{LiveSendState, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();

    assert!(
        !env.view.is_live_send_capturing(),
        "no live-send means the keyboard is not captured"
    );

    env.view.live_send = Some(LiveSendState {
        session_id: id.clone(),
        title: "session0".to_string(),
        tmux_name: "aoe_test_live".to_string(),
        target: LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });
    assert!(
        env.view.is_live_send_capturing(),
        "live-send with no overlay captures the keyboard"
    );

    // An overlay over live mode hands focus back to the overlay, so Ctrl+C
    // must stop being routed to the agent.
    env.view.info_dialog = Some(InfoDialog::new("t", "b"));
    assert!(
        !env.view.is_live_send_capturing(),
        "an overlay over live-send releases the capture"
    );
}

/// #2894: in live mode Ctrl+C is forwarded to the agent (an interrupt), not
/// treated as a quit, and each forward arms the footer reminder. Drives the
/// real `handle_key` routing with the default `C-q` exit chord present so the
/// test proves Ctrl+C is distinct from exiting.
#[test]
#[serial]
fn ctrl_c_in_live_mode_forwards_to_agent_and_flashes() {
    use crate::tui::home::live_send::{parse_chord_list, LiveSendState, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let inst = env.view.instance_at(0).clone();

    // Match the generated tmux name so the drift guard doesn't tear live mode
    // down before the key is translated.
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    crate::tmux::test_inject_session_into_cache(&tmux_name);
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id.clone(),
        title: inst.title.clone(),
        tmux_name,
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-q"),
        leader: None,
    });

    assert!(!env.view.live_send_ctrl_c_flash_active());

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let action = env.view.handle_key(ctrl_c, None);

    assert!(
        action.is_none(),
        "Ctrl+C in live mode produces no home-view action"
    );
    assert!(
        env.view.live_send.is_some(),
        "Ctrl+C reaches the agent; it must not exit live mode"
    );
    assert!(
        env.view.live_send_ctrl_c_flash_active(),
        "forwarding Ctrl+C arms the footer reminder"
    );
}

/// The live-send footer renders the "Ctrl+C sent to agent" reminder only
/// while the flash window is open (#2894).
#[test]
#[serial]
fn ctrl_c_flash_renders_in_live_footer() {
    use crate::tui::home::live_send::{parse_chord_list, LiveSendState, LiveSendTarget};
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    env.view.view_mode = ViewMode::Structured;
    let theme = load_theme("empire");

    let render_to_string = |view: &mut HomeView| -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                view.render(f, area, &theme, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    };

    env.view.live_send = Some(LiveSendState {
        session_id: id.clone(),
        title: "session0".to_string(),
        tmux_name: "aoe_test_live".to_string(),
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-q"),
        leader: None,
    });

    let without = render_to_string(&mut env.view);
    assert!(
        !without.contains("Ctrl+C sent to agent"),
        "the reminder must be absent before any Ctrl+C\n{without}"
    );

    env.view.flash_ctrl_c_hint();
    let with = render_to_string(&mut env.view);
    assert!(
        with.contains("Ctrl+C sent to agent"),
        "the reminder must render while the flash window is open\n{with}"
    );
}

#[test]
#[serial]
fn preview_visible_rows_equal_output_area_with_info_shown() {
    // With the info header shown, the Agent branch sizes the pane to
    // `PreviewLayout::compute(..).output` and the renderer paints into the same rect, so
    // `preview_visible_rows` must equal `preview_pane_area.height`. The historical bugs all
    // came from a second, drifting derivation of that number.
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    env.view.view_mode = ViewMode::Structured;
    env.view.show_preview_info = true;

    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = load_theme("empire");
    terminal
        .draw(|f| {
            let area = f.area();
            env.view.render(f, area, &theme, None);
        })
        .unwrap();

    assert!(
        env.view.preview_pane_area.height > 0,
        "expected a non-empty output sub-rect at 120x40 (non-compact)"
    );
    assert_eq!(
        env.view.preview_visible_rows, env.view.preview_pane_area.height as usize,
        "visible rows must match the output area height, not be a row short"
    );
}

/// Precedence: unread paints only on resting (Idle/Unknown) rows. A live
/// status supersedes it, keeping its own spinner; so a Running session that
/// also carries an unread marker must NOT show the solid unread dot. See the
/// #2088 review note about jumbled precedence.
#[test]
#[serial]
fn unread_dot_yields_to_a_running_status() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let theme = load_theme("empire");

    let render = |env: &mut TestEnv| -> String {
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| env.view.render(f, f.area(), &theme, None))
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in env.view.list_area.y..env.view.list_area.bottom() {
            for x in env.view.list_area.x..env.view.list_area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
        }
        out
    };

    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Idle;
        inst.mark_unread();
    });
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        render(&mut env).contains('●'),
        "an idle unread row should paint the unread dot"
    );

    env.view
        .mutate_instance(&id, |inst| inst.status = crate::session::Status::Running);
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        !render(&mut env).contains('●'),
        "a running row must keep its spinner, not the unread dot"
    );
}

/// Sunk rows never paint the unread dot. Archiving, snoozing, or ignoring an
/// unread row dismisses it; surfacing it as unread contradicts that. The snooze
/// case must hold in every sort mode, not just Attention (#2571).
#[test]
#[serial]
fn unread_dot_suppressed_on_archived_snoozed_and_ignored() {
    use crate::session::config::SortOrder;
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let theme = load_theme("empire");

    let render = |env: &mut TestEnv| -> String {
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| env.view.render(f, f.area(), &theme, None))
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in env.view.list_area.y..env.view.list_area.bottom() {
            for x in env.view.list_area.x..env.view.list_area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
        }
        out
    };

    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Idle;
        inst.mark_unread();
    });
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        render(&mut env).contains('●'),
        "an idle unread row should paint the unread dot"
    );

    env.view.sort_order = SortOrder::Custom;
    env.view.mutate_instance(&id, |inst| inst.snooze(30));
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        !render(&mut env).contains('●'),
        "a snoozed unread row must not paint the unread dot"
    );

    env.view.mutate_instance(&id, |inst| {
        inst.unsnooze();
        inst.archive();
    });
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        !render(&mut env).contains('●'),
        "an archived unread row must not paint the unread dot"
    );

    env.view.mutate_instance(&id, |inst| {
        inst.unarchive();
        inst.ignore();
    });
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        !render(&mut env).contains('●'),
        "an ignored unread row must not paint the unread dot"
    );

    env.view.mutate_instance(&id, |inst| inst.unignore());
    env.view.flat_items = env.view.build_flat_items();
    assert!(
        render(&mut env).contains('●'),
        "unignoring restores the unread dot"
    );
}

/// Unread is an Agent-view concept: the dot marks agent output the user hasn't
/// seen. The paired terminal has no such notion, so Terminal view must never
/// paint the unread dot even when the underlying instance carries the flag.
#[test]
#[serial]
fn unread_dot_never_paints_in_terminal_view() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let theme = load_theme("empire");

    let render = |env: &mut TestEnv| -> String {
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| env.view.render(f, f.area(), &theme, None))
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in env.view.list_area.y..env.view.list_area.bottom() {
            for x in env.view.list_area.x..env.view.list_area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
        }
        out
    };

    env.view.mutate_instance(&id, |inst| {
        inst.status = crate::session::Status::Idle;
        inst.mark_unread();
    });
    env.view.flat_items = env.view.build_flat_items();

    env.view.view_mode = ViewMode::Structured;
    assert!(
        render(&mut env).contains('●'),
        "agent view should paint the unread dot for an idle unread row"
    );

    env.view.view_mode = ViewMode::Terminal;
    assert!(
        !render(&mut env).contains('●'),
        "terminal view must not paint the unread dot"
    );
}

/// Stop targets what the user is looking at: Agent view arms the
/// `stop_session` confirm (agent + container stop), while Terminal and Tool
/// views route to their respective pane-kill paths and never arm an agent
/// stop. The routing decision lives in `stop_selected`.
#[test]
#[serial]
fn stop_in_terminal_view_does_not_target_agent_session() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view
        .mutate_instance(&id, |inst| inst.status = crate::session::Status::Idle);
    env.view.selected_session = Some(id.clone());

    // Agent view: Stop arms the agent-session stop and opens its confirm.
    env.view.view_mode = ViewMode::Structured;
    env.view.stop_selected();
    assert_eq!(
        env.view.pending_stop_session.as_deref(),
        Some(id.as_str()),
        "agent view stop must arm the agent-session stop"
    );
    assert_eq!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("stop_session"),
        "agent view stop must open the stop-session confirm"
    );

    env.view.confirm_dialog = None;
    env.view.pending_stop_session = None;

    // Terminal view: Stop must never touch the agent session. With no live terminal the
    // kill path no-ops, but the invariant is that no agent stop was armed and the confirm
    // never opened.
    env.view.view_mode = ViewMode::Terminal;
    env.view.stop_selected();
    assert!(
        env.view.pending_stop_session.is_none(),
        "terminal view stop must not arm an agent-session stop"
    );
    assert_ne!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("stop_session"),
        "terminal view stop must not open the stop-session confirm"
    );

    // Tool view: same invariant, Stop routes to the tool-kill path and never
    // arms an agent stop.
    env.view.view_mode = ViewMode::Tool("lazygit".to_string());
    env.view.stop_selected();
    assert!(
        env.view.pending_stop_session.is_none(),
        "tool view stop must not arm an agent-session stop"
    );
    assert_ne!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("stop_session"),
        "tool view stop must not open the stop-session confirm"
    );
}

#[test]
#[serial]
fn second_stop_key_press_confirms_the_stop() {
    for (strict, stop_key) in [(false, 'x'), (true, 'X')] {
        for mode in [ViewMode::Structured, ViewMode::Terminal] {
            let mut env = create_test_env_with_sessions(1);
            env.view.strict_hotkeys = strict;
            let id = env.view.instance_at(0).id.clone();
            env.view.mutate_instance(&id, |inst| {
                inst.status = crate::session::Status::Idle;
                inst.auxiliary = vec![crate::session::AuxiliaryObservation {
                    target: crate::session::AuxiliaryTarget::Host { index: 0 },
                    pane: crate::session::PaneObservation {
                        state: crate::session::PanePresence::Alive,
                        tmux_session: Some("host".into()),
                        legacy_tool: None,
                    },
                }];
            });
            env.view.selected_session = Some(id.clone());
            env.view.view_mode = mode;
            assert_eq!(
                env.view.handle_key(key(KeyCode::Char(stop_key)), None),
                None
            );
            assert!(env.view.confirm_dialog.is_some(), "strict={strict}");
            assert_eq!(env.view.handle_key(key(KeyCode::Char('j')), None), None);
            assert!(env.view.confirm_dialog.is_some(), "strict={strict}");
            let expected =
                (env.view.view_mode == ViewMode::Structured).then_some(Action::StopSession(id));
            assert_eq!(
                env.view.handle_key(key(KeyCode::Char(stop_key)), None),
                expected
            );
            assert!(env.view.confirm_dialog.is_none(), "strict={strict}");
        }
    }
}

/// Render suppression is cosmetic: archive/snooze leave the `unread` flag on
/// disk so unarchiving or unsnoozing brings the marker back (#2571).
#[test]
fn unread_flag_survives_sink_round_trip() {
    let mut inst = crate::session::Instance::new("rt", "/tmp/rt");
    inst.mark_unread();

    inst.archive();
    assert!(inst.is_unread(), "archive must not clear unread");
    inst.unarchive();
    assert!(inst.is_unread(), "unarchive must keep unread");

    inst.snooze(30);
    assert!(inst.is_unread(), "snooze must not clear unread");
    inst.unsnooze();
    assert!(inst.is_unread(), "unsnooze must keep unread");
}

/// Dwell-to-read clears an unread row that stays selected past `UNREAD_DWELL`; moving the
/// selection first spares it, so arrowing through a list doesn't read everything you pass.
#[test]
#[serial]
fn native_unread_respects_visits_and_canonical_feedback() {
    use crate::daemon::{RuntimeCursor, SessionMutation};
    use crate::tui::session_feed::SessionFeedResult;
    use std::time::{Duration, Instant};

    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(2);
    let a = env.view.instance_at(0).id.clone();
    let b = env.view.instance_at(1).id.clone();
    let mut respond = env.view.session_feed.command_driver_for_test();
    let cursor = |revision| RuntimeCursor {
        epoch: "test".into(),
        revision,
    };
    let publish = |env: &mut TestEnv, revision, a_unread, b_unread| {
        let SessionFeedResult::Snapshot(mut snapshot) =
            super::session_feed_tests::daemon_snapshot(&env.view, &a, "Idle")
        else {
            unreachable!()
        };
        let canonical = std::sync::Arc::make_mut(&mut snapshot);
        canonical.cursor = cursor(revision);
        canonical.contents.sessions = [(&a, a_unread), (&b, b_unread)]
            .into_iter()
            .map(|(id, unread)| {
                let mut row = crate::server::api::sessions::session_response_from_instance(
                    env.view.get_instance(id).unwrap(),
                );
                row.status = "Idle".into();
                row.view = crate::session::View::Terminal;
                row.unread = unread;
                row
            })
            .collect();
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
    };
    let expect_request = |request: Option<(String, SessionMutation)>, id: &str, unread| {
        let Some((target, SessionMutation::Unread(body))) = request else {
            panic!("expected unread intent");
        };
        assert_eq!(target, id);
        assert_eq!(body.unread, unread);
    };

    publish(&mut env, 1, false, false);
    env.view.select_session_by_id(&a);
    env.view.toggle_unread_at_cursor().unwrap();
    assert!(
        !env.view.get_instance(&a).unwrap().is_unread(),
        "submission is not reflection"
    );
    expect_request(respond(Ok(cursor(2))), &a, true);
    publish(&mut env, 2, true, false);
    env.view.handle_key(key(KeyCode::Char('f')), None);
    assert!(
        matches!(respond(Err("pin rejected".into())), Some((id, SessionMutation::Pin(body))) if id == a && matches!(body, crate::daemon::UpdatePinBody::Unscoped { pinned: true })),
        "f asks the Daemon to pin the row"
    );
    env.view.apply_session_feed();
    env.view.info_dialog = None;

    let t0 = Instant::now();
    assert!(!env.view.tick_unread_dwell(t0));
    assert!(!env.view.tick_unread_dwell(t0 + Duration::from_secs(5)));
    assert!(
        respond(Ok(cursor(3))).is_none(),
        "manual mark survives this visit"
    );
    assert!(env.view.get_instance(&a).unwrap().is_unread());

    // A quick leave and return must reset the visit without an intermediate tick.
    env.view.select_session_by_id(&b);
    env.view.select_session_by_id(&a);
    assert!(!env.view.tick_unread_dwell(t0 + Duration::from_secs(6)));
    assert!(!env.view.tick_unread_dwell(t0 + Duration::from_millis(6500)));
    assert!(env.view.tick_unread_dwell(t0 + Duration::from_secs(9)));
    assert!(
        env.view.get_instance(&a).unwrap().is_unread(),
        "read intent is not reflection"
    );
    expect_request(respond(Ok(cursor(3))), &a, false);
    assert!(
        !env.view.tick_unread_dwell(t0 + Duration::from_secs(10)),
        "do not duplicate a pending read"
    );
    publish(&mut env, 3, false, false);
    assert!(!env.view.get_instance(&a).unwrap().is_unread());

    // A refused manual mark must not hold a later daemon-written unread event.
    env.view.toggle_unread_at_cursor().unwrap();
    expect_request(respond(Err("rejected".into())), &a, true);
    env.view.apply_session_feed();
    env.view.info_dialog = None;
    publish(&mut env, 4, true, false);
    assert!(env.view.tick_unread_dwell(t0 + Duration::from_secs(11)));
    expect_request(respond(Ok(cursor(5))), &a, false);
    publish(&mut env, 5, false, false);

    env.view.toggle_unread_at_cursor().unwrap();
    expect_request(respond(Ok(cursor(6))), &a, true);
    publish(&mut env, 6, true, false);
    assert!(env.view.clear_unread_on_view(&a));
    expect_request(respond(Ok(cursor(7))), &a, false);
    publish(&mut env, 7, false, false);
    publish(&mut env, 8, true, false);
    assert!(
        env.view.tick_unread_dwell(t0 + Duration::from_secs(12)),
        "engagement released the manual hold"
    );
    expect_request(respond(Ok(cursor(9))), &a, false);
    publish(&mut env, 9, false, false);

    publish(&mut env, 10, true, true);
    env.view.select_session_by_id(&b);
    assert!(!env.view.tick_unread_dwell(t0 + Duration::from_secs(20)));
    env.view.select_session_by_id(&a);
    assert!(!env
        .view
        .tick_unread_dwell(t0 + Duration::from_millis(20500)));
    assert!(!env.view.tick_unread_dwell(t0 + Duration::from_secs(22)));
    assert!(env.view.tick_unread_dwell(t0 + Duration::from_secs(23)));
    expect_request(respond(Ok(cursor(11))), &a, false);
    publish(&mut env, 11, false, true);
    assert!(!env.view.get_instance(&a).unwrap().is_unread());
    assert!(
        env.view.get_instance(&b).unwrap().is_unread(),
        "passing a row must not read it"
    );
}

#[test]
#[serial]
fn unread_without_runtime_cannot_change_the_row() {
    use std::time::{Duration, Instant};
    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view
        .mutate_instance(&id, |instance| instance.mark_unread());
    env.view.select_session_by_id(&id);
    assert!(env.view.toggle_unread_at_cursor().is_err());
    assert!(!env.view.clear_unread_on_view(&id));
    let now = Instant::now();
    assert!(!env.view.tick_unread_dwell(now));
    assert!(!env.view.tick_unread_dwell(now + Duration::from_secs(3)));
    assert!(env.view.get_instance(&id).unwrap().is_unread());
}

/// A manual flag (`u`) is held for the current visit only: dwelling in place keeps it,
/// leaving (without a dwell tick) releases the hold so a revisit clears on dwell, and
/// engaging with the row (open/attach) also drops the hold.
#[test]
#[serial]
fn manual_unread_hold_lasts_one_visit() {
    use crate::daemon::{RuntimeCursor, SessionMutation};
    use crate::tui::session_feed::SessionFeedResult;
    use std::time::{Duration, Instant};

    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(2);
    let a = env.view.instance_at(0).id.clone();
    let b = env.view.instance_at(1).id.clone();
    // The unread flag is runtime-owned: `u` and a dwell read are intents
    // submitted to the runtime, and the row only moves when its canonical
    // frame says so. So this runs on the real lane: submit, answer the
    // command, publish what the runtime would publish.
    let mut respond = env.view.session_feed.command_driver_for_test();
    let cursor = |revision| RuntimeCursor {
        epoch: "test".into(),
        revision,
    };
    let publish = |env: &mut TestEnv, revision, a_unread| {
        let SessionFeedResult::Snapshot(mut snapshot) =
            super::session_feed_tests::daemon_snapshot(&env.view, &a, "Idle")
        else {
            unreachable!()
        };
        let canonical = std::sync::Arc::make_mut(&mut snapshot);
        canonical.cursor = cursor(revision);
        let template = canonical.contents.sessions[0].clone();
        canonical.contents.sessions = [(&a, a_unread), (&b, false)]
            .into_iter()
            .map(|(id, unread)| {
                let mut row = template.clone();
                row.id = id.clone();
                row.view = crate::session::View::Terminal;
                row.unread = unread;
                row
            })
            .collect();
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed();
    };
    let expect_request = |request: Option<(String, SessionMutation)>, id: &str, unread| {
        let Some((target, SessionMutation::Unread(body))) = request else {
            panic!("expected unread intent");
        };
        assert_eq!(target, id);
        assert_eq!(body.unread, unread);
    };

    publish(&mut env, 1, false);
    let past_dwell = crate::tui::home::UNREAD_DWELL + Duration::from_secs(5);

    // Same visit: the hold keeps the hand-set mark through a full dwell.
    env.view.select_session_by_id(&a);
    env.view.toggle_unread_at_cursor().expect("manual mark A");
    assert!(
        !env.view.get_instance(&a).unwrap().is_unread(),
        "a submitted mark is not a reflected one"
    );
    expect_request(respond(Ok(cursor(2))), &a, true);
    publish(&mut env, 2, true);
    let t0 = Instant::now();
    assert!(!env.view.tick_unread_dwell(t0));
    assert!(!env.view.tick_unread_dwell(t0 + past_dwell));
    assert!(
        respond(Ok(cursor(3))).is_none(),
        "the hold must submit no read for the visit that set it"
    );
    assert!(
        env.view.get_instance(&a).unwrap().is_unread(),
        "a freshly hand-flagged row must survive dwell while it stays selected"
    );

    // Leave and return: the selection change alone releases the hold.
    env.view.select_session_by_id(&b);
    assert!(
        env.view.manual_unread_hold.is_none(),
        "moving off the row must release the hold without needing a dwell tick"
    );
    assert!(
        !env.view.tick_unread_dwell(t0 + past_dwell),
        "B arms its own clock"
    );
    let t1 = t0 + past_dwell * 2;
    env.view.select_session_by_id(&a);
    assert!(!env.view.tick_unread_dwell(t1));
    assert!(
        env.view.tick_unread_dwell(t1 + past_dwell),
        "revisiting and dwelling should submit the read"
    );
    expect_request(respond(Ok(cursor(3))), &a, false);
    publish(&mut env, 3, false);
    assert!(!env.view.get_instance(&a).unwrap().is_unread());

    // Engaging clears the mark and ends the hold without leaving the row, so a later auto
    // mark on the still-selected row clears on the next tick of the parked dwell clock.
    env.view
        .toggle_unread_at_cursor()
        .expect("manual mark A again");
    expect_request(respond(Ok(cursor(4))), &a, true);
    publish(&mut env, 4, true);
    assert!(
        env.view.clear_unread_on_view(&a),
        "engaging with the row submits the read that clears it"
    );
    assert!(
        env.view.manual_unread_hold.is_none(),
        "engaging with the row must release the manual hold"
    );
    expect_request(respond(Ok(cursor(5))), &a, false);
    publish(&mut env, 5, false);
    assert!(!env.view.get_instance(&a).unwrap().is_unread());
    // A later auto mark arrives from the runtime, like every other one.
    publish(&mut env, 6, true);
    assert!(
        env.view.tick_unread_dwell(t1 + past_dwell * 2),
        "a later auto mark must not be suppressed by a stale hold"
    );
    expect_request(respond(Ok(cursor(7))), &a, false);
    publish(&mut env, 7, false);
    assert!(
        !env.view.get_instance(&a).unwrap().is_unread(),
        "the canonical read must clear the later auto mark"
    );
}

#[test]
#[serial]
fn test_q_returns_quit_action() {
    let mut env = create_test_env_empty();
    let action = env.view.handle_key(key(KeyCode::Char('q')), None);
    assert_eq!(action, Some(Action::Quit));
}

#[test]
#[serial]
fn test_ctrl_q_does_not_quit_home() {
    // #1569: Ctrl+Q is a live-mode-exit habit and must not quit aoe on the home view. The
    // app-level handler swallows it, and the home view must not treat it as a quit either.
    let mut env = create_test_env_empty();
    let action = env.view.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        None,
    );
    assert_eq!(action, None);
}

#[test]
#[serial]
fn test_quit_confirm_dont_ask_again_persists_opt_out() {
    let mut env = create_test_env_empty();
    env.view.confirm_before_quit = true;

    env.view.show_quit_confirm();
    assert!(env.view.confirm_dialog.is_some());

    // Focus and tick "don't warn me again", then confirm.
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    let action = env.view.handle_key(key(KeyCode::Char('y')), None);

    assert_eq!(action, Some(Action::Quit));
    assert!(!env.view.confirm_before_quit);
    // The opt-out is persisted so it survives a restart.
    let saved = crate::session::config::load_config()
        .unwrap()
        .expect("config should have been written");
    assert!(!saved.session.confirm_before_quit);
}

#[test]
#[serial]
fn test_quit_confirm_without_opt_out_keeps_flag() {
    let mut env = create_test_env_empty();
    env.view.confirm_before_quit = true;

    env.view.show_quit_confirm();
    // Confirm without ticking the checkbox.
    let action = env.view.handle_key(key(KeyCode::Char('y')), None);

    assert_eq!(action, Some(Action::Quit));
    assert!(env.view.confirm_before_quit);
}

/// The quit confirm names its keys, and the `q` that opened it accepts it.
#[test]
#[serial]
fn test_quit_confirm_accepts_repeated_quit_key() {
    let mut env = create_test_env_empty();
    env.view.show_quit_confirm();
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Press q again to confirm"), "{screen}");
    let action = env.view.handle_key(key(KeyCode::Char('q')), None);
    assert_eq!(action, Some(Action::Quit));
}

/// `?` opens help (a dialog for routing purposes); `Esc`, `?`, `q` and strict mode's `Q`
/// all close it.
#[test]
#[serial]
fn help_overlay_opens_on_question_mark_and_closes_on_each_dismiss_key() {
    let mut env = create_test_env_empty();
    for close in [
        KeyCode::Esc,
        KeyCode::Char('?'),
        KeyCode::Char('q'),
        KeyCode::Char('Q'),
    ] {
        assert!(!env.view.has_dialog());
        env.view.handle_key(key(KeyCode::Char('?')), None);
        assert!(env.view.show_help);
        assert!(env.view.has_dialog());
        env.view.handle_key(key(close), None);
        assert!(!env.view.show_help, "{close:?} must close help");
    }
}

#[test]
#[serial]
fn test_n_opens_new_dialog() {
    let mut env = create_test_env_empty();
    assert!(env.view.new_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('n')), None);
    assert!(env.view.new_dialog.is_some());
    assert!(env.view.has_dialog());
}

#[tokio::test]
#[serial]
async fn test_b_opens_project_add_flow_when_no_projects() {
    if which::which("tmux").is_err() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut env = create_test_env_empty();
    let project_dir = env._temp.path().join("plain-project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let profile = env.view.config_profile();
    let app_dir = crate::session::get_app_dir()
        .unwrap()
        .canonicalize()
        .unwrap();
    crate::session::purge_owners::initialize(&app_dir).unwrap();
    crate::tmux::tool_retirement::initialize(&app_dir).unwrap();
    let state = test_support::build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["localhost".into()],
        Vec::new(),
        None,
        |state| {
            state.runtime = crate::server::runtime::NativeRuntime::new(
                app_dir.to_string_lossy().into_owned(),
                crate::tmux::native_socket_locator()
                    .map(|path| path.to_string_lossy().into_owned()),
                state.runtime.work.clone(),
            );
        },
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let socket = app_dir.join("daemon/api.sock");
    let server = test_support::serve_owner_router_for_test(
        &socket,
        test_support::build_router_for_test(state.clone()),
    )
    .await;
    let endpoint = crate::daemon::local_unix_endpoint(socket.clone(), None);
    let connection = crate::daemon::RuntimeConnection::connect(&endpoint, Some("test"))
        .await
        .unwrap();
    assert!(
        connection.mutations_allowed(),
        "the authenticated owner runtime accepts mutations"
    );
    assert!(matches!(
        connection.snapshot().contents.health,
        crate::daemon::RuntimeHealth::Healthy
    ));
    let client = crate::daemon::local_unix_client(socket).unwrap();
    env.view
        .session_feed
        .connect_prepared(profile.clone(), Some((connection, client)));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            env.view.apply_session_feed();
            if env.view.session_feed.current_snapshot_applied() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("healthy owner runtime frame reaches Home");
    assert!(env.view.session_feed.mutations_available());
    assert!(env.view.project_write_block().is_none());

    env.view.handle_key(key(KeyCode::Char('b')), None);
    assert!(env.view.project_session_picker_dialog.is_none());
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.projects_dialog.is_some());

    for ch in project_dir.to_string_lossy().chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);

    let canonical = project_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let projects = crate::session::projects::load_merged(&profile).unwrap();
    assert!(
        projects.iter().any(|p| p.path == canonical),
        "b empty-state add flow should register the typed path"
    );
    state.shutdown.cancel();
    drop(env);
    server.abort();
    let _ = server.await;
}

#[test]
#[serial]
fn test_b_empty_project_add_flow_escape_closes_dialog() {
    let mut env = create_test_env_empty();

    env.view.handle_key(key(KeyCode::Char('b')), None);
    assert!(env.view.projects_dialog.is_some());

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.projects_dialog.is_none());
    assert!(env.view.info_dialog.is_none());
}

/// The dialog's Path picker offers the repos the sidebar already knows, so a
/// new session does not start from a blank path prompt.
#[test]
#[serial]
fn test_new_session_dialog_offers_the_sidebar_repo_paths() {
    let mut env = create_test_env_with_sessions(2);
    env.view.handle_key(key(KeyCode::Char('n')), None);
    let dialog = env.view.new_dialog.as_mut().expect("new session dialog");
    dialog.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));

    let mut items = dialog.recent_picker_items();
    items.sort();
    assert_eq!(items, vec!["/tmp/0".to_string(), "/tmp/1".to_string()]);
}

#[test]
#[serial]
fn test_b_submit_opens_new_dialog_with_prefilled_path() {
    use crate::session::projects::{self, Project, ProjectScope};
    let mut env = create_test_env_empty();
    let repo = env._temp.path().join("repoB");
    std::fs::create_dir_all(&repo).unwrap();
    projects::add(
        "test",
        ProjectScope::Profile,
        Project::new("repoB", repo.to_string_lossy(), ProjectScope::Profile),
        false,
    )
    .unwrap();
    let expected = projects::load_merged("test").unwrap()[0].path.clone();

    env.view.handle_key(key(KeyCode::Char('b')), None);
    assert!(env.view.project_session_picker_dialog.is_some());
    assert!(env.view.info_dialog.is_none());
    // The picker captures filter chars, so it must register as a modal: unregistered, the
    // global `q` shortcut quits the app and the paste-burst detector fires mid-filter.
    assert!(env.view.has_dialog());
    assert!(!env.view.wants_paste_burst());
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.project_session_picker_dialog.is_none());
    let dialog = env
        .view
        .new_dialog
        .as_ref()
        .expect("new session dialog should open after picking a project");
    assert_eq!(dialog.path_value(), expected);
}

/// Arrow/vi/page/home/end keys over a 20-row list, including clamping at both ends.
#[test]
#[serial]
fn cursor_navigation_keys_move_and_clamp() {
    let mut env = create_test_env_with_sessions(20);
    for (start, code, expected) in [
        (0, KeyCode::Char('j'), 1),
        (0, KeyCode::Down, 1),
        (3, KeyCode::Char('k'), 2),
        (3, KeyCode::Up, 2),
        (0, KeyCode::Up, 0),
        (19, KeyCode::Down, 19),
        (0, KeyCode::PageDown, 10),
        (15, KeyCode::PageUp, 5),
        (15, KeyCode::PageDown, 19),
        (3, KeyCode::PageUp, 0),
        (7, KeyCode::Home, 0),
        (3, KeyCode::End, 19),
        (3, KeyCode::Char('G'), 19),
    ] {
        env.view.cursor = start;
        env.view.handle_key(key(code), None);
        assert_eq!(env.view.cursor, expected, "{code:?} from {start}");
    }

    let mut empty = create_test_env_empty();
    for code in [KeyCode::Down, KeyCode::Up] {
        empty.view.handle_key(key(code), None);
        assert_eq!(empty.view.cursor, 0);
    }
}

#[test]
#[serial]
fn test_g_key_opens_group_picker() {
    use crate::session::config::GroupByMode;

    let mut env = create_test_env_with_sessions(3);
    env.view.group_by = GroupByMode::Group;

    // 'g' opens the picker without changing the current mode.
    env.view.handle_key(key(KeyCode::Char('g')), None);
    assert!(env.view.group_picker_dialog.is_some());
    assert_eq!(env.view.group_by, GroupByMode::Group);

    // Up + Enter selects the other option (Repository).
    env.view.handle_key(key(KeyCode::Up), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.group_picker_dialog.is_none());
    assert_eq!(env.view.group_by, GroupByMode::Project);

    // 'g' again, Esc cancels without changing mode.
    env.view.handle_key(key(KeyCode::Char('g')), None);
    assert!(env.view.group_picker_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.group_picker_dialog.is_none());
    assert_eq!(env.view.group_by, GroupByMode::Project);

    // 'g' again, Down + Enter goes back to Groups.
    env.view.handle_key(key(KeyCode::Char('g')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.group_picker_dialog.is_none());
    assert_eq!(env.view.group_by, GroupByMode::Group);
}

#[test]
#[serial]
fn hiding_last_prompt_retains_capture_ownership_until_completion() {
    use crate::tui::home::live_send::{parse_chord_list, LiveSendState, LiveSendTarget};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let mut env = create_test_env_with_sessions(1);
    let inst = env.view.instance_at(0).clone();
    let pane = "pending-capture".to_string();
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id,
        title: inst.title,
        tmux_name: pane.clone(),
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-q"),
        leader: None,
    });
    env.view.last_prompt_in_flight = true;
    let slot = env.view.last_prompt_slot.clone();
    let now = Instant::now();
    let (epoch, session_id, lifecycle_generation) = env.view.last_prompt_identity().unwrap();
    let epoch = epoch.to_owned();
    let session_id = session_id.to_owned();
    std::thread::scope(|scope| {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            started_tx.send(()).unwrap();
            if release_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                *slot.lock().unwrap() = Some(super::super::last_prompt::LastPromptCache {
                    pane,
                    epoch,
                    session_id,
                    lifecycle_generation,
                    text: Some("submitted".to_string()),
                    at: now,
                });
            }
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        env.view.show_last_prompt = false;
        env.view.refresh_last_prompt_at(now);
        assert!(env.view.last_prompt_in_flight);
        assert!(env.view.last_prompt_footer_line().is_none());
        env.view.show_last_prompt = true;
        env.view.refresh_last_prompt_at(now);
        assert!(env.view.last_prompt_in_flight);
        assert!(env.view.last_prompt_slot.lock().unwrap().is_none());

        release_tx.send(()).unwrap();
        worker.join().unwrap();
        env.view.refresh_last_prompt_at(now);
        assert!(!env.view.last_prompt_in_flight);
        assert_eq!(
            env.view.last_prompt_footer_line().as_deref(),
            Some("submitted")
        );
        let mut replacement = env
            .view
            .session_feed
            .applied_snapshot()
            .unwrap()
            .as_ref()
            .clone();
        replacement.cursor.revision += 1;
        replacement
            .contents
            .sessions
            .iter_mut()
            .find(|row| row.id == env.view.live_send.as_ref().unwrap().session_id)
            .unwrap()
            .lifecycle_generation += 1;
        env.view.session_feed.publish_for_test(
            crate::tui::session_feed::SessionFeedResult::Snapshot(std::sync::Arc::new(replacement)),
        );
        env.view.apply_session_feed();
        assert_ne!(
            env.view.last_prompt_footer_line().as_deref(),
            Some("submitted"),
            "the same pane name cannot reuse a prior lifecycle prompt"
        );
    });
}

/// #4324: a configured `C-l` live-send exit chord must still exit, not toggle the
/// last-prompt footer, because the toggle is routed after the live-send relay.
#[test]
#[serial]
fn ctrl_l_configured_as_live_send_exit_still_exits() {
    use crate::tui::home::live_send::{parse_chord_list, LiveSendState, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let inst = env.view.instance_at(0).clone();
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    env.view.select_session_by_id(&inst.id);
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id.clone(),
        title: inst.title.clone(),
        tmux_name,
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-l"),
        leader: None,
    });

    let action = env.view.handle_key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        None,
    );
    assert!(action.is_none());
    assert!(
        env.view.live_send.is_none(),
        "a C-l exit chord must exit live mode, not toggle the footer"
    );
    assert!(
        !env.view.show_last_prompt,
        "the footer must not toggle when C-l is the configured exit chord"
    );
}

/// A configured `C-l` leader arms the prefix menu instead of toggling the footer.
#[test]
#[serial]
fn ctrl_l_configured_as_live_send_leader_arms_prefix() {
    use crate::tui::home::live_send::{parse_chord, LiveSendState, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let inst = env.view.instance_at(0).clone();
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    env.view.select_session_by_id(&inst.id);
    env.view.live_send = Some(LiveSendState {
        session_id: inst.id.clone(),
        title: inst.title.clone(),
        tmux_name,
        target: LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: parse_chord("C-l"),
    });

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.live_send_pending_leader,
        "a C-l leader must arm the prefix menu"
    );
    assert!(
        !env.view.show_last_prompt,
        "the footer must not toggle when C-l is the configured leader"
    );
}

/// Outside live-send capture, Ctrl+L toggles the footer on and off.
#[test]
#[serial]
fn ctrl_l_toggles_footer_when_not_in_live_send() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);

    assert!(!env.view.show_last_prompt);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.show_last_prompt,
        "Ctrl+L turns the footer on outside live mode"
    );
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        !env.view.show_last_prompt,
        "Ctrl+L turns the footer back off"
    );
}

#[test]
#[serial]
fn untargeted_paste_survives_trash_and_enters_the_next_runnable_composer_once() {
    let mut env = create_test_env_with_sessions(2);
    let trash = env.view.selected_session.clone().unwrap();
    let live = env
        .view
        .instances()
        .find(|row| row.id != trash)
        .unwrap()
        .id
        .clone();
    env.view.mutate_instance(&trash, Instance::trash);
    env.view.pending_paste = Some("saved dictation".into());
    env.view.enforce_trash_read_only();
    env.view.handle_paste("must not target Trash");
    assert!(env.view.send_message_dialog.is_none());
    assert_eq!(env.view.pending_paste.as_deref(), Some("saved dictation"));
    env.view.select_session_by_id(&live);
    env.view.view_mode = crate::tui::home::ViewMode::Terminal;
    env.view.handle_key(key(KeyCode::Char('m')), None);
    let mut composer = env
        .view
        .send_message_dialog
        .take()
        .expect("runnable composer");
    assert!(matches!(composer.handle_key(key(KeyCode::Enter)),
        crate::tui::dialogs::DialogResult::Submit(text) if text == "saved dictation"));
    assert!(env.view.pending_paste.is_none());
    env.view.handle_key(key(KeyCode::Char('m')), None);
    let mut composer = env.view.send_message_dialog.take().expect("new composer");
    composer.handle_paste("new message");
    assert!(matches!(
        composer.handle_key(key(KeyCode::Enter)),
        crate::tui::dialogs::DialogResult::Submit(text) if text == "new message"
    ));
}

/// Restoring a row that is not in the Trash says so instead of doing nothing.
#[test]
#[serial]
fn restore_on_a_live_row_explains_itself() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    env.view.restore_selected_from_trash();
    assert_eq!(
        env.view.status_flash_text(),
        Some("Select a session under Trash to restore it")
    );
}

#[test]
#[serial]
fn s_focuses_the_suggestions_pane_which_owns_keys_until_esc() {
    let mut env = create_test_env_empty();
    env.view.handle_key(key(KeyCode::Char('S')), None);
    assert!(env.view.suggestions_focused);
    assert!(env.view.suggestions_pane_shown());

    env.view.handle_key(key(KeyCode::Char('n')), None);
    assert!(
        env.view.new_dialog.is_none(),
        "keys go to the pane, not the list beside it"
    );

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(!env.view.suggestions_focused);
    assert!(!env.view.suggestions_pane_shown());
}

fn start_for_test(path: &str) -> crate::tui::suggestions::Start {
    crate::tui::suggestions::Start {
        provider: "GitHub".to_string(),
        source_ref: "#7".to_string(),
        reason: "review requested".to_string(),
        source_text: None,
        path: Some(path.to_string()),
        extra_paths: Vec::new(),
        title: "Review PR 7".to_string(),
        initial_prompt: "Inspect the diff".to_string(),
        tool: Some("claude".to_string()),
        preset: Default::default(),
        suggestion: None,
    }
}

#[test]
#[serial]
fn a_started_suggestion_opens_the_prefilled_dialog_and_leaves_the_pane() {
    let mut env = create_test_env_empty();
    // A structured default would make Enter check for the ACP adapter on the host.
    crate::session::config::update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Terminal;
    })
    .unwrap();
    env.view.suggestions_view = Some(crate::tui::suggestions::SuggestionsView::idle_for_test());
    env.view.suggestions_focused = true;
    env.view.start_suggestion(start_for_test("/tmp"));
    assert!(!env.view.suggestions_focused);
    let data = match env
        .view
        .new_dialog
        .as_mut()
        .unwrap()
        .handle_key(key(KeyCode::Enter))
    {
        crate::tui::dialogs::DialogResult::Submit(data) => data,
        _ => panic!("expected Submit"),
    };
    assert_eq!(data.path, "/tmp");
    assert_eq!(data.tool, "claude");
    assert_eq!(data.title, "Review PR 7");
    assert_eq!(data.initial_prompt.as_deref(), Some("Inspect the diff"));
}

#[test]
#[serial]
fn every_dialog_opens_when_the_only_agent_is_declared_in_another_profile() {
    use crate::tui::home::bindings::ActionId;

    type Open = fn(&mut HomeView);
    type Opened = fn(&HomeView) -> bool;
    let cases: [(&str, Open, Opened); 5] = [
        (
            "new session",
            |view| view.open_new_session_dialog(),
            |view| view.new_dialog.is_some(),
        ),
        (
            "new from selection",
            |view| {
                view.run_action(ActionId::NewFromSelection, None);
            },
            |view| view.new_dialog.is_some(),
        ),
        (
            "fork",
            |view| view.open_fork_from_selection(),
            |view| view.new_dialog.is_some(),
        ),
        (
            "restart",
            |view| {
                view.run_action(ActionId::Restart, None);
            },
            |view| view.restart_dialog.is_some(),
        ),
        (
            "suggestion",
            |view| {
                let home = std::env::var("HOME").unwrap();
                let project =
                    crate::session::test_support::project_dir(std::path::Path::new(&home));
                view.start_suggestion(start_for_test(&project));
            },
            |view| view.new_dialog.is_some(),
        ),
    ];

    for (case, open, opened) in cases {
        let mut env = create_test_env_empty();
        crate::session::test_support::declare_profile_agents("elsewhere", &["acct-agent"], None);
        env.view
            .set_available_tools(AvailableTools::with_tools(&[]));
        let parent = observed_fork_parent("claude");
        assert_eq!(parent.source_profile, "test");
        let id = parent.id.clone();
        env.view.add_instance(parent);
        env.view.selected_session = Some(id);

        open(&mut env.view);

        assert!(
            env.view.no_agents_dialog.is_none(),
            "{case}: the no-agents message must not open"
        );
        assert!(opened(&env.view), "{case}: the dialog opens");
    }
}

#[test]
#[serial]
fn a_blocked_suggestion_start_keeps_the_view_open_with_the_reason() {
    let mut env = create_test_env_empty();
    env.view.creating_stub_id = Some("pending".to_string());
    env.view.suggestions_view = Some(crate::tui::suggestions::SuggestionsView::idle_for_test());
    env.view.start_suggestion(start_for_test("/tmp"));
    assert!(env.view.new_dialog.is_none());
    let view = env.view.suggestions_view.as_ref().expect("view stays open");
    assert!(view
        .error
        .as_deref()
        .unwrap()
        .contains("already being created"));
}

/// A pinned workspace sits above every unpinned one in its header, so a move across that
/// boundary would change nothing on screen; it is refused instead of writing the order. A
/// row sharing a pinned row's worktree is lifted with it, unless a filter hides the pin.
#[test]
#[serial]
fn a_row_does_not_move_across_the_pinned_boundary() {
    let pinned_env = |shared_worktree: bool| {
        let mut env = create_test_env_with_sessions(3);
        let ids: Vec<String> = (0..3).map(|i| env.view.instance_at(i).id.clone()).collect();
        env.view.mutate_instance(&ids[1], |inst| inst.pin());
        if shared_worktree {
            for id in [&ids[1], &ids[2]] {
                env.view.mutate_instance(id, |inst| {
                    inst.worktree_info = Some(crate::session::WorktreeInfo {
                        branch: "feat".into(),
                        main_repo_path: "/tmp/repo".into(),
                        managed_by_aoe: true,
                        created_at: crate::time::Timestamp::now(),
                        base_branch: None,
                    });
                });
            }
        }
        (env, ids)
    };
    let shown_rows = |view: &HomeView| -> Vec<String> {
        view.flat_items
            .iter()
            .filter_map(|item| match item {
                Item::Session { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    for shared_worktree in [false, true] {
        let (mut env, ids) = pinned_env(shared_worktree);
        let lifted = if shared_worktree { 2 } else { 1 };
        env.view.flat_items = env.view.build_flat_items();
        let rows = shown_rows(&env.view);
        assert!(rows[..lifted].contains(&ids[1]), "{shared_worktree}");
        assert!(!rows[..lifted].contains(&ids[0]), "{shared_worktree}");
        for (id, delta) in [(&rows[lifted], -1), (&rows[lifted - 1], 1)] {
            env.view.select_session_by_id(id);
            env.view.move_row_at_cursor(delta).unwrap();
            assert!(!env.view.session_feed.ordering_pending(), "{delta}");
            assert_eq!(
                env.view.status_flash_text(),
                Some("Pinned rows stay at the top of their header")
            );
        }
    }

    // A pin the needs-you filter hides lifts nothing, so its worktree's other row may move.
    let (mut env, ids) = pinned_env(true);
    for id in [&ids[0], &ids[2]] {
        env.view
            .mutate_instance(id, |inst| inst.status = crate::session::Status::Waiting);
    }
    env.view.toggle_needs_you_only();
    env.view.flat_items = env.view.build_flat_items();
    let rows = shown_rows(&env.view);
    assert!(!rows.contains(&ids[1]));
    let at = rows.iter().position(|id| id == &ids[2]).unwrap();
    env.view.select_session_by_id(&ids[2]);
    env.view
        .move_row_at_cursor(if at == 0 { 1 } else { -1 })
        .unwrap();
    assert_ne!(
        env.view.status_flash_text(),
        Some("Pinned rows stay at the top of their header")
    );
}

/// The usage-count question is a line on Home: Home keys keep acting and only a bare
/// `+` or `-`, or a click on `+ share` or `- no`, answers it.
#[test]
#[serial]
fn telemetry_ask_leaves_home_keys_alone_and_only_plus_or_minus_answer_it() {
    let mut env = create_test_env_with_sessions(3);
    for (answer, click) in [('+', false), ('-', false), ('+', true), ('-', true)] {
        env.view.ask_telemetry();
        assert!(!env.view.has_dialog(), "the question is not a dialog");
        let shown = render_home_to_string(&mut env.view, 120, 24);
        assert!(shown.contains("Share anonymous usage counts?"));
        let labels: Vec<(bool, String)> = env
            .view
            .telemetry_ask_targets
            .iter()
            .map(|&(opt_in, rect)| {
                let row = shown.lines().nth(rect.y as usize).unwrap();
                let label = row.chars().skip(rect.x as usize).take(rect.width as usize);
                (opt_in, label.collect())
            })
            .collect();
        assert_eq!(
            labels,
            [(true, "+ share".to_string()), (false, "- no".to_string())]
        );

        env.view.cursor = 0;
        assert_eq!(env.view.handle_key(key(KeyCode::Char('j')), None), None);
        assert_eq!(env.view.cursor, 1, "Home navigation still works");
        let ctrl = KeyEvent::new(KeyCode::Char(answer), KeyModifiers::CONTROL);
        env.view.handle_key(ctrl, None);
        assert!(env.view.telemetry_ask, "a chord with Ctrl is not an answer");

        if click {
            let (_, rect) = env.view.telemetry_ask_targets[usize::from(answer == '-')];
            assert!(!env.view.handle_telemetry_ask_click(rect.x, rect.y + 1));
            assert!(env
                .view
                .handle_telemetry_ask_click(rect.right() - 1, rect.y));
        } else {
            env.view.handle_key(key(KeyCode::Char(answer)), None);
        }
        assert!(!env.view.telemetry_ask, "{answer} answers the question");
        let hidden = render_home_to_string(&mut env.view, 120, 24);
        assert!(!hidden.contains("Share anonymous usage counts?"));
        assert!(env.view.telemetry_ask_targets.is_empty());
    }
}

/// A `[keybinds]` entry on `-` keeps the key, so the line drops its `-` hint and the
/// `no` label still answers on a click.
#[test]
#[serial]
fn telemetry_ask_omits_a_key_hint_home_binds_elsewhere() {
    use crate::tui::home::keybinds;
    let mut env = create_test_env_with_sessions(1);
    let config = crate::session::Config {
        keybinds: [("delete".to_string(), vec!["-".to_string()])].into(),
        ..Default::default()
    };
    let (keymap, warnings) = keybinds::from_config(&config);
    assert!(warnings.is_empty(), "{warnings:?}");
    keybinds::install(keymap);
    env.view.ask_telemetry();
    let shown = render_home_to_string(&mut env.view, 120, 24);
    let row = shown
        .lines()
        .find(|line| line.contains("Share anonymous usage counts?"))
        .unwrap();
    assert!(row.contains("+ share · no"), "{row}");
    let (opt_in, no) = env.view.telemetry_ask_targets[1];
    assert!(!opt_in);
    assert!(env.view.handle_telemetry_ask_click(no.x, no.y));
    assert!(!env.view.telemetry_ask);
    keybinds::install(keybinds::Keymap::default());
}

#[test]
#[serial]
fn telemetry_ask_hint_and_key_agree_on_a_plus_home_binds_without_an_active_search() {
    let mut env = create_test_env_with_sessions(1);
    rebind_home_key_to_search_next("+");
    assert!(env.view.home_takes_char('+'));
    env.view.ask_telemetry();
    let shown = render_home_to_string(&mut env.view, 120, 24);
    let row = shown
        .lines()
        .find(|line| line.contains("Share anonymous usage counts?"))
        .unwrap();
    assert!(row.contains("share · - no"), "{row}");
    assert!(!row.contains("+ share"), "{row}");

    env.view.handle_key(key(KeyCode::Char('+')), None);
    assert!(env.view.telemetry_ask, "the key must not answer");
    restore_default_keybinds();
}

/// The line is answered only while it is on screen: live send relays `+` and `-` to the
/// agent, so it hides the line, and keys ignore a line that was not drawn.
#[test]
#[serial]
fn telemetry_ask_hides_while_live_send_captures_and_off_screen_keys_do_not_answer() {
    let mut env = create_test_env_with_sessions(1);
    env.view.ask_telemetry();
    env.view.live_send = Some(live_send_state("s1", "one", "aoe_one"));
    let live = render_home_to_string(&mut env.view, 120, 24);
    assert!(!live.contains("Share anonymous usage counts?"));
    assert!(env.view.telemetry_ask_targets.is_empty());

    env.view.live_send = None;
    env.view.handle_key(key(KeyCode::Char('+')), None);
    assert!(
        env.view.telemetry_ask,
        "a key cannot answer a line not drawn"
    );

    let shown = render_home_to_string(&mut env.view, 120, 24);
    assert!(shown.contains("Share anonymous usage counts?"));
    env.view.handle_key(key(KeyCode::Char('+')), None);
    assert!(!env.view.telemetry_ask);
}

/// An answer given elsewhere, such as in the dashboard, hides the line on the next
/// heartbeat, and a key or click that would override it only hides the line.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn telemetry_ask_defers_to_an_answer_given_elsewhere() {
    for via in ["heartbeat", "key", "click"] {
        let mut env = create_test_env_with_sessions(1);
        env.view.ask_telemetry();
        render_home_to_string(&mut env.view, 120, 24);
        let (_, share) = env.view.telemetry_ask_targets[0];
        crate::session::update_app_state(|state| state.has_responded_to_telemetry = true).unwrap();

        match via {
            "heartbeat" => env.view.reload(),
            "key" => {
                env.view.handle_key(key(KeyCode::Char('+')), None);
            }
            _ => assert!(env.view.handle_telemetry_ask_click(share.x, share.y)),
        }
        assert!(!env.view.telemetry_ask, "{via}");
        assert!(
            !crate::tui::telemetry::consent_in_flight(),
            "{via}: the earlier answer stands"
        );
    }
}

/// A machine whose only agent is the bundled adapter opens the form in Structured,
/// since `aoe-agent` has no terminal command.
#[test]
#[serial]
fn a_bundle_only_form_opens_structured() {
    let mut env = create_test_env_with_sessions(1);
    let bundle = crate::acp::quickstart::BUNDLED_AGENT;
    env.view
        .open_new_session_dialog_with(crate::tmux::AvailableTools::with_tools(&[bundle]));
    let dialog = env.view.new_dialog.as_ref().expect("the form opens");
    assert!(dialog.structured_value());
}

/// A narrow Home shortens the question so both answers stay visible and clickable.
#[test]
#[serial]
fn telemetry_ask_keeps_both_answers_on_a_narrow_row() {
    let mut env = create_test_env_with_sessions(1);
    env.view.ask_telemetry();
    let shown = render_home_to_string(&mut env.view, 40, 24);
    assert!(shown.contains("Usage counts?"));
    let answers: Vec<bool> = env
        .view
        .telemetry_ask_targets
        .iter()
        .map(|&(opt_in, rect)| {
            assert!(rect.right() <= 40);
            opt_in
        })
        .collect();
    assert_eq!(answers, [true, false]);
}

fn setting_notice(key: &str, from: &str, to: &str) -> crate::session::config::SettingNotice {
    crate::session::config::SettingNotice {
        key: key.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        version: "1.28.0".to_string(),
    }
}

fn attach_mode_notice() -> crate::session::config::SettingNotice {
    setting_notice("session.default_attach_mode", "tmux", "live_send")
}

fn show_pending_notices(env: &mut TestEnv, notices: Vec<crate::session::config::SettingNotice>) {
    crate::session::update_app_state(|state| state.setting_notices = notices.clone()).unwrap();
    env.view.show_setting_notices(notices);
}

fn pending_notice_keys() -> Vec<String> {
    crate::session::config::AppStateConfig::load()
        .unwrap()
        .setting_notices
        .into_iter()
        .map(|notice| notice.key)
        .collect()
}

fn dismiss_cell(shown: &str) -> Option<(u16, u16)> {
    shown.lines().enumerate().find_map(|(row, line)| {
        let col = line.find("dismiss").map(|at| line[..at].chars().count())?;
        Some((col as u16, row as u16))
    })
}

fn rebind_home_key_to_search_next(key: &str) {
    use crate::tui::home::keybinds;
    let config = crate::session::Config {
        keybinds: [("search-next".to_string(), vec![key.to_string()])].into(),
        ..Default::default()
    };
    let (keymap, warnings) = keybinds::from_config(&config);
    assert!(warnings.is_empty(), "{warnings:?}");
    keybinds::install(keymap);
}

fn restore_default_keybinds() {
    crate::tui::home::keybinds::install(crate::tui::home::keybinds::Keymap::default());
}

#[test]
#[serial]
fn setting_notice_names_the_setting_both_values_the_release_and_the_category() {
    for (from, from_shown) in [("tmux", "Tmux"), ("legacy_mode", "legacy_mode")] {
        let mut env = create_test_env_with_sessions(1);
        let notice = setting_notice("session.default_attach_mode", from, "live_send");
        show_pending_notices(&mut env, vec![notice]);
        let shown = render_home_to_string(&mut env.view, 200, 24);
        let row = shown
            .lines()
            .find(|line| line.contains("Open a Session with"))
            .unwrap_or_else(|| panic!("{from}: no notice line in\n{shown}"));
        for part in [
            "session.default_attach_mode",
            "changed from",
            from_shown,
            "Live mode",
            "1.28.0",
            "Settings",
            "Interaction",
        ] {
            assert!(row.contains(part), "{from}: {part:?} missing from {row}");
        }
    }
}

#[test]
#[serial]
fn setting_notice_for_an_unknown_key_is_skipped_and_the_next_one_shows() {
    let mut env = create_test_env_with_sessions(1);
    let unknown = setting_notice("session.no_such_setting", "a", "b");
    show_pending_notices(&mut env, vec![unknown, attach_mode_notice()]);

    let shown = render_home_to_string(&mut env.view, 200, 24);
    assert!(shown.contains("Open a Session with"), "{shown}");
    assert!(!shown.contains("no_such_setting"));
    assert_eq!(
        pending_notice_keys(),
        ["session.no_such_setting", "session.default_attach_mode"]
    );
}

#[test]
#[serial]
fn setting_notices_show_oldest_first_and_state_is_empty_after_both_are_dismissed() {
    let mut env = create_test_env_with_sessions(1);
    let sidebar = setting_notice("session.sidebar_position", "left", "right");
    show_pending_notices(&mut env, vec![attach_mode_notice(), sidebar]);

    let first = render_home_to_string(&mut env.view, 200, 24);
    assert!(first.contains("Open a Session with"), "{first}");
    assert!(!first.contains("Sidebar position"));

    env.view.handle_key(key(KeyCode::Char('.')), None);
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(pending_notice_keys(), ["session.sidebar_position"]);
    let second = render_home_to_string(&mut env.view, 200, 24);
    assert!(second.contains("Sidebar position"), "{second}");
    assert!(!second.contains("Open a Session with"));

    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert!(pending_notice_keys().is_empty());
    let last = render_home_to_string(&mut env.view, 200, 24);
    assert!(!last.contains("Sidebar position"));
    assert!(!last.contains("Open a Session with"));
}

#[test]
#[serial]
fn setting_notice_at_80_columns_wraps_onto_two_rows_and_a_click_on_dismiss_dismisses() {
    let mut env = create_test_env_with_sessions(2);
    assert!(dismiss_cell(&render_home_to_string(&mut env.view, 80, 24)).is_none());
    show_pending_notices(&mut env, vec![attach_mode_notice()]);

    let shown = render_home_to_string(&mut env.view, 80, 24);
    let (col, row) = dismiss_cell(&shown).unwrap_or_else(|| panic!("no dismiss in\n{shown}"));
    let rows: Vec<&str> = shown.lines().collect();
    assert!(
        rows[row as usize - 1].contains("Open a Session with"),
        "{shown}"
    );
    assert!(
        rows[row as usize].contains("Set it back in Settings, Interaction."),
        "{shown}"
    );
    assert!(!env.view.handle_setting_notice_click(col, row + 1));
    assert_eq!(pending_notice_keys(), ["session.default_attach_mode"]);

    assert!(env.view.handle_setting_notice_click(col, row));
    assert!(pending_notice_keys().is_empty());
    assert!(dismiss_cell(&render_home_to_string(&mut env.view, 80, 24)).is_none());
}

#[test]
#[serial]
fn setting_notice_renders_on_rows_too_narrow_for_its_dismiss_control() {
    for width in [8, 10] {
        let mut env = create_test_env_with_sessions(1);
        show_pending_notices(&mut env, vec![attach_mode_notice()]);
        render_home_to_string(&mut env.view, width, 24);
    }

    let mut env = create_test_env_with_sessions(1);
    show_pending_notices(&mut env, vec![attach_mode_notice()]);
    let shown = render_home_to_string(&mut env.view, 10, 24);
    let (col, row) = dismiss_cell(&shown).unwrap_or_else(|| panic!("no dismiss in\n{shown}"));
    let target = env.view.setting_notice_dismiss.expect("dismiss is drawn");
    assert_eq!(
        (target.y, target.right()),
        (row, col + "dismiss".len() as u16)
    );
}

#[test]
#[serial]
fn setting_notice_dot_key_and_hint_follow_whether_home_binds_dot() {
    for rebound in [false, true] {
        restore_default_keybinds();
        let mut env = create_test_env_with_sessions(1);
        if rebound {
            rebind_home_key_to_search_next(".");
        }
        assert_eq!(env.view.home_takes_char('.'), rebound);
        show_pending_notices(&mut env, vec![attach_mode_notice()]);

        let shown = render_home_to_string(&mut env.view, 200, 24);
        let (col, row) = dismiss_cell(&shown).unwrap_or_else(|| panic!("no dismiss in\n{shown}"));
        assert_eq!(shown.contains(". dismiss"), !rebound, "{rebound}: hint");

        env.view.handle_key(key(KeyCode::Char('.')), None);
        assert_eq!(pending_notice_keys().is_empty(), !rebound, "{rebound}: key");

        if rebound {
            assert!(env.view.handle_setting_notice_click(col, row));
            assert!(pending_notice_keys().is_empty());
        }
    }
    restore_default_keybinds();
}

#[test]
#[serial]
fn setting_notice_dot_hint_and_key_respect_pane_keyboard_ownership() {
    let mut env = create_test_env_with_sessions(1);
    env.view.suggestions_view = Some(crate::tui::suggestions::SuggestionsView::idle_for_test());
    env.view.suggestions_focused = true;
    assert!(env.view.home_takes_char('.'));
    show_pending_notices(&mut env, vec![attach_mode_notice()]);
    let shown = render_home_to_string(&mut env.view, 200, 24);
    assert!(!shown.contains(". dismiss"), "{shown}");
    let (col, row) = dismiss_cell(&shown).unwrap_or_else(|| panic!("no dismiss in\n{shown}"));
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(pending_notice_keys(), ["session.default_attach_mode"]);
    assert!(env.view.handle_setting_notice_click(col, row));
    assert!(pending_notice_keys().is_empty());

    let mut env = create_test_env_with_sessions(2);
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.trashed_at = Some(crate::time::Timestamp::now())
    });
    env.view.select_session_by_id(&id);
    let generation = env.view.instance_at(0).lifecycle_generation;
    env.view.retained_focus = Some((id, generation));
    assert!(env.view.retained_reader_focused());
    assert!(env.view.home_takes_char('.'));
    show_pending_notices(&mut env, vec![attach_mode_notice()]);
    let shown = render_home_to_string(&mut env.view, 200, 24);
    assert!(!shown.contains(". dismiss"), "{shown}");
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(pending_notice_keys(), ["session.default_attach_mode"]);
}

#[test]
#[serial]
fn setting_notice_wraps_its_remainder_on_narrow_terminals() {
    for width in [40, 60] {
        let mut env = create_test_env_with_sessions(1);
        show_pending_notices(&mut env, vec![attach_mode_notice()]);
        let shown = render_home_to_string(&mut env.view, width, 24);
        for part in [
            "session.default_attach_mode",
            "Tmux",
            "Live mode",
            "1.28.0",
            "Interaction.",
        ] {
            assert!(
                shown.contains(part),
                "{width}: {part:?} missing from\n{shown}"
            );
        }
        let (col, row) = dismiss_cell(&shown).unwrap_or_else(|| panic!("no dismiss in\n{shown}"));
        assert!(env.view.handle_setting_notice_click(col, row));
        assert!(pending_notice_keys().is_empty());
    }
}

/// Live send relays `.` to the agent, so it hides the line and `.` cannot dismiss it; the
/// line comes back once live send ends, and a key does not dismiss a line that was not drawn.
#[test]
#[serial]
fn setting_notice_hides_while_live_send_captures_and_keys_do_not_dismiss_it_then() {
    let mut env = create_test_env_with_sessions(1);
    show_pending_notices(&mut env, vec![attach_mode_notice()]);
    env.view.live_send = Some(live_send_state("s1", "one", "aoe_one"));

    let live = render_home_to_string(&mut env.view, 200, 24);
    assert!(!live.contains("Open a Session with"));
    assert!(dismiss_cell(&live).is_none());
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(pending_notice_keys(), ["session.default_attach_mode"]);

    env.view.live_send = None;
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(
        pending_notice_keys(),
        ["session.default_attach_mode"],
        "a key cannot dismiss a line not drawn"
    );

    let shown = render_home_to_string(&mut env.view, 200, 24);
    assert!(shown.contains("Open a Session with"), "{shown}");
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert!(pending_notice_keys().is_empty());
}

/// An answer sent for a companion extension must not create the session after
/// the form that was waiting for it is gone.
#[test]
#[serial]
fn esc_in_the_form_during_an_extension_install_creates_no_session() {
    let mut env = create_test_env_empty();
    env.view.open_new_session_dialog();
    let (tx, rx) = std::sync::mpsc::channel();
    env.view.pending_extension_decision = Some(crate::tui::home::PendingExtensionDecision {
        result: rx,
        display_name: "OMP".to_string(),
        is_update: false,
        installed: true,
        data: NewSessionData {
            path: "/nonexistent/project-for-the-extension-decision".to_string(),
            tool: "omp".to_string(),
            ..NewSessionData::default()
        },
    });

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.new_dialog.is_none());
    assert!(
        env.view.pending_extension_decision.is_none(),
        "Escape drops the sent answer as it drops a pending offer request"
    );

    assert!(
        tx.send(Ok(())).is_err(),
        "the answer has no receiver left to continue the creation"
    );
    env.view.tick_dialog();
    assert!(
        env.view.info_dialog.is_none() && env.view.pending_creation.is_none(),
        "the cancelled answer must not create a session"
    );
}
