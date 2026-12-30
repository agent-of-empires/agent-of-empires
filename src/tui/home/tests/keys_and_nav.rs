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
        session_id: Some(id.clone()),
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
        session_id: Some(inst.id.clone()),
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
            .home_ask_targets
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
            let (_, rect) = env.view.home_ask_targets[usize::from(answer == '-')];
            assert!(!env.view.handle_home_ask_click(rect.x, rect.y + 1));
            assert!(env.view.handle_home_ask_click(rect.right() - 1, rect.y));
        } else {
            env.view.handle_key(key(KeyCode::Char(answer)), None);
        }
        assert!(!env.view.telemetry_ask, "{answer} answers the question");
        let hidden = render_home_to_string(&mut env.view, 120, 24);
        assert!(!hidden.contains("Share anonymous usage counts?"));
        assert!(env.view.home_ask_targets.is_empty());
    }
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
    assert!(env.view.home_ask_targets.is_empty());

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
        let (_, share) = env.view.home_ask_targets[0];
        crate::session::update_app_state(|state| state.has_responded_to_telemetry = true).unwrap();

        match via {
            "heartbeat" => env.view.reload(),
            "key" => {
                env.view.handle_key(key(KeyCode::Char('+')), None);
            }
            _ => assert!(env.view.handle_home_ask_click(share.x, share.y)),
        }
        assert!(!env.view.telemetry_ask, "{via}");
        assert!(
            !crate::tui::telemetry::consent_in_flight(),
            "{via}: the earlier answer stands"
        );
    }
}

#[tokio::test]
#[serial]
async fn plus_archives_the_unused_sessions_it_counted_then_offers_to_do_it_automatically() {
    use super::super::ask::HomeAsk;
    use crate::daemon::{ArchiveUnusedBody, NamespaceMutation};
    let days_ago = |days| crate::time::Timestamp::now() - crate::time::Duration::days(days);
    let mut forgotten = Instance::new("forgotten", "/tmp/forgotten");
    forgotten.created_at = days_ago(4);
    let current = Instance::new("current", "/tmp/current");
    let (id, current_id) = (forgotten.id.clone(), current.id.clone());
    let mut env = seeded_env(test_home(), &[forgotten, current], false);
    let state = native_state(&["test"]).await;
    crate::server::unused::look(&state).await.unwrap();
    apply_published(&mut env.view, &state).await;

    let shown = render_home_to_string(&mut env.view, 140, 24);
    // The repository's header comes first and has the same name.
    let row = |title: &str| shown.lines().rfind(|line| line.contains(title)).unwrap();
    assert!(row("forgotten").contains("unused"));
    assert!(!row("current").contains("unused"));

    // Held down, the key only asks to confirm.
    env.view.handle_key(key(KeyCode::Char('+')), None);
    env.view.handle_key(key(KeyCode::Char('+')), None);
    assert!(env.view.confirm_dialog.is_some());

    // Another one becomes unused before the answer.
    for row in state.instances.write().await.iter_mut() {
        row.created_at = days_ago(4);
    }
    crate::server::unused::look(&state).await.unwrap();
    apply_published(&mut env.view, &state).await;
    assert!(env.view.is_marked_unused(&current_id));

    let ids = vec![id.clone()];
    let archive = NamespaceMutation::ArchiveUnused(ArchiveUnusedBody { ids });
    super::pickers_groups_sort::settle_namespace(&state, &mut env.view, archive, |view| {
        view.handle_key(key(KeyCode::Char('y')), None);
        Ok(())
    })
    .await
    .unwrap();
    assert!(env.view.get_instance(&id).unwrap().is_archived());

    let offer = Some(HomeAsk::ArchiveAutomatically(1));
    assert_eq!(env.view.home_ask(), offer);
    render_home_to_string(&mut env.view, 140, 24);
    env.view.handle_key(key(KeyCode::Char('-')), None);
    assert_ne!(env.view.home_ask(), offer);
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
fn setting_notices_show_oldest_first_and_state_is_empty_after_both_are_dismissed() {
    let mut env = create_test_env_with_sessions(1);
    let sidebar = setting_notice("session.sidebar_position", "left", "right");
    show_pending_notices(&mut env, vec![attach_mode_notice(), sidebar]);

    let first = render_home_to_string(&mut env.view, 200, 24);
    assert!(first.contains("a click outside leaves"), "{first}");
    assert!(!first.contains("Sidebar position"));

    env.view.handle_key(key(KeyCode::Char('.')), None);
    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert_eq!(pending_notice_keys(), ["session.sidebar_position"]);
    let second = render_home_to_string(&mut env.view, 200, 24);
    assert!(second.contains("Sidebar position"), "{second}");
    assert!(second.contains("Reset in Settings > Defaults."), "{second}");
    assert!(!second.contains("a click outside leaves"));

    env.view.handle_key(key(KeyCode::Char('.')), None);
    assert!(pending_notice_keys().is_empty());
    let last = render_home_to_string(&mut env.view, 200, 24);
    assert!(!last.contains("Sidebar position"));
    assert!(!last.contains("a click outside leaves"));
}

#[test]
#[serial]
fn the_no_agents_dialog_offers_the_missing_plugin_on_a_small_terminal() {
    let mut env = create_test_env_empty();
    let index = env._temp.path().join("featured.toml");
    std::fs::write(
        &index,
        "[plugins.\"acme.zz\"]\nsource = \"gh:acme/zz\"\nversions = {}\nprovides_agents = [\"zzmissing\"]\n",
    )
    .unwrap();
    let _featured =
        crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
    env.view
        .set_available_tools(AvailableTools::with_tools(&[]));
    env.view.handle_key(key(KeyCode::Char('n')), None);

    for (width, height) in [(80, 24), (40, 20)] {
        let shown = render_home_to_string(&mut env.view, width, height);
        assert!(shown.contains("zzmissing: needs aoe plugin"), "{shown}");
        assert!(shown.contains("gh:acme/zz"), "{shown}");
        assert!(shown.contains("[Re-check]"), "{shown}");
    }
}

/// The second row is cut beside the dismiss control, so the page name must fit at 68 columns.
#[test]
#[serial]
fn a_setting_notice_keeps_its_page_name_whole_at_68_columns() {
    let mut env = create_test_env_with_sessions(1);
    let notice = setting_notice("session.custom_agents", "{}", "review-agent");
    show_pending_notices(&mut env, vec![notice]);
    let shown = render_home_to_string(&mut env.view, 68, 24);
    assert!(shown.contains("Settings > Defaults."), "{shown}");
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

/// Live send relays `.` to the agent, so it hides the line and `.` cannot dismiss it; the
/// line comes back once live send ends, and a key does not dismiss a line that was not drawn.
#[test]
#[serial]
fn setting_notice_hides_while_live_send_captures_and_keys_do_not_dismiss_it_then() {
    let mut env = create_test_env_with_sessions(1);
    show_pending_notices(&mut env, vec![attach_mode_notice()]);
    env.view.live_send = Some(live_send_state("s1", "one", "aoe_one"));

    let live = render_home_to_string(&mut env.view, 200, 24);
    assert!(!live.contains("a click outside leaves"));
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
    assert!(shown.contains("a click outside leaves"), "{shown}");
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
        stale: false,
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

/// A second Enter while the answer is saved must not ask for another offer, which
/// would open over the created session and create a second one.
#[test]
#[serial]
fn enter_in_the_form_while_an_extension_answer_is_saved_submits_nothing() {
    let _daemon = crate::session::test_support::EnvGuard::unset(&[
        "AOE_DAEMON_URL",
        "AOE_DAEMON_TOKEN",
        "AOE_DAEMON_PASSPHRASE",
    ]);
    for (saving, submits) in [(true, false), (false, true)] {
        let mut env = create_test_env_empty();
        crate::session::config::update_config(|config| {
            config.acp.structured_view = crate::session::config::StructuredView::Off;
        })
        .unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        env.view.open_new_session_dialog();
        env.view
            .new_dialog
            .as_mut()
            .unwrap()
            .set_path(env._temp.path().to_string_lossy().into_owned());
        let (_tx, rx) = std::sync::mpsc::channel();
        env.view.pending_extension_decision =
            saving.then(|| crate::tui::home::PendingExtensionDecision {
                result: rx,
                display_name: "OMP".to_string(),
                is_update: false,
                installed: true,
                data: NewSessionData::default(),
                stale: false,
            });

        env.view.handle_key(key(KeyCode::Enter), None);

        assert_eq!(
            env.view.pending_extension_offer.is_some(),
            submits,
            "saving {saving}"
        );
        assert_eq!(env.view.pending_extension_decision.is_some(), saving);
        assert!(env.view.new_dialog.is_some(), "the form stays");
        if let Some(offer) = env.view.pending_extension_offer.take() {
            let fetched = offer
                .result
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the offer request finishes");
            assert!(fetched.is_err(), "no Daemon runs in the isolated app dir");
        }
    }
}

#[test]
#[serial]
fn a_sessions_palette_row_ends_with_its_state_and_is_found_by_it() {
    use crate::tui::dialogs::test_render::{draw, find, text};

    let mut env = create_test_env_with_sessions(4);
    let long = "Cache per profile, 日本語日本語日本語 and more words than fit into one row";
    let hours_ago = crate::time::Timestamp::now() - crate::time::Duration::hours(3);
    // The long title takes the place of the age.
    let rows = [
        (long, Status::Idle, "Idle"),
        ("Cache notes", Status::Idle, "Idle · 3h"),
        ("Cache fix", Status::Error, "Error"),
        ("Cache build", Status::Waiting, "Waiting"),
    ];
    for (index, (title, status, _)) in rows.into_iter().enumerate() {
        let id = env.view.instances().nth(index).unwrap().id.clone();
        env.view.mutate_instance(&id, |inst| {
            inst.title = title.into();
            inst.status = status;
            inst.idle_entered_at = (status == Status::Idle).then_some(hours_ago);
        });
    }
    let theme = crate::tui::styles::load_theme("empire");
    for (query, width, found) in [("cache", 100, 4), ("cache", 46, 4), ("waiting", 100, 1)] {
        env.view.command_palette = None;
        let open = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        env.view.handle_key(open, None);
        for c in query.chars() {
            env.view.handle_key(key(KeyCode::Char(c)), None);
        }
        let palette = env.view.command_palette.as_mut().unwrap();
        let screen = draw(width, 24, |frame, theme| {
            palette.render(frame, frame.area(), theme)
        });
        let shown = text(&screen);
        assert_eq!(shown.matches("Cache ").count(), found, "{shown}");
        assert_eq!(shown.contains("Jump to session: "), width == 100, "{shown}");
        for (title, _, state) in &rows[rows.len() - found..] {
            let (x, y) = find(&screen, &title[..9]);
            let row = shown
                .lines()
                .nth(y.into())
                .unwrap()
                .trim_end_matches([' ', '│']);
            assert!(row.ends_with(&format!("  {state}")), "{shown}");
            let marked = screen[(x + 4, y)].modifier;
            let is_marked = marked.contains(ratatui::style::Modifier::UNDERLINED);
            assert_eq!(is_marked, query == "cache");
        }
        assert_eq!(screen[find(&screen, "Waiting")].fg, theme.waiting);
    }
}
