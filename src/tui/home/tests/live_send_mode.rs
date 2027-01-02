//! Live-send wiring at the home view level. Translation correctness
//! is covered by unit tests in src/tui/home/live_send.rs. Here we
//! verify the integration points: keys are captured while live mode
//! is active, Ctrl+q clears the state, the per-keystroke liveness
//! check auto-exits on drift, and the predicate plumbing treats
//! live mode like a modal capture so the rest of the TUI suspends
//! underneath it.

use super::super::live_send::LiveSendState;
use super::*;

/// Seed live-send state pointing at the first instance in the test
/// env, with a matching tmux_name so the drift check passes. Tests
/// that want to trigger drift either install pointing at a missing
/// id or mutate the instance's title after installing.
fn install_live_for_first_session(env: &mut TestEnv) -> String {
    let id = env
        .view
        .flat_items
        .iter()
        .find_map(|item| match item {
            crate::session::Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("test env has no sessions; use install_live_orphan instead");
    install_live_for_session(env, &id);
    id
}

/// The canonical snapshot may reorder visible rows; use the intended session identity.
fn install_live_for_session(env: &mut TestEnv, id: &str) {
    let inst = env.view.get_instance(id).unwrap().clone();
    let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    // CI runs the e2e suite in the same `cargo test` invocation, which populates the global
    // tmux session cache, so the drift check would see this fake name as not in tmux and
    // clear live_send mid-test. Pre-inject it; orphan tests skip this so the
    // instance-missing branch fires instead.
    crate::tmux::test_inject_session_into_cache(&tmux_name);
    env.view.live_send = Some(LiveSendState {
        session_id: Some(inst.id.clone()),
        title: inst.title,
        tmux_name,
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });
}

/// Install live-send state pointing at a session id the env does
/// NOT contain; used to verify the drift check fires (auto-exit
/// + info dialog) when the underlying instance has vanished.
fn install_live_orphan(env: &mut TestEnv) {
    env.view.live_send = Some(LiveSendState {
        session_id: Some("missing-id".to_string()),
        title: "missing-title".to_string(),
        tmux_name: "missing-tmux".to_string(),
        target: crate::tui::home::live_send::LiveSendTarget::Agent,
        exit_chords: crate::tui::home::live_send::parse_chord_list(
            crate::tui::home::live_send::DEFAULT_EXIT_CHORD,
        ),
        leader: None,
    });
}

/// A lock-loss flag from the live-send worker (another window stole the size-owner lock)
/// exits live mode from the main-loop poll, with no keystroke needed, and drops the worker.
/// No dialog opens: the footer names who took control and the key that takes it back, at
/// 80 and 120 columns, until the selection moves or live mode starts again.
#[test]
#[serial]
fn a_takeover_ends_live_mode_with_a_footer_line_not_a_dialog() {
    use crate::tui::home::live_send::{LiveSendWorker, LiveTakeover, TakenLive};
    let mut env = create_test_env_with_sessions(2);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    let tmux_name = env.view.live_send.as_ref().unwrap().tmux_name.clone();
    let taken = |taker| {
        Some(TakenLive {
            session_id: Some(id.clone()),
            tmux_name: tmux_name.clone(),
            taker,
        })
    };
    env.view.live_send_worker = Some(LiveSendWorker::spawn(
        "fake".to_string(),
        None,
        crate::tui::session_feed::NativeLease::valid_for_test(),
        None,
        false,
    ));

    // Flag not set: the poll is a no-op and live mode stays.
    assert!(!env.view.poll_live_send_takeover());
    assert!(env.view.live_send.is_some());

    env.view
        .live_send_worker
        .as_ref()
        .expect("worker mounted")
        .force_lock_lost_for_test();
    assert!(env.view.poll_live_send_takeover());
    assert!(env.view.live_send.is_none(), "live mode must exit");
    assert!(
        env.view.live_send_worker.is_none(),
        "worker must be dropped"
    );
    assert!(env.view.info_dialog.is_none(), "a takeover opens no dialog");
    // The fake pane has no size-owner lock, so the holder is unknown.
    assert_eq!(env.view.live_takeover, taken(LiveTakeover::Other));
    assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));

    // (lock owner id, footer line)
    for (owner, line) in [
        (Some("live-3"), "Web dashboard took control"),
        (Some("tui-4812-2"), "Another TUI took control"),
        (Some("pty-1"), "Another window took control"),
        (None, "Another window took control"),
    ] {
        let taker = LiveTakeover::from_owner_id(owner);
        env.view.live_takeover = taken(taker);
        for width in [80, 120] {
            let out = render_home_to_string(&mut env.view, width, 24);
            let footer = out.lines().last().unwrap_or_default();
            assert!(
                footer.contains(&format!("{line} · ↵ take control")),
                "{owner:?} at {width} cols:\n{footer}"
            );
            assert!(!footer.contains("Live"), "Enter is named once: {footer}");
        }
    }

    // Moving to another Session clears it, and coming back doesn't bring it back.
    let cursor = env.view.cursor;
    env.view.handle_key(key(KeyCode::Down), None);
    assert_ne!(env.view.selected_session.as_deref(), Some(id.as_str()));
    assert!(env.view.live_takeover.is_none());
    env.view.cursor = cursor;
    env.view.update_selected();
    assert!(env.view.live_takeover.is_none());

    // Enter only queues live entry, which may still be refused; entering live mode clears it.
    env.view.live_takeover = taken(LiveTakeover::Web);
    let action = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        matches!(&action, Some(Action::EnterLiveSend(sid)) if *sid == id),
        "{action:?}"
    );
    assert_eq!(env.view.live_takeover, taken(LiveTakeover::Web));
}

/// The worker is not pinned here, as for every Session whose status is not Error.
#[test]
#[serial]
fn live_mode_ends_once_a_shell_replaced_the_agent() {
    use crate::tmux::test_helpers::{
        only_pane_id, require_tmux, settle_server, wait_for_pane_command, TmuxTestSession,
    };
    use crate::tui::home::live_send::LiveSendWorker;
    require_tmux!();
    settle_server();
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    install_live_for_first_session(&mut env);
    let fixture = TmuxTestSession::new("aoe_test_live_replaced");
    let tmux = |args: &[&str]| {
        let status = crate::tmux::tmux_command().args(args).status().unwrap();
        assert!(status.success(), "{args:?}");
    };
    tmux(&["new-session", "-d", "-s", fixture.name(), "exec cat"]);
    let pane = only_pane_id(fixture.name());
    wait_for_pane_command(&pane, "cat");
    let session = crate::tmux::Session::from_name(fixture.name());
    env.view.live_send_worker = Some(LiveSendWorker::spawn_for_pane(
        fixture.name().to_string(),
        None,
        crate::tui::session_feed::NativeLease::valid_for_test(),
        None,
        Some(session.observe_input_pane(&pane).unwrap()),
        true,
    ));
    let wait_for_lock = |held: bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while session.size_owner().is_some() != held {
            assert!(std::time::Instant::now() < deadline, "never held={held}");
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    wait_for_lock(true);
    assert!(!env.view.poll_live_send_takeover());

    tmux(&["respawn-pane", "-k", "-t", &pane, "sh"]);
    wait_for_lock(false);
    assert!(env.view.poll_live_send_takeover());
    assert!(env.view.live_send.is_none() && env.view.live_send_worker.is_none());
    let screen = render_home_to_string(&mut env.view, 28, 24);
    assert!(screen.contains("pane now runs a shell."), "{screen}");
}

/// Ctrl+q is the safety chord: it exits cleanly even when the session vanished, so a stuck
/// live mode is recoverable without a dialog. Any other key is swallowed without bubbling an
/// Action (which would race the live state), and on a vanished session auto-exits with an
/// info dialog so the user isn't typing into the void.
#[test]
#[serial]
fn live_mode_keys_exit_on_chord_or_drift() {
    let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    let x = key(KeyCode::Char('x'));
    // (orphaned session, key, stays live, info dialog)
    for (orphan, key_event, stays_live, dialog) in [
        (false, ctrl_q, false, false),
        (true, ctrl_q, false, false),
        (false, x, true, false),
        (true, x, false, true),
    ] {
        let mut env = if orphan {
            let mut env = create_test_env_empty();
            install_live_orphan(&mut env);
            env
        } else {
            let mut env = create_test_env_with_sessions(1);
            install_live_for_first_session(&mut env);
            env
        };
        // The TUI is a thin daemon client: forwarding a live keystroke needs the
        // native driver mounted, or every case here would exercise the refusal path.
        let _native_driver = env.view.session_feed.terminal_driver_for_test();
        let action = env.view.handle_key(key_event, None);
        let case = format!("orphan={orphan} key={key_event:?}");
        if stays_live {
            assert!(action.is_none(), "{case}");
        }
        assert_eq!(env.view.live_send.is_some(), stays_live, "{case}");
        assert_eq!(env.view.info_dialog.is_some(), dialog, "{case}");
    }
}

#[test]
#[serial]
fn drift_check_auto_exits_when_session_renamed() {
    // A rename that carried the tmux session with it leaves the worker holding a name tmux
    // no longer has, so the next keystroke auto-exits. Force the cache to the post-rename
    // state so the id-anchored resolution has nothing stale to adopt.
    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    env.view.mutate_instance(&id, |inst| {
        inst.title = "renamed-after-entry".to_string();
    });
    let inst = env.view.get_instance(&id).unwrap().clone();
    let renamed = crate::tmux::Session::generate_name(&inst.id, &inst.title);
    let guard = crate::tmux::SessionCacheGuard::capture();
    guard.force_present(&[renamed.as_str()]);

    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None);
    assert!(env.view.live_send.is_none());
    assert!(env.view.info_dialog.is_some());
}

/// A rename dialog opened on top of live-send (reachable via the right-click menu, which
/// stays clickable while attached) must receive pastes. `handle_paste` gave live-send
/// absolute priority, so the clipboard streamed into the agent's pane while the user stared
/// at a focused dialog input; the key path already routed to overlays, but paste did not.
#[test]
#[serial]
fn paste_routes_to_rename_dialog_opened_over_live_send() {
    let mut env = create_test_env_with_sessions(1);
    env.view.update_selected();
    install_live_for_first_session(&mut env);
    env.view.open_rename_for_selected();
    assert!(env.view.rename_dialog.is_some());
    assert!(
        env.view.live_send.is_some(),
        "live-send must stay active underneath the dialog"
    );

    env.view.handle_paste("pasted-title");

    assert_eq!(
        env.view.rename_dialog.as_ref().unwrap().title_value(),
        "pasted-title",
        "paste must land in the dialog's focused input, not the pane behind it"
    );
}

#[cfg(unix)]
#[test]
#[serial]
fn recovered_live_send_previews_and_types_into_the_same_pane() {
    use crate::tmux::test_helpers::{
        only_pane_id, require_tmux, settle_server, split_pane, wait_for_pane_command,
        TmuxTestSession,
    };
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::session_feed::NativeLease;
    use std::time::{Duration, Instant};

    fn wait_for_screen(view: &mut HomeView, wanted: &str, forbidden: Option<&str>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let screen = render_home_to_string(view, 120, 45);
            if let Some(wrong) = forbidden {
                assert!(
                    !screen.contains(wrong),
                    "displayed the wrong pane:\n{screen}"
                );
            }
            if screen.contains(wanted) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "never displayed {wanted}:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    require_tmux!();
    let mut env = create_test_env_with_sessions(1);
    let _native = env.view.session_feed.terminal_driver_for_test();
    let inst = env.view.instance_at(0);
    let id = inst.id.clone();
    let fixture = TmuxTestSession::from_name(crate::tmux::Session::generate_name(&id, &inst.title));
    let name = fixture.name();
    env.view
        .mutate_instance(&id, |inst| inst.tool = "claude".into());
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &id, "Error");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&id);
    env.view.split_terminal = false;
    env.view.vt_live_enabled = true;
    env.view.show_last_prompt = true;
    settle_server();
    let mut args: Vec<String> = [
        "new-session",
        "-d",
        "-s",
        name,
        "sh",
        "-c",
        "stty -echo; printf '%s\\n' '❯ default-question' 'DEFAULT_PANEL'; exec cat",
    ]
    .map(String::from)
    .into();
    crate::tmux::utils::append_pane_base_index_args(&mut args, name);
    assert!(crate::tmux::tmux_command()
        .args(args)
        .status()
        .unwrap()
        .success());
    let first = only_pane_id(name);
    let receipt = split_pane(
        name,
        "stty -echo; printf '%s\\n' '❯ receipt-question' 'RECEIPT_PANEL'; exec cat",
    );
    wait_for_pane_command(&first, "cat");
    wait_for_pane_command(&receipt, "cat");
    let present = crate::tmux::SessionCacheGuard::capture();
    present.force_present(&[name]);

    // Warm the actual window cache before pinning another pane in that same window.
    wait_for_screen(&mut env.view, "DEFAULT_PANEL", None);
    wait_for_screen(&mut env.view, "last prompt: default-question", None);
    let enter = |view: &mut HomeView, pane: &str| {
        view.enter_live_send_with(
            &id,
            name,
            LiveSendTarget::Agent,
            NativeLease::valid_for_test(),
            Some(crate::tmux::test_helpers::observe_test_agent(name, pane)),
            Some(
                crate::tmux::Session::from_name(name)
                    .observe_input_pane(pane)
                    .unwrap(),
            ),
        )
        .expect("enter recovered live send");
    };
    enter(&mut env.view, &receipt);
    wait_for_screen(&mut env.view, "RECEIPT_PANEL", Some("DEFAULT_PANEL"));
    wait_for_screen(
        &mut env.view,
        "last prompt: receipt-question",
        Some("default-question"),
    );
    for ch in "typed-marker".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    wait_for_screen(&mut env.view, "typed-marker", Some("DEFAULT_PANEL"));
    let tmux = crate::tmux::Session::from_name(name);
    assert!(tmux
        .capture_pane_at(&receipt, 30)
        .unwrap()
        .contains("typed-marker"));
    assert!(!tmux
        .capture_pane_at(&first, 30)
        .unwrap()
        .contains("typed-marker"));

    enter(&mut env.view, &first);
    wait_for_screen(&mut env.view, "DEFAULT_PANEL", Some("RECEIPT_PANEL"));
    env.view.preview_selection = Some(PreviewSelection {
        anchor: (0, 0),
        extent: (1, 0),
        finalized: true,
    });
    assert!(crate::tmux::tmux_command()
        .args(["kill-pane", "-t", &first])
        .status()
        .unwrap()
        .success());
    assert_eq!(only_pane_id(name), receipt);
    wait_for_screen(&mut env.view, "No output available", Some("RECEIPT_PANEL"));
    env.view.teardown_live_send();
    wait_for_screen(&mut env.view, "RECEIPT_PANEL", Some("DEFAULT_PANEL"));
}

mod paste_splitting {
    //! `split_paste_for_live_send` decomposes a pasted string into
    //! tmux operations the live-send worker can actually deliver.
    //! Single-line pastes stay on the simple `Literal` + `Named("Tab")`
    //! path so raw shells and bracketed-paste-unaware agents keep
    //! working. Multi-line pastes are dispatched as one `TmuxKey::Paste`
    //! payload without escape markers; tmux delegates bracketed-paste
    //! handling to `paste-buffer -p`, so the agent sees one paste instead
    //! of one `Enter` per line.

    use crate::tui::home::input::split_paste_for_live_send;
    use crate::tui::home::live_send::TmuxKey;

    fn lit(s: &str) -> TmuxKey {
        TmuxKey::Literal(s.to_string())
    }
    fn named(name: &str) -> TmuxKey {
        TmuxKey::Named(name.to_string())
    }

    /// Expected shape for a multi-line paste: one `Paste` action
    /// carrying the payload verbatim. No bracketed-paste markers
    /// appear here on purpose. tmux adds them via `paste-buffer -p`
    /// only for panes that set DECSET 2004, so a raw shell or SQL
    /// REPL no longer receives markers it would render as literal
    /// `00~` / `01~` text. Interior newlines stay `\n`; tmux
    /// translates them to CR when it performs the paste.
    fn paste(body: &str) -> Vec<TmuxKey> {
        vec![TmuxKey::Paste(body.to_string())]
    }

    #[test]
    fn paste_shapes_are_normalized_and_dispatched() {
        let cases = [
            ("printable", "hello world", vec![lit("hello world")]),
            ("multiline", "first\nsecond", paste("first\nsecond")),
            ("trailing newline", "only line\n", paste("only line\n")),
            ("leading newline", "\nbody", paste("\nbody")),
            // Windows and legacy-Mac line endings normalize to LF in the
            // payload; tmux translates LF to CR while performing the paste.
            ("crlf to lf", "a\r\nb", paste("a\nb")),
            ("bare cr to lf", "a\rb", paste("a\nb")),
            (
                "single-line tab",
                "a\tb",
                vec![lit("a"), named("Tab"), lit("b")],
            ),
            ("multiline tab", "a\tb\nc", paste("a\tb\nc")),
            // BEL and ESC have no safe mapping and are dropped.
            (
                "single-line control bytes",
                "a\x07b\x1bc",
                vec![lit("a"), lit("b"), lit("c")],
            ),
            ("multiline control bytes", "a\x07b\x1bc\nd", paste("abc\nd")),
            (
                "drag-select multiline",
                "alpha beta\nsecond line\nthird",
                paste("alpha beta\nsecond line\nthird"),
            ),
            ("multiline utf8", "café\n🚀", paste("café\n🚀")),
        ];

        for (name, input, expected) in cases {
            assert_eq!(split_paste_for_live_send(input), expected, "{name}");
        }
    }
}

/// Leader `t` re-enters live send on the other half of the agent/terminal pair, through
/// the same `EnterLiveSend` action as a fresh entry, and only a plain `t` counts.
#[test]
#[serial]
fn leader_t_swaps_live_target_between_agent_and_terminal() {
    use crate::tui::home::live_send::{parse_chord, LiveSendTarget};

    let mut env = create_test_env_with_sessions(1);
    let _native_driver = env.view.session_feed.terminal_driver_for_test();
    let id = install_live_for_first_session(&mut env);
    let cases = [
        (
            "agent to terminal",
            LiveSendTarget::Agent,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Terminal),
        ),
        (
            "terminal to agent",
            LiveSendTarget::Terminal,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Agent),
        ),
        (
            "container to agent",
            LiveSendTarget::ContainerTerminal,
            KeyModifiers::NONE,
            Some(LiveSendTarget::Agent),
        ),
        (
            "tool to terminal",
            LiveSendTarget::Tool("lazygit".into()),
            KeyModifiers::NONE,
            Some(LiveSendTarget::Terminal),
        ),
        (
            "modified t is not the swap",
            LiveSendTarget::Agent,
            KeyModifiers::CONTROL,
            None,
        ),
    ];
    for (name, from, modifiers, expected) in cases {
        let state = env.view.live_send.as_mut().expect("live");
        state.target = from;
        state.leader = parse_chord("C-b");
        env.view.pending_live_send_target = LiveSendTarget::Agent;
        let view_before = env.view.view_mode.clone();

        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            None,
        );
        let action = env
            .view
            .handle_key(KeyEvent::new(KeyCode::Char('t'), modifiers), None);

        match expected {
            Some(target) => {
                assert!(
                    matches!(&action, Some(Action::EnterLiveSend(sid)) if *sid == id),
                    "{name}: {action:?}"
                );
                assert_eq!(env.view.pending_live_send_target, target, "{name}");
            }
            None => assert!(action.is_none(), "{name}: {action:?}"),
        }
        assert!(
            env.view.live_send.is_some(),
            "{name}: live mode must survive"
        );
        assert_eq!(
            env.view.view_mode, view_before,
            "{name}: the view follows only once prepare_live_send succeeds"
        );
    }
}

#[test]
fn tool_admission_rejects_reserved_rows_and_uses_fresh_configuration() {
    use std::process::Command;
    if std::env::var_os("AOE_TEST_TOOL_ADMISSION_CHILD").is_none() {
        if !Command::new("tmux")
            .arg("-V")
            .status()
            .is_ok_and(|status| status.success())
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let home = TempDir::new().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tui::home::tests::live_send_mode::tool_admission_rejects_reserved_rows_and_uses_fresh_configuration", "--nocapture"])
            .env("AOE_TEST_TOOL_ADMISSION_CHILD", "1")
            .env("AOE_TMUX_SOCKET", home.path().join("tmux.sock"))
            .env("HOME", home.path())
            .env("SHELL", "/bin/sh")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut env = create_test_env_empty();
    let project = env._temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut instance = Instance::new("tool admission", project.to_str().unwrap());
    instance.source_profile = "test".into();
    let id = instance.id.clone();
    env.view.add_instance(instance.clone());
    let storage = Storage::open_unwatched("test").unwrap();
    instance
        .try_acquire_lifecycle_reservation(
            LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )
        .unwrap();
    storage
        .update(|rows, _| {
            rows.push(instance.clone());
            Ok(())
        })
        .unwrap();
    let stale_marker = project.join("stale-command");
    let fresh_marker = project.join("fresh-command");
    env.view.tool_configs.insert(
        "probe".into(),
        crate::session::config::ToolSessionConfig {
            command: format!(
                "printf stale > {}; exec sleep 120",
                crate::session::environment::shell_escape(&stale_marker.to_string_lossy())
            ),
            ..Default::default()
        },
    );
    crate::session::config::update_config(|config| {
        config.tools.insert(
            "probe".into(),
            crate::session::config::ToolSessionConfig {
                command: format!(
                    "printf fresh > {}; exec sleep 120",
                    crate::session::environment::shell_escape(&fresh_marker.to_string_lossy())
                ),
                ..Default::default()
            },
        );
    })
    .unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let name = crate::tmux::ToolSession::generate_name(&id, &instance.title, "probe");
    let _tool = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
    // The daemon prepares panes through `start_tool_with_size_in`, so the
    // reservation guard is asserted on that entry point.
    let mut reserved = env.view.get_instance(&id).cloned().expect("instance");
    assert!(
        reserved
            .start_tool_with_size_in("probe", None, &storage, None, None, false)
            .is_err(),
        "a reserved purge admitted a tool"
    );
    assert!(!crate::tmux::Session::from_name(&name).exists());
    storage
        .update(|rows, _| {
            rows[0].lifecycle_reservation = None;
            Ok(())
        })
        .unwrap();
    let mut released = env.view.get_instance(&id).cloned().expect("instance");
    released
        .start_tool_with_size_in("probe", None, &storage, None, None, false)
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !fresh_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the freshly configured command did not run"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(fresh_marker).unwrap(), b"fresh");
    assert!(
        !stale_marker.exists(),
        "the cached command ran instead of durable configuration"
    );
}

/// A session with a send preparing for its agent: the Daemon's snapshot applied, native
/// interaction held open by the returned driver, and `message` submitted to `ids[0]`.
fn a_pending_send(
    sessions: usize,
    message: &str,
) -> (
    TestEnv,
    impl FnMut(
        Result<crate::daemon::RuntimeCursor, String>,
        Option<crate::daemon::TerminalTarget>,
    ) -> Option<crate::tui::session_feed::SessionRequest>,
    Vec<String>,
) {
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(sessions);
    let native = env.view.session_feed.engagement_native_driver_for_test();
    let ids: Vec<String> = (0..sessions)
        .map(|i| env.view.instance_at(i).id.clone())
        .collect();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &ids[0], "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&ids[0]);
    assert!(env.view.send_drafts.is_empty());
    env.view
        .prepare_send_target(&ids[0], LiveSendTarget::Agent, message.into(), None)
        .expect("the send prepares");
    assert!(env.view.info_dialog.is_none());
    (env, native, ids)
}

/// Opens the send dialog for `id` as m does, adds `typed`, and returns what Enter sends.
fn send_from_dialog(env: &mut TestEnv, id: &str, typed: &str) -> Option<Action> {
    use crate::tui::home::live_send::LiveSendTarget;
    env.view
        .open_send_dialog_for(id.to_owned(), id, LiveSendTarget::Agent, None);
    env.view
        .send_message_dialog
        .as_mut()
        .expect("the send dialog opens")
        .handle_paste(typed);
    env.view.handle_key(key(KeyCode::Enter), None)
}

#[test]
#[serial]
fn recovered_send_keeps_the_draft_when_the_agent_changes_before_delivery() {
    use crate::tui::session_feed::{NativeLease, RecoveryPane};

    let mut env = create_test_env_with_sessions(1);
    let _native = env.view.session_feed.engagement_native_driver_for_test();
    let inst = env.view.instance_at(0);
    let id = inst.id.clone();
    let receipt = RecoveryPane {
        generation: inst.lifecycle_generation,
        identity: crate::tmux::test_helpers::test_agent_identity("%42"),
    };
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows[0].lifecycle_generation += 1;
            Ok(())
        })
        .unwrap();
    env.view.finish_send(
        &id,
        "unused",
        crate::tui::home::live_send::LiveSendTarget::Agent,
        "hello",
        &NativeLease::valid_for_test(),
        Some(&receipt),
    );
    assert_reopens_with_hello(
        &mut env,
        &id,
        "replaced agent",
        "The agent changed before the message was sent. Try again.",
        false,
    );
}

/// A send refused before or at delivery, or dropped by something the person didn't do, keeps
/// its text: once the refusal is dismissed, the send dialog reopens for the same session with
/// that text, and Enter sends it again. A trashed row's refusal is the end instead.
#[test]
#[serial]
fn a_refused_send_keeps_its_text() {
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::send::{NATIVE_UNAVAILABLE, SESSION_GONE, TRASH_READ_ONLY};
    #[derive(Clone, Copy)]
    enum Refused {
        /// `deliver_to_live_pane` refused, such as for a person's draft.
        AtDelivery,
        /// The row is archived when the receipt arrives.
        StartBlocked,
        /// The row is gone when the receipt arrives.
        SessionGone,
        /// The stored row is gone, so the input lock refuses.
        InputLock,
        /// The pane preparation at submit refuses a trashed row.
        Prepare,
        /// The Daemon refuses the agent preparation for an archived row.
        Daemon,
        /// The command channel closed before the receipt was handled.
        NativeAtReceipt,
        /// The receipt's lease was issued under a native grant that has since changed.
        RevokedAtReceipt,
        /// Native interaction ends while the pane is still preparing.
        NativeWhilePreparing,
        /// The native grant changes while the pane is still preparing.
        RevokedWhilePreparing,
        /// The Daemon disconnects while the pane is still preparing.
        DisconnectedWhilePreparing,
        /// The row is trashed while the pane is still preparing.
        TrashedWhilePreparing,
        /// The selected row is trashed while preparing, through the read-only enforcement.
        SelectedTrashedWhilePreparing,
        /// The row is gone while the pane is still preparing.
        GoneWhilePreparing,
        /// A dialog the person didn't open is on screen while the pane is still preparing.
        InfoDialogShowing,
        /// "Reload Failed" is on screen when the send is refused, then clears itself on
        /// recovery; another session's send is refused meanwhile.
        ReloadFailedShowing,
        /// A paste opens this session's send dialog behind the refusal.
        SendDialogOpenedBehind,
        /// Another session's send dialog is opened behind the refusal.
        OtherSendDialogOpenedBehind,
        /// A paste opens this session's send dialog while the pane prepares, and the native
        /// grant changes before the next reconcile, so the send is refused under that dialog.
        SendDialogOpenedBefore,
        /// "Reload Failed" is on screen when a trashed row's send is refused, so no draft holds
        /// its text when the dialog clears on recovery.
        ReloadFailedShowingTrashed,
        /// The row is trashed and restored while the refusal is on screen.
        TrashedAndRestoredUnderTheRefusal,
    }
    for (case, refused, refusal) in [
        (
            "at-delivery",
            Refused::AtDelivery,
            "The agent's input box holds text someone typed",
        ),
        (
            "start-blocked",
            Refused::StartBlocked,
            &*crate::session::StartBlocked::Archived.to_string(),
        ),
        ("session-gone", Refused::SessionGone, SESSION_GONE),
        ("input-lock", Refused::InputLock, "session no longer exists"),
        ("prepare", Refused::Prepare, TRASH_READ_ONLY),
        (
            "daemon",
            Refused::Daemon,
            &*crate::session::StartBlocked::Archived.to_string(),
        ),
        (
            "native-unavailable-at-receipt",
            Refused::NativeAtReceipt,
            NATIVE_UNAVAILABLE,
        ),
        (
            "revoked-at-receipt",
            Refused::RevokedAtReceipt,
            NATIVE_UNAVAILABLE,
        ),
        (
            "native-drops-while-preparing",
            Refused::NativeWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "revoked-while-preparing",
            Refused::RevokedWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "daemon-disconnects-while-preparing",
            Refused::DisconnectedWhilePreparing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "row-trashed-while-preparing",
            Refused::TrashedWhilePreparing,
            TRASH_READ_ONLY,
        ),
        (
            "selected-row-trashed-while-preparing",
            Refused::SelectedTrashedWhilePreparing,
            TRASH_READ_ONLY,
        ),
        (
            "row-gone-while-preparing",
            Refused::GoneWhilePreparing,
            SESSION_GONE,
        ),
        (
            "info-dialog-already-showing",
            Refused::InfoDialogShowing,
            "An unrelated error",
        ),
        (
            "reload-failed-showing",
            Refused::ReloadFailedShowing,
            NATIVE_UNAVAILABLE,
        ),
        (
            "send-dialog-opened-behind-the-refusal",
            Refused::SendDialogOpenedBehind,
            NATIVE_UNAVAILABLE,
        ),
        (
            "other-send-dialog-opened-behind-the-refusal",
            Refused::OtherSendDialogOpenedBehind,
            NATIVE_UNAVAILABLE,
        ),
        (
            "send-dialog-opened-before-the-refusal",
            Refused::SendDialogOpenedBefore,
            NATIVE_UNAVAILABLE,
        ),
        (
            "reload-failed-showing-trashed",
            Refused::ReloadFailedShowingTrashed,
            TRASH_READ_ONLY,
        ),
        (
            "trashed-and-restored-under-the-refusal",
            Refused::TrashedAndRestoredUnderTheRefusal,
            NATIVE_UNAVAILABLE,
        ),
    ] {
        let preparing = matches!(
            refused,
            Refused::NativeWhilePreparing
                | Refused::RevokedWhilePreparing
                | Refused::DisconnectedWhilePreparing
                | Refused::TrashedWhilePreparing
                | Refused::SelectedTrashedWhilePreparing
                | Refused::GoneWhilePreparing
                | Refused::InfoDialogShowing
                | Refused::ReloadFailedShowing
                | Refused::SendDialogOpenedBehind
                | Refused::OtherSendDialogOpenedBehind
                | Refused::SendDialogOpenedBefore
                | Refused::ReloadFailedShowingTrashed
                | Refused::TrashedAndRestoredUnderTheRefusal
        );
        if preparing {
            let sessions = if matches!(
                refused,
                Refused::ReloadFailedShowing | Refused::OtherSendDialogOpenedBehind
            ) {
                2
            } else {
                1
            };
            let (mut env, native, ids) = a_pending_send(sessions, "hello");
            let id = ids[0].clone();
            let trashed = |row: &mut Instance| row.trashed_at = Some(crate::time::Timestamp::now());
            match refused {
                Refused::NativeWhilePreparing => {
                    drop(native);
                    env.view.apply_session_feed();
                }
                Refused::RevokedWhilePreparing => {
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::DisconnectedWhilePreparing => {
                    use crate::tui::session_feed::SidebarSource;
                    env.view.set_sidebar_source(
                        SidebarSource::Disconnected,
                        Some("connect ECONNREFUSED"),
                    );
                    assert!(env.view.info_dialog.is_none(), "{case}: Home is hidden");
                    assert!(!env.view.deferred_refusal_dialog.is_empty());
                    env.view.set_sidebar_source(SidebarSource::Connecting, None);
                    let snapshot =
                        super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle");
                    env.view.session_feed.publish_for_test(snapshot);
                    env.view.apply_session_feed();
                }
                Refused::TrashedWhilePreparing => {
                    env.view.mutate_instance(&id, trashed);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::SelectedTrashedWhilePreparing => {
                    env.view.mutate_instance(&id, trashed);
                    env.view.enforce_trash_read_only();
                }
                Refused::GoneWhilePreparing => {
                    env.view.instances.shift_remove(&id);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::InfoDialogShowing => {
                    env.view.info_dialog = Some(InfoDialog::new("Error", refusal));
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                }
                Refused::SendDialogOpenedBehind
                | Refused::OtherSendDialogOpenedBehind
                | Refused::SendDialogOpenedBefore => {
                    // handle_paste isn't gated on the info dialog and doesn't reconcile; its
                    // Agent route needs a live pane, so open the dialog the way it would.
                    let (owner, paste) = match refused {
                        Refused::OtherSendDialogOpenedBehind => (ids[1].clone(), "x"),
                        _ => (id.clone(), "more"),
                    };
                    let open = |env: &mut TestEnv| {
                        env.view.open_send_dialog_for(
                            owner.clone(),
                            &owner,
                            LiveSendTarget::Agent,
                            Some(paste),
                        )
                    };
                    let before = matches!(refused, Refused::SendDialogOpenedBefore);
                    if before {
                        open(&mut env);
                    }
                    // The revoke is checked before the open dialog would supersede the send.
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(env.view.info_dialog.is_some(), "{case}: the refusal shows");
                    if !before {
                        open(&mut env);
                    }
                    let _ = env.view.handle_key(key(KeyCode::Enter), None);
                    assert!(
                        env.view.info_dialog.is_none(),
                        "{case}: the refusal is dismissed"
                    );
                    let expected = if owner == id { "hello\nmore" } else { "x" };
                    assert_eq!(
                        env.view.handle_key(key(KeyCode::Enter), None),
                        Some(Action::SendMessage(owner.clone(), expected.into())),
                        "{case}: the open dialog kept its text, once"
                    );
                    if owner != id {
                        assert_eq!(
                            send_from_dialog(&mut env, &id, ""),
                            Some(Action::SendMessage(id.clone(), "hello".into())),
                            "{case}: the refused text is its session's draft"
                        );
                    }
                    continue;
                }
                Refused::ReloadFailedShowing => {
                    let other = ids[1].clone();
                    env.view.info_dialog = Some(InfoDialog::new(
                        super::super::watchers::RELOAD_FAILED_TITLE,
                        "x",
                    ));
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    // A second refusal replaces the first one waiting under the dialog.
                    env.view
                        .refuse_send(&other, LiveSendTarget::Agent, "two", "second", refusal);
                    assert!(env.view.try_clear_recovered_reload_dialog(), "{case}");
                    assert!(env.view.info_dialog.is_none(), "{case}");
                    assert!(env.view.send_message_dialog.is_none(), "{case}");
                    assert!(
                        env.view.refused_send.is_none(),
                        "{case}: nothing waits to reopen later"
                    );
                    assert!(
                        env.view
                            .status_flash_text()
                            .is_some_and(|text| text.contains("wasn't sent")),
                        "{case}: the flash says the send failed"
                    );
                    for (session, text) in [(&id, "hello"), (&other, "second")] {
                        assert_eq!(
                            send_from_dialog(&mut env, session, ""),
                            Some(Action::SendMessage(session.clone(), text.into())),
                            "{case}: both refused texts are their sessions' drafts"
                        );
                    }
                    continue;
                }
                Refused::ReloadFailedShowingTrashed => {
                    env.view.info_dialog = Some(InfoDialog::new(
                        super::super::watchers::RELOAD_FAILED_TITLE,
                        "x",
                    ));
                    env.view.mutate_instance(&id, trashed);
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(
                        env.view.send_drafts.is_empty(),
                        "{case}: a trashed row keeps no draft"
                    );
                    assert!(env.view.try_clear_recovered_reload_dialog(), "{case}");
                    assert!(
                        !env.view
                            .status_flash_text()
                            .is_some_and(|text| text.contains("draft")),
                        "{case}: nothing claims a draft"
                    );
                    assert_refusal_is_the_end(&mut env, case, refusal);
                    continue;
                }
                Refused::TrashedAndRestoredUnderTheRefusal => {
                    use crate::tui::session_feed::SessionFeedResult;
                    env.view.session_feed.suspend_for_dashboard();
                    assert!(env.view.take_native_attachment().is_none(), "{case}");
                    assert!(env.view.info_dialog.is_some(), "{case}: the refusal shows");
                    for trash in [true, false] {
                        let SessionFeedResult::Snapshot(mut snapshot) =
                            super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                        else {
                            unreachable!()
                        };
                        let next = std::sync::Arc::make_mut(&mut snapshot);
                        next.contents.sessions[0].trashed_at =
                            trash.then(|| crate::time::Timestamp::now().to_rfc3339());
                        next.contents.sessions[0].lifecycle_generation += 1;
                        env.view
                            .session_feed
                            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                        env.view.apply_session_feed();
                    }
                    assert!(
                        env.view
                            .get_instance(&id)
                            .is_some_and(|row| !row.is_trashed()),
                        "{case}: the row is restored"
                    );
                    assert!(
                        env.view.send_drafts.is_empty(),
                        "{case}: trash took the draft"
                    );
                    let _ = env.view.handle_key(key(KeyCode::Enter), None);
                    assert!(env.view.info_dialog.is_none(), "{case}");
                    assert!(
                        env.view.send_message_dialog.is_none(),
                        "{case}: the trashed text doesn't come back"
                    );
                    continue;
                }
                _ => unreachable!(),
            }
            // Dropping the driver drops the queued preparation unanswered, so its outcome is unknown.
            let unknown = matches!(refused, Refused::NativeWhilePreparing);
            if matches!(
                refused,
                Refused::TrashedWhilePreparing | Refused::SelectedTrashedWhilePreparing
            ) {
                assert_refusal_is_the_end(&mut env, case, refusal);
            } else {
                assert_reopens_with_hello(&mut env, &id, case, refusal, unknown);
            }
            continue;
        }
        // The Daemon's refusal needs a stored row its snapshot can carry.
        let mut env = match refused {
            Refused::Daemon => create_test_env_with_sessions(1),
            _ => create_test_env_empty(),
        };
        // Keeps the command channel open, so native interaction is available.
        let mut native = env.view.session_feed.engagement_native_driver_for_test();
        let mut inst = Instance::new("session-one", "/tmp/test");
        // Match the displayed profile: add_instance does not infer a storage owner.
        inst.source_profile = "test".into();
        let id = match refused {
            Refused::Daemon => env.view.instance_at(0).id.clone(),
            _ => inst.id.clone(),
        };
        match refused {
            Refused::StartBlocked => inst.archived_at = Some(crate::time::Timestamp::now()),
            Refused::Prepare => inst.trashed_at = Some(crate::time::Timestamp::now()),
            _ => {}
        }
        if !matches!(refused, Refused::SessionGone | Refused::Daemon) {
            env.view.add_instance(inst);
            // These cases model a refusal from the selected row, not navigation
            // to another row. Adding a fixture instance does not select it.
            if !matches!(refused, Refused::Prepare) {
                env.view.archived_section_collapsed = false;
                env.view.flat_items = env.view.build_flat_items();
                env.view.select_session_by_id(&id);
                assert_eq!(
                    env.view.selected_session.as_deref(),
                    Some(id.as_str()),
                    "{case}"
                );
            }
        }
        let lease = match refused {
            Refused::RevokedAtReceipt => {
                let lease = env.view.session_feed.native_lease_for_test();
                env.view.session_feed.suspend_for_dashboard();
                assert!(lease.revoked(), "{case}");
                lease
            }
            _ => crate::tui::session_feed::NativeLease::valid_for_test(),
        };
        match refused {
            Refused::AtDelivery => {
                env.view
                    .refuse_send(&id, LiveSendTarget::Agent, "session-one", "hello", refusal)
            }
            Refused::Prepare => {
                let prepared =
                    env.view
                        .prepare_send_target(&id, LiveSendTarget::Agent, "hello".into(), None);
                assert!(prepared.is_err(), "{case}: prepared");
            }
            Refused::Daemon => {
                // Expanded, so the archived row can be selected.
                env.view.archived_section_collapsed = false;
                let snapshot = super::session_feed_tests::archived_daemon_snapshot(&env.view, &id);
                env.view.session_feed.publish_for_test(snapshot);
                env.view.apply_session_feed();
                assert!(env
                    .view
                    .get_instance(&id)
                    .is_some_and(|row| row.is_archived()));
                env.view.select_session_by_id(&id);
                env.view
                    .prepare_send_target(&id, LiveSendTarget::Agent, "hello".into(), None)
                    .expect("an archived row passes the local checks");
                assert!(env.view.info_dialog.is_none(), "{case}: refused locally");
                let target = crate::daemon::TerminalTarget {
                    tmux_session: "unused".into(),
                    status: crate::daemon::TerminalTargetStatus::Alive,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                };
                assert!(
                    native(Err(refusal.into()), Some(target)).is_some(),
                    "{case}: no preparation was submitted"
                );
                env.view.apply_session_feed();
                assert!(env.view.take_native_attachment().is_none(), "{case}");
            }
            Refused::NativeAtReceipt => {
                drop(native);
                env.view
                    .finish_send(&id, "unused", LiveSendTarget::Agent, "hello", &lease, None);
            }
            _ => env
                .view
                .finish_send(&id, "unused", LiveSendTarget::Agent, "hello", &lease, None),
        }
        if matches!(refused, Refused::SessionGone) {
            assert!(
                env.view.send_drafts.is_empty(),
                "{case}: a row that is gone keeps no draft"
            );
        }
        if matches!(refused, Refused::Prepare) {
            assert_refusal_is_the_end(&mut env, case, refusal);
        } else {
            assert_reopens_with_hello(&mut env, &id, case, refusal, false);
        }
    }
}

#[test]
#[serial]
fn queued_agent_send_requires_idle_evidence_and_keeps_its_draft() {
    use crate::daemon::{TerminalTarget, TerminalTargetStatus};
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, mut native, ids) = a_pending_send(1, "hello");
    let target = TerminalTarget {
        tmux_session: "unused".into(),
        status: TerminalTargetStatus::Alive,
        agent_process_confirmed: true,
        agent_pane_id: Some("%4".into()),
        agent_pane_identity: None,
        input_pane: None,
        lifecycle_generation: 1,
        profile: "test".into(),
    };
    let request = native(Err("launch_indeterminate".into()), Some(target))
        .expect("the queued TUI send prepared the agent");
    match request {
        crate::tui::session_feed::SessionRequest::EnsureAgent {
            only_if_running,
            require_idle_evidence,
            ..
        } => {
            assert!(!only_if_running, "a send may revive its pane");
            assert!(
                require_idle_evidence,
                "a queued TUI send must require first idle evidence"
            );
        }
        _ => panic!("expected an agent ensure request"),
    }
    env.view.apply_session_feed();
    assert!(env.view.take_native_attachment().is_none());
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.message()),
        Some("launch_indeterminate")
    );
    assert_eq!(
        env.view
            .send_drafts
            .get(&(ids[0].clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello"),
        "the refused queued send keeps its draft"
    );
}

/// A trashed row is read-only, so its refusal is the end: dismissing it reopens no send dialog.
fn assert_refusal_is_the_end(env: &mut TestEnv, case: &str, refusal: &str) {
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.message()),
        Some(refusal),
        "{case}: the refusal shows"
    );
    let _ = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.info_dialog.is_none(), "{case}");
    assert!(
        env.view.send_message_dialog.is_none(),
        "{case}: no send dialog reopens for a read-only row"
    );
    assert!(env.view.refused_send.is_none(), "{case}");
    assert!(
        env.view.send_drafts.is_empty(),
        "{case}: a read-only row keeps no draft"
    );
}

/// The refusal shows over a waiting send dialog, and dismissing it reopens the dialog with
/// "hello" for `id`, which Enter sends again. With `unknown`, the send's preparation has an
/// unknown outcome, whose confirmation takes the first Enter; unlocking it leaves the dialog.
fn assert_reopens_with_hello(
    env: &mut TestEnv,
    id: &str,
    case: &str,
    refusal: &str,
    unknown: bool,
) {
    let message = env.view.info_dialog.as_ref().unwrap().message();
    if refusal == crate::tui::home::send::NATIVE_UNAVAILABLE {
        assert!(
            message.contains("was not sent: aoe cannot type into the agent right now."),
            "{case}: {message}"
        );
    } else {
        assert_eq!(message, refusal, "{case}: the refusal shows");
    }
    if unknown {
        assert!(
            !message.contains("outcome unknown"),
            "{case}: confirmation owns the uncertainty"
        );
    }
    assert!(
        env.view.send_message_dialog.is_none(),
        "{case}: the send dialog waits under the refusal"
    );
    let _ = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.info_dialog.is_none(), "{case}");
    let confirm = |env: &TestEnv| {
        env.view
            .confirm_dialog
            .as_ref()
            .map(|dialog| dialog.action().to_owned())
    };
    if unknown {
        assert!(env.view.confirm_dialog.is_none(), "{case}: wait for draw");
        env.view.apply_session_feed();
        assert!(
            env.view.send_message_dialog.is_none(),
            "{case}: no send covers confirmation"
        );
        assert_eq!(
            confirm(env).as_deref(),
            Some("resolve_indeterminate"),
            "{case}: the preparation's unknown outcome asks to be resolved"
        );
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(id),
            "{case}"
        );
        // Resolving requires a live command transport and the applied canonical snapshot.
        let _reconnected = env.view.session_feed.command_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, id, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        assert!(
            env.view.session_feed.current_snapshot_applied(),
            "{case}: reconnected canonical state"
        );
        assert!(
            !env.view.session_feed.can_submit(id),
            "{case}: still quarantined"
        );
        // Keep Blocked is the default. Choose Unlock explicitly, then confirm.
        env.view.handle_key(key(KeyCode::Left), None);
        assert!(
            env.view.handle_key(key(KeyCode::Enter), None).is_none(),
            "{case}: Unlock"
        );
        assert!(
            env.view.session_feed.can_submit(id),
            "{case}: explicitly unlocked"
        );
        assert!(
            env.view.pending_indeterminate_resolution.is_none(),
            "{case}: unlocked"
        );
        assert!(
            env.view
                .send_message_dialog
                .as_ref()
                .is_some_and(|dialog| !dialog.is_empty()),
            "{case}: the send dialog keeps its text"
        );
    }
    assert_eq!(confirm(env), None, "{case}");
    assert!(
        env.view.send_message_dialog.is_some(),
        "{case}: the send dialog reopens after resolution"
    );
    let resent = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        matches!(&resent, Some(Action::SendMessage(session, message)) if session == id && message == "hello"),
        "{case}: {resent:?}"
    );
}

#[test]
#[serial]
fn native_send_refusal_waits_for_home_after_offline_reconnect() {
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::session_feed::{SessionFeedResult, SidebarSource};

    let (mut env, _native, ids) = a_pending_send(1, "hello");
    let id = &ids[0];
    assert_eq!(env.view.sidebar_source, SidebarSource::Daemon);
    assert!(env.view.pending_native_attachment.is_some());
    let draft_key = (id.clone(), LiveSendTarget::Agent);
    let reason = "was not sent: aoe cannot type into the agent right now.";

    // A refresh, not a key dispatch, loses the Daemon while native preparation
    // is still in flight. Home cannot draw the refusal under the takeover.
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Unavailable("fixture offline".into()));
    env.view.apply_session_feed();
    assert_eq!(env.view.sidebar_source, SidebarSource::Disconnected);
    assert!(env.view.pending_native_attachment.is_none());
    assert!(env.view.info_dialog.is_none());
    assert!(env
        .view
        .deferred_refusal_dialog
        .iter()
        .any(|(owner, target, text)| owner == id
            && target == &LiveSendTarget::Agent
            && text.contains(reason)));
    assert_eq!(
        env.view.send_drafts.get(&draft_key).map(String::as_str),
        Some("hello")
    );
    assert!(!render_home_to_string(&mut env.view, 120, 40).contains("Send Failed"));

    // The reconnect gate used by r. Keep the fixture command transport alive
    // rather than spawning a daemon; the healthy snapshot arrives with Enter.
    env.view.set_sidebar_source(SidebarSource::Connecting, None);
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed_before_input();
    assert_eq!(env.view.sidebar_source, SidebarSource::Daemon);
    assert!(env.view.info_dialog.is_none(), "no unseen input target");
    let action = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(!matches!(action, Some(Action::SendMessage(..))));
    assert!(env.view.info_dialog.is_none(), "wait for the draw pass");
    assert!(env.view.send_message_dialog.is_none());
    assert_eq!(
        env.view.send_drafts.get(&draft_key).map(String::as_str),
        Some("hello")
    );

    env.view.apply_session_feed();
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Send Failed"), "{screen}");
    assert!(screen.contains("was not sent"), "{screen}");
    assert_reopens_with_hello(
        &mut env,
        id,
        "offline reconnect",
        crate::tui::home::send::NATIVE_UNAVAILABLE,
        false,
    );
}

/// A feed update that wakes input must not install a new modal under that key.
#[test]
#[serial]
fn native_drop_defers_dialogs_and_preserves_refusal_diagnostics() {
    use crate::daemon::SessionMutation;
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, native, ids) = a_pending_send(2, "hello");
    env.view
        .session_feed
        .submit(ids[1].clone(), SessionMutation::Stop)
        .unwrap();
    drop(native);
    assert!(env.view.apply_session_feed_before_input());
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.send_message_dialog.is_none());
    assert!(env.view.update_confirm_dialog.is_none());
    assert!(env.view.pending_indeterminate_resolution.is_none());
    assert_eq!(env.view.pending_indeterminate_queue.len(), 2);
    assert_eq!(
        env.view
            .send_drafts
            .get(&(ids[0].clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello")
    );
    // The Enter that woke the feed cannot unlock an unseen confirmation.
    let entered = env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        matches!(entered, Some(Action::EnterLiveSend(id)) if id == ids[0]),
        "waking Enter follows the normal selected-row action, not an unseen modal"
    );
    for id in &ids {
        assert!(!env.view.session_feed.can_submit(id));
    }
    assert!(env.view.pending_indeterminate_resolution.is_none());

    env.view.apply_session_feed();
    let refusal = env.view.info_dialog.as_ref().unwrap();
    assert_eq!(refusal.title(), "Send Failed");
    assert!(refusal
        .message()
        .contains("was not sent: aoe cannot type into the agent right now."));
    for id in &ids {
        assert!(!refusal.message().contains(id), "no internal row id");
    }
    assert!(!refusal.message().contains("outcome unknown"));
    assert!(env.view.confirm_dialog.is_none());
    // Dismissal leaves the next confirmation to the draw pass.
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_some());
    assert!(env.view.send_message_dialog.is_none());
    let _reconnected = env.view.session_feed.command_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &ids[0], "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert!(env.view.session_feed.current_snapshot_applied());
    for index in 0..ids.len() {
        let resolving = env.view.pending_indeterminate_resolution.clone().unwrap();
        assert!(!env.view.session_feed.can_submit(&resolving));
        env.view.handle_key(key(KeyCode::Left), None);
        assert!(env.view.handle_key(key(KeyCode::Enter), None).is_none());
        assert!(env.view.session_feed.can_submit(&resolving));
        assert!(
            env.view.confirm_dialog.is_none(),
            "promotion waits for draw"
        );
        if index + 1 < ids.len() {
            if env.view.send_message_dialog.is_some() {
                // The send owner was unlocked first. Its visible composer blocks
                // the other confirmation until explicitly dismissed.
                env.view.apply_session_feed();
                assert!(env.view.confirm_dialog.is_none());
                env.view.handle_key(key(KeyCode::Esc), None);
            } else {
                assert!(env.view.refused_send_belongs_to(&ids[0]));
            }
            env.view.apply_session_feed();
        }
    }
    assert!(env.view.confirm_dialog.is_none());
    assert_eq!(
        env.view
            .send_drafts
            .get(&(ids[0].clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello"),
    );
    // If the first Unlock reopened the composer, the explicit cancellation above
    // left its draft intact. Otherwise the owner's later Unlock reopened it.
    if env.view.send_message_dialog.is_none() {
        env.view
            .open_send_dialog_for(ids[0].clone(), &ids[0], LiveSendTarget::Agent, None);
    }
    assert!(env.view.send_message_dialog.is_some());
    assert!(
        matches!(env.view.handle_key(key(KeyCode::Enter), None), Some(Action::SendMessage(id, text)) if id == ids[0] && text == "hello")
    );
}

#[test]
#[serial]
fn dismissing_a_refusal_does_not_offer_an_unseen_confirmation_in_a_live_burst() {
    use crate::daemon::SessionMutation;
    use crate::tui::home::live_send::LiveSendTarget;
    let mut env = create_test_env_with_sessions(4);
    let live = env.view.instance_at(0).id.clone();
    let owner = env.view.instance_at(1).id.clone();
    let known = env.view.instance_at(2).id.clone();
    let unknown = env.view.instance_at(3).id.clone();
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &live, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&live);
    assert_eq!(env.view.selected_session.as_deref(), Some(live.as_str()));
    install_live_for_session(&mut env, &live);
    assert_eq!(
        env.view
            .live_send
            .as_ref()
            .and_then(|state| state.session_id.as_deref()),
        Some(live.as_str())
    );
    env.view.refuse_send(
        &owner,
        LiveSendTarget::Agent,
        "owner",
        "draft",
        "agent refused",
    );
    env.view
        .session_feed
        .submit(known.clone(), SessionMutation::Stop)
        .unwrap();
    let stop = driver().unwrap();
    assert_eq!(stop.id, known);
    stop.fail_client(crate::daemon::DaemonClientError::Status {
        status: reqwest::StatusCode::CONFLICT,
        code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
        body: "private".into(),
        truncated: false,
    });
    env.view
        .session_feed
        .submit(unknown.clone(), SessionMutation::Stop)
        .unwrap();
    let stop = driver().unwrap();
    assert_eq!(stop.id, unknown);
    drop(stop);
    env.view.apply_session_feed();
    let refusal = env.view.info_dialog.as_ref().unwrap();
    assert_eq!(refusal.title(), "Send Failed");
    assert!(refusal.message().contains("Stop did not complete"));
    assert!(env.view.live_send.is_some());
    assert!(env.view.wants_paste_burst());
    assert!(!env.view.session_feed.can_submit(&unknown));
    // App dispatches these two short-burst keys without an intervening draw.
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('y')), None);
    assert!(env.view.pending_indeterminate_resolution.is_none());
    assert!(!env.view.session_feed.can_submit(&unknown));
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(unknown.as_str())
    );
    assert!(env.view.refused_send_belongs_to(&owner));
}

#[test]
#[serial]
fn resolving_from_the_live_palette_waits_for_a_draw_between_burst_keys() {
    use crate::daemon::SessionMutation;
    use crate::tui::home::live_send::parse_chord;
    let mut env = create_test_env_with_sessions(3);
    let known = env.view.instance_at(1).id.clone();
    let unknown = env.view.instance_at(2).id.clone();
    let owner = env.view.instance_at(0).id.clone();
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&owner);
    assert_eq!(env.view.selected_session.as_deref(), Some(owner.as_str()));
    install_live_for_session(&mut env, &owner);
    assert_eq!(
        env.view.live_send.as_ref().unwrap().session_id.as_deref(),
        Some(owner.as_str())
    );
    env.view.live_send.as_mut().unwrap().leader = parse_chord("C-b");
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        None,
    );
    env.view.handle_key(key(KeyCode::Char('k')), None);
    assert!(env.view.command_palette.is_some());
    for c in "Resolve unknown runtime change".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    env.view
        .session_feed
        .submit(known.clone(), SessionMutation::Stop)
        .unwrap();
    let refused = driver().unwrap();
    assert_eq!(refused.id, known);
    refused.fail_client(crate::daemon::DaemonClientError::Status {
        status: reqwest::StatusCode::CONFLICT,
        code: Some(crate::daemon::ApiErrorCode::LifecycleLocked),
        body: "private".into(),
        truncated: false,
    });
    env.view
        .session_feed
        .submit(unknown.clone(), SessionMutation::Stop)
        .unwrap();
    let lost = driver().unwrap();
    assert_eq!(lost.id, unknown);
    drop(lost);
    env.view.apply_session_feed_before_input();
    assert!(env.view.wants_paste_burst());
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.confirm_dialog.is_none());
    assert!(!env.view.session_feed.can_submit(&unknown));
    // App replays this short burst without drawing between its keys.
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.command_palette.is_none());
    assert!(env.view.confirm_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('y')), None);
    assert!(!env.view.session_feed.can_submit(&unknown));
    assert!(env.view.pending_indeterminate_resolution.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Runtime change"
    );
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(unknown.as_str())
    );
    assert!(!env.view.session_feed.can_submit(&unknown));
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.session_feed.can_submit(&unknown));
    assert!(
        driver().is_none(),
        "Unlock does not replay the lost command"
    );
}

#[test]
#[serial]
fn another_quarantine_cannot_consume_the_refused_send() {
    use crate::daemon::SessionMutation;
    use crate::tui::home::live_send::LiveSendTarget;
    for action in ["unlock", "keyboard-keep", "mouse-keep"] {
        let mut env = create_test_env_with_sessions(2);
        let owner = env.view.instance_at(0).id.clone();
        let other = env.view.instance_at(1).id.clone();
        let mut driver = env.view.session_feed.capture_request_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        env.view.select_session_by_id(&owner);
        env.view
            .prepare_send_target(&owner, LiveSendTarget::Agent, "hello".into(), None)
            .unwrap();
        let send = driver().unwrap();
        assert_eq!(send.id, owner);
        env.view
            .session_feed
            .submit(other.clone(), SessionMutation::Stop)
            .unwrap();
        let stop = driver().unwrap();
        assert_eq!(stop.id, other);
        // Observe the unrelated unknown before the send's unknown, independently
        // of the pending-command HashMap's iteration order.
        drop(stop);
        env.view.apply_session_feed_before_input();
        drop(send);
        env.view.apply_session_feed_before_input();
        assert!(env.view.info_dialog.is_none());
        // App applies the feed before taking the native preparation. On a
        // healthy connection the lost receipt must be taken as a refusal,
        // not superseded by the other row's not-yet-drawn confirmation.
        env.view.apply_session_feed();
        assert!(env.view.confirm_dialog.is_none());
        assert!(env.view.pending_native_attachment.is_some());
        assert!(env.view.take_native_attachment().is_none());
        assert!(env.view.pending_native_attachment.is_none());
        let refusal = env.view.info_dialog.as_ref().unwrap();
        assert_eq!(refusal.title(), "Send Failed");
        assert!(refusal
            .message()
            .contains("was not sent: aoe cannot type into the agent right now."));
        env.view.handle_key(key(KeyCode::Enter), None);
        env.view.apply_session_feed();
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(other.as_str())
        );
        assert!(env.view.refused_send_belongs_to(&owner));
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        assert!(env.view.session_feed.current_snapshot_applied());
        match action {
            "unlock" => {
                env.view.handle_key(key(KeyCode::Left), None);
                env.view.handle_key(key(KeyCode::Enter), None);
            }
            "keyboard-keep" => {
                env.view.handle_key(key(KeyCode::Enter), None);
            }
            "mouse-keep" => {
                let theme = crate::tui::styles::load_theme("empire");
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        env.view.render(frame, area, &theme, None);
                    })
                    .unwrap();
                let no = env
                    .view
                    .confirm_dialog
                    .as_ref()
                    .unwrap()
                    .no_button_area_for_test();
                assert!(no.width > 0);
                assert!(env
                    .view
                    .handle_dialog_click(no.x + no.width / 2, no.y + no.height / 2));
            }
            _ => unreachable!(),
        }
        assert_eq!(
            env.view.session_feed.can_submit(&other),
            action == "unlock",
            "{action}"
        );
        assert!(!env.view.session_feed.can_submit(&owner));
        assert!(env.view.refused_send_belongs_to(&owner), "{action}");
        assert!(env.view.confirm_dialog.is_none());
        assert!(env.view.send_message_dialog.is_none());
        env.view.apply_session_feed();
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(owner.as_str())
        );
        env.view.handle_key(key(KeyCode::Left), None);
        assert!(env.view.handle_key(key(KeyCode::Enter), None).is_none());
        assert!(env.view.session_feed.can_submit(&owner));
        assert!(env.view.send_message_dialog.is_some());
        assert!(!env.view.refused_send_belongs_to(&owner));
        assert_eq!(
            env.view
                .send_drafts
                .get(&(owner.clone(), LiveSendTarget::Agent))
                .map(String::as_str),
            Some("hello"),
        );
        assert!(
            matches!(env.view.handle_key(key(KeyCode::Enter), None), Some(Action::SendMessage(id, text)) if id == owner && text == "hello"),
            "{action}"
        );
    }
}

#[test]
#[serial]
fn a_known_refusal_resumes_after_an_unrelated_quarantine() {
    use crate::daemon::SessionMutation;
    use crate::tui::home::live_send::LiveSendTarget;
    for (action, prompt_failure, resend_before_draw) in [
        ("unlock", false, false),
        ("keyboard-keep", false, false),
        ("mouse-keep", false, false),
        ("unlock", true, false),
        ("unlock", false, true),
    ] {
        let mut env = create_test_env_with_sessions(2);
        let owner = env.view.instance_at(0).id.clone();
        let other = env.view.instance_at(1).id.clone();
        let mut driver = env.view.session_feed.capture_request_driver_for_test();
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        env.view.select_session_by_id(&owner);

        // The at-delivery refusal is known, rather than a lost command reply.
        env.view.refuse_send(
            &owner,
            LiveSendTarget::Agent,
            "first",
            "hello",
            "The agent has a dialog open.",
        );
        env.view
            .session_feed
            .submit(other.clone(), SessionMutation::Stop)
            .unwrap();
        let stop = driver().unwrap();
        assert_eq!(stop.id, other);
        drop(stop); // A real unanswered row command quarantines only the other row.
        env.view.apply_session_feed_before_input();
        assert_eq!(
            env.view.info_dialog.as_ref().unwrap().title(),
            "Send Failed"
        );
        assert!(env.view.confirm_dialog.is_none());
        assert!(env.view.session_feed.can_submit(&owner));
        assert!(!env.view.session_feed.can_submit(&other));
        env.view.handle_key(key(KeyCode::Enter), None);
        assert!(env.view.confirm_dialog.is_none());
        env.view.apply_session_feed();
        assert_eq!(
            env.view.pending_indeterminate_resolution.as_deref(),
            Some(other.as_str())
        );
        assert!(env.view.refused_send_belongs_to(&owner));
        assert!(env.view.send_message_dialog.is_none());
        let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
        env.view.session_feed.publish_for_test(snapshot);
        env.view.apply_session_feed();
        assert!(env.view.session_feed.current_snapshot_applied());

        match action {
            "unlock" => {
                env.view.handle_key(key(KeyCode::Left), None);
                env.view.handle_key(key(KeyCode::Enter), None);
            }
            "keyboard-keep" => {
                env.view.handle_key(key(KeyCode::Enter), None);
            }
            "mouse-keep" => {
                let theme = crate::tui::styles::load_theme("empire");
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        env.view.render(frame, area, &theme, None);
                    })
                    .unwrap();
                let no = env
                    .view
                    .confirm_dialog
                    .as_ref()
                    .unwrap()
                    .no_button_area_for_test();
                assert!(no.width > 0);
                assert!(env
                    .view
                    .handle_dialog_click(no.x + no.width / 2, no.y + no.height / 2));
            }
            _ => unreachable!(),
        }
        assert_eq!(env.view.session_feed.can_submit(&other), action == "unlock");
        assert!(env.view.session_feed.can_submit(&owner));
        assert!(env.view.refused_send_belongs_to(&owner));
        assert!(env.view.confirm_dialog.is_none());
        assert!(env.view.send_message_dialog.is_none());
        env.view.apply_session_feed_before_input();
        assert!(env.view.send_message_dialog.is_none(), "no unseen composer");

        if resend_before_draw {
            // The person can explicitly reopen the still-retained draft before
            // draw. A successful admission must clear even the already-shown
            // refusal's reopening record, not only an undrawn diagnostic.
            let title = env.view.instance_at(0).title.clone();
            env.view
                .open_send_dialog_for(owner.clone(), &title, LiveSendTarget::Agent, None);
            let Some(Action::SendMessage(id, text)) =
                env.view.handle_key(key(KeyCode::Enter), None)
            else {
                panic!("resubmit the draft");
            };
            assert_eq!(id, owner);
            assert_eq!(text, "hello");
            env.view
                .prepare_send_target(&owner, LiveSendTarget::Agent, text, None)
                .unwrap();
            let admitted = driver().unwrap();
            assert_eq!(admitted.id, owner);
            assert!(!env.view.refused_send_belongs_to(&owner));
            env.view.apply_session_feed();
            assert!(env.view.send_message_dialog.is_none());
            assert!(env.view.info_dialog.is_none());
            assert!(env.view.pending_native_attachment.is_some());
            // The actual admission is the boundary under test, not tmux delivery.
            drop(admitted);
            continue;
        }

        if prompt_failure {
            // A genuine prompt-failure announcement wins the next draw over the composer.
            let instance = env.view.get_instance(&other).unwrap().clone();
            let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
            row.initial_prompt_error = Some("the agent was not ready".into());
            env.view.announce_prompt_failure(&row);
            env.view.apply_session_feed();
            assert_eq!(
                env.view.info_dialog.as_ref().unwrap().title(),
                "Prompt not delivered"
            );
            assert!(env.view.send_message_dialog.is_none());
            assert!(env.view.refused_send_belongs_to(&owner));
            env.view.handle_key(key(KeyCode::Enter), None);
        }
        env.view.apply_session_feed();
        assert!(env.view.info_dialog.is_none());
        assert!(env.view.confirm_dialog.is_none());
        assert!(
            env.view.send_message_dialog.is_some(),
            "{action}: resume A at draw"
        );
        assert!(!env.view.refused_send_belongs_to(&owner));
        assert_eq!(
            env.view
                .send_drafts
                .get(&(owner.clone(), LiveSendTarget::Agent))
                .map(String::as_str),
            Some("hello"),
        );
        assert!(
            matches!(env.view.handle_key(key(KeyCode::Enter), None), Some(Action::SendMessage(id, text)) if id == owner && text == "hello"),
            "{action}"
        );
    }
}

/// A waking Enter submits B's terminal draft while A's unanswered Stop is
/// queued. App's feed-before-take order must preserve B's prepared continuation.
#[test]
#[serial]
fn pending_terminal_send_settles_before_an_unrelated_runtime_confirmation() {
    use crate::daemon::{SessionMutation, TerminalTarget, TerminalTargetStatus};
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::home::panes::PaneIntent;
    use crate::tui::session_feed::SessionRequest;

    let mut env = create_test_env_with_sessions(2);
    let owner = env.view.instance_at(0).id.clone();
    let other = env.view.instance_at(1).id.clone();
    env.view.mutate_instance(&owner, |instance| {
        instance.auxiliary = vec![crate::session::AuxiliaryObservation {
            target: crate::session::AuxiliaryTarget::Host { index: 0 },
            pane: crate::session::PaneObservation {
                state: crate::session::PanePresence::Alive,
                tmux_session: Some("aoe_test_term".into()),
                legacy_tool: None,
            },
        }];
    });
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&owner);
    let title = env.view.instance_at(0).title.clone();
    env.view.open_send_dialog_for(
        owner.clone(),
        &title,
        LiveSendTarget::Terminal,
        Some("hello terminal"),
    );
    env.view
        .session_feed
        .submit(other.clone(), SessionMutation::Stop)
        .unwrap();
    let stop = driver().unwrap();
    assert_eq!(stop.id, other);
    drop(stop);
    env.view.apply_session_feed_before_input();
    assert!(env.view.confirm_dialog.is_none());
    let Some(Action::SendMessage(id, text)) = env.view.handle_key(key(KeyCode::Enter), None) else {
        panic!("the waking Enter must submit the terminal composer");
    };
    assert_eq!(id, owner);
    assert_eq!(text, "hello terminal");
    env.view
        .prepare_send_target(&owner, LiveSendTarget::Terminal, text, None)
        .unwrap();
    let send = driver().unwrap();
    assert_eq!(send.id, owner);
    assert!(matches!(
        &send.request,
        SessionRequest::EnsureAuxiliary { target, .. }
            if matches!(target, crate::session::AuxiliaryTarget::Host { index: 0 })
    ));
    // Match App's tick order, including a tick with the receipt still pending.
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.take_native_attachment().is_none());
    assert!(env.view.pending_native_attachment.is_some());
    let applied = env.view.session_feed.applied_snapshot().unwrap();
    let row = applied
        .contents
        .sessions
        .iter()
        .find(|row| row.id == owner)
        .unwrap();
    send.prepared(
        applied.cursor.clone(),
        TerminalTarget {
            tmux_session: "aoe_test_term".into(),
            status: TerminalTargetStatus::Alive,
            agent_process_confirmed: false,
            agent_pane_id: None,
            agent_pane_identity: None,
            input_pane: None,
            lifecycle_generation: row.lifecycle_generation,
            profile: row.profile.clone(),
        },
    );
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    let ready = env
        .view
        .take_native_attachment()
        .expect("B's prepared send survives A");
    assert_eq!(ready.id, owner);
    assert!(matches!(
        &ready.intent,
        PaneIntent::Send { message, target: LiveSendTarget::Terminal } if message == "hello terminal"
    ));
    assert!(ready.lease.is_valid());
    // No tmux text is sent in this fixture: App would deliver this exact
    // continuation before the next feed/draw. A can now be offered visibly.
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(other.as_str())
    );
}

/// The mount and the active Structured composer both own the next input, not a
/// runtime confirmation that has not been offered yet.
#[tokio::test]
#[serial]
async fn runtime_confirmation_waits_for_the_structured_composer() {
    use crate::daemon::SessionMutation;
    use crate::tui::structured_view::embedded::EmbeddedView;
    let mut env = create_test_env_with_sessions(2);
    let owner = env.view.instance_at(0).id.clone();
    let other = env.view.instance_at(1).id.clone();
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows.iter_mut().find(|row| row.id == owner).unwrap().runtime =
                crate::session::View::Structured;
            Ok(())
        })
        .unwrap();
    env.view
        .mutate_instance(&owner, |row| row.runtime = crate::session::View::Structured);
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &owner, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    env.view.select_session_by_id(&owner);
    assert_eq!(
        env.view.selected_structured_session().as_deref(),
        Some(owner.as_str())
    );
    env.view.view_mode = ViewMode::Structured;
    // A user requested input ownership, even if the mount is still connecting.
    env.view.structured_preview_pending = true;
    env.view.structured_mount_activate = Some(owner.clone());
    env.view
        .session_feed
        .submit(other.clone(), SessionMutation::Stop)
        .unwrap();
    let lost = driver().unwrap();
    assert_eq!(lost.id, other);
    drop(lost);
    env.view.apply_session_feed_before_input();
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(!env.view.session_feed.can_submit(&other));
    let mut view = EmbeddedView::for_test(&owner);
    view.activate();
    view.handle_event(crossterm::event::Event::Paste("structured draft".into()))
        .await
        .unwrap();
    assert_eq!(view.composer_text(), "structured draft");
    env.view.structured_preview_pending = false;
    env.view.structured_mount_activate = None;
    env.view.structured_preview = Some(view);
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.structured_preview.as_ref().unwrap().is_active());
    // Leaving the view really releases the input; only now can Home offer A.
    env.view.structured_preview.as_mut().unwrap().deactivate();
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(other.as_str())
    );
    env.view.handle_key(key(KeyCode::Enter), None); // visible Keep Blocked
    assert!(env.view.confirm_dialog.is_none());
    assert!(!env.view.session_feed.can_submit(&other));
    assert_eq!(
        env.view
            .structured_preview
            .as_ref()
            .unwrap()
            .composer_text(),
        "structured draft"
    );
}

#[test]
#[serial]
fn failed_unlock_preserves_the_refused_send_for_a_later_successful_unlock() {
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, native, ids) = a_pending_send(1, "hello");
    let id = &ids[0];
    drop(native);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Send Failed"
    );
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(id.as_str())
    );
    // The runtime is still disconnected, so Unlock cannot resolve the row.
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Quarantine Retained"
    );
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(!env.view.session_feed.can_submit(id));
    assert!(env.view.refused_send_belongs_to(id));
    assert!(env.view.send_message_dialog.is_none());
    let _reconnected = env.view.session_feed.command_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert!(env.view.session_feed.current_snapshot_applied());
    assert!(env.view.send_message_dialog.is_none());
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for c in "Resolve unknown runtime change".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(id.as_str())
    );
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.session_feed.can_submit(id));
    assert!(!env.view.refused_send_belongs_to(id));
    assert!(env.view.send_message_dialog.is_some());
    assert_eq!(
        env.view
            .send_drafts
            .get(&(id.clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello")
    );
    assert!(
        matches!(env.view.handle_key(key(KeyCode::Enter), None), Some(Action::SendMessage(session, text)) if session == *id && text == "hello")
    );
}

#[test]
#[serial]
fn unlocking_the_old_row_does_not_open_its_draft_over_the_new_selection() {
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, native, ids) = a_pending_send(2, "hello");
    let (owner, other) = (&ids[0], &ids[1]);
    drop(native);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.info_dialog.as_ref().unwrap().title(),
        "Send Failed"
    );
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.select_session_by_id(other);
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, owner, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert_eq!(
        env.view.pending_indeterminate_resolution.as_deref(),
        Some(owner.as_str())
    );
    env.view.handle_key(key(KeyCode::Left), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.session_feed.can_submit(owner));
    assert_eq!(env.view.selected_session.as_deref(), Some(other.as_str()));
    assert!(env.view.send_message_dialog.is_none());
    assert!(!env.view.refused_send_belongs_to(owner));
    assert_eq!(
        env.view
            .send_drafts
            .get(&(owner.clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello"),
    );
    assert!(env
        .view
        .status_flash_text()
        .is_some_and(|text| text.contains("kept as a draft")));
    assert!(driver().is_none());
    env.view.select_session_by_id(owner);
    let Some(Action::SendMessage(id, text)) = send_from_dialog(&mut env, owner, "") else {
        panic!("original draft");
    };
    assert_eq!((&id, text.as_str()), (owner, "hello"));
    env.view
        .prepare_send_target(owner, LiveSendTarget::Agent, text, None)
        .unwrap();
    assert_eq!(driver().expect("owner admitted").id, *owner);
}

#[test]
#[serial]
fn unknown_outcome_labels_distinguish_same_title_sessions_by_project_path() {
    use crate::daemon::SessionMutation;
    let mut env = create_test_env_with_sessions(2);
    let ids = [
        env.view.instance_at(0).id.clone(),
        env.view.instance_at(1).id.clone(),
    ];
    for id in &ids {
        env.view
            .mutate_instance(id, |instance| instance.title = "same-title".into());
    }
    let mut driver = env.view.session_feed.capture_request_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, &ids[0], "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    for id in &ids {
        env.view
            .session_feed
            .submit(id.clone(), SessionMutation::Stop)
            .unwrap();
        let command = driver().unwrap();
        assert_eq!(command.id, *id);
        drop(command);
        env.view.apply_session_feed_before_input();
    }
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_some());
    let theme = crate::tui::styles::load_theme("empire");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            env.view.render(frame, area, &theme, None);
        })
        .unwrap();
    let message = (0..40)
        .map(|y| {
            (0..120)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(message.contains("same-title (/tmp/0)"));
    assert!(message.contains("same-title (/tmp/1)"));
    for id in &ids {
        assert!(!message.contains(id));
    }
}

#[test]
#[serial]
fn default_keep_blocked_preserves_unknown_outcome_and_refused_draft() {
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, native, ids) = a_pending_send(1, "hello");
    let id = &ids[0];
    drop(native);
    env.view.apply_session_feed();
    assert!(env.view.info_dialog.is_some());
    env.view.handle_key(key(KeyCode::Enter), None); // dismiss visible refusal
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    assert!(env.view.confirm_dialog.is_some());
    assert!(env.view.send_message_dialog.is_none());
    let _reconnected = env.view.session_feed.command_driver_for_test();
    let snapshot = super::session_feed_tests::daemon_snapshot(&env.view, id, "Idle");
    env.view.session_feed.publish_for_test(snapshot);
    env.view.apply_session_feed();
    assert!(env.view.session_feed.current_snapshot_applied());
    assert!(env.view.handle_key(key(KeyCode::Enter), None).is_none()); // default: Keep Blocked
    assert!(env.view.confirm_dialog.is_none());
    assert!(env.view.pending_indeterminate_resolution.is_none());
    assert!(!env.view.session_feed.can_submit(id));
    assert!(env
        .view
        .pending_indeterminate_queue
        .iter()
        .any(|(queued, _)| queued == id));
    assert!(env.view.send_message_dialog.is_none());
    assert_eq!(
        env.view
            .send_drafts
            .get(&(id.clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello")
    );
}

#[test]
#[serial]
fn deferred_refusal_reason_survives_when_its_draft_row_is_gone_or_trashed() {
    use crate::tui::session_feed::SessionFeedResult;
    for gone in [true, false] {
        let (mut env, native, ids) = a_pending_send(1, "hello");
        let id = &ids[0];
        drop(native);
        env.view.apply_session_feed_before_input();
        assert!(env.view.info_dialog.is_none());
        let SessionFeedResult::Snapshot(mut snapshot) =
            super::session_feed_tests::daemon_snapshot(&env.view, id, "Idle")
        else {
            unreachable!()
        };
        let next = std::sync::Arc::make_mut(&mut snapshot);
        if gone {
            next.contents.sessions.clear();
        } else {
            next.contents.sessions[0].trashed_at = Some(crate::time::Timestamp::now().to_rfc3339());
            next.contents.sessions[0].lifecycle_generation += 1;
        }
        env.view
            .session_feed
            .publish_for_test(SessionFeedResult::Snapshot(snapshot));
        env.view.apply_session_feed_before_input();
        assert!(env.view.info_dialog.is_none(), "no modal before draw");
        assert!(env.view.refused_send.is_none(), "no stale reopen authority");
        assert!(
            env.view.send_drafts.is_empty(),
            "no draft on a gone or trashed row"
        );
        env.view.apply_session_feed();
        let refusal = env.view.info_dialog.as_ref().unwrap();
        assert_eq!(refusal.title(), "Send Failed");
        assert!(refusal
            .message()
            .contains("was not sent: aoe cannot type into the agent right now."));
        env.view.handle_key(key(KeyCode::Enter), None);
        assert!(env.view.send_message_dialog.is_none());
        assert!(env.view.send_drafts.is_empty());
    }
}

#[test]
#[serial]
fn deferred_refusal_waits_for_an_already_visible_confirmation() {
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, native, ids) = a_pending_send(1, "hello");
    let id = &ids[0];
    env.view.confirm_dialog = Some(crate::tui::dialogs::ConfirmDialog::new(
        "Already visible",
        "Archive this group?",
        "archive_group",
    ));
    drop(native);
    env.view.apply_session_feed_before_input();
    assert!(env.view.info_dialog.is_none());
    env.view.apply_session_feed();
    assert!(
        env.view.info_dialog.is_none(),
        "refusal must not cover an existing confirmation"
    );
    assert_eq!(
        env.view.confirm_dialog.as_ref().unwrap().action(),
        "archive_group"
    );
    assert_eq!(
        env.view
            .send_drafts
            .get(&(id.clone(), LiveSendTarget::Agent))
            .map(String::as_str),
        Some("hello")
    );
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.confirm_dialog.is_none());
    env.view.apply_session_feed();
    let refusal = env.view.info_dialog.as_ref().unwrap();
    assert_eq!(refusal.title(), "Send Failed");
    assert!(refusal
        .message()
        .contains("was not sent: aoe cannot type into the agent right now."));
    assert!(env.view.confirm_dialog.is_none());
    assert!(!env.view.session_feed.can_submit(id));
}

#[test]
#[serial]
fn an_admitted_resend_clears_its_unshown_refusal() {
    use crate::tui::home::live_send::LiveSendTarget;
    let (mut env, mut native, ids) = a_pending_send(1, "hello");
    let id = &ids[0];
    // The Daemon has refused the first preparation, and native interaction is
    // revoked before the feed pass that wakes input observes the refusal.
    let target = crate::daemon::TerminalTarget {
        tmux_session: "unused".into(),
        status: crate::daemon::TerminalTargetStatus::Alive,
        agent_process_confirmed: false,
        agent_pane_id: None,
        agent_pane_identity: None,
        input_pane: None,
        lifecycle_generation: 0,
        profile: "test".into(),
    };
    assert!(native(Err("preparation refused".into()), Some(target)).is_some());
    env.view.session_feed.set_native_permission_for_test(false);
    env.view.apply_session_feed_before_input();
    assert!(env.view.info_dialog.is_none());
    assert!(!env.view.deferred_refusal_dialog.is_empty());
    assert!(env.view.session_feed.can_submit(id));
    // The same composer entry used by m after its live-pane existence check;
    // this fixture uses a real queued preparation, not a local agent process.
    let title = env.view.instance_at(0).title.clone();
    env.view
        .open_send_dialog_for(id.clone(), &title, LiveSendTarget::Agent, None);
    assert!(env
        .view
        .send_message_dialog
        .as_ref()
        .is_some_and(|dialog| !dialog.is_empty()));

    env.view.session_feed.set_native_permission_for_test(true);
    let Some(Action::SendMessage(session, text)) = env.view.handle_key(key(KeyCode::Enter), None)
    else {
        panic!("resubmit the draft");
    };
    assert_eq!(session, *id);
    assert_eq!(text, "hello");
    env.view
        .prepare_send_target(id, LiveSendTarget::Agent, text, None)
        .unwrap();
    assert!(env.view.deferred_refusal_dialog.is_empty());
    env.view.apply_session_feed();
    assert!(
        env.view.info_dialog.is_none(),
        "old diagnostic cannot interrupt the new send"
    );
    assert!(env.view.pending_native_attachment.is_some());
}

#[test]
#[serial]
fn submit_after_native_access_drops_reports_the_actual_target() {
    use crate::tui::home::live_send::LiveSendTarget;
    for (target, destination) in [
        (LiveSendTarget::Agent, "agent"),
        (LiveSendTarget::Terminal, "terminal"),
    ] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let title = env.view.instance_at(0).title.clone();
        let _driver = env.view.session_feed.engagement_native_driver_for_test();
        env.view.select_session_by_id(&id);
        env.view
            .open_send_dialog_for(id.clone(), &title, target.clone(), Some("hello"));
        env.view.session_feed.set_native_permission_for_test(false);
        let Some(Action::SendMessage(session, text)) =
            env.view.handle_key(key(KeyCode::Enter), None)
        else {
            panic!("submit the draft");
        };
        assert_eq!(session, id);
        let error = env
            .view
            .prepare_send_target(&id, target, text, None)
            .unwrap_err();
        assert_eq!(error.to_string(), "Native interaction is unavailable");
        let dialog = env.view.info_dialog.as_ref().unwrap();
        assert!(dialog
            .message()
            .contains(&format!("cannot type into the {destination} right now.")));
        assert_eq!(env.view.send_title("missing-internal-id"), "the Session");
    }
}

/// A send the person's own action supersedes keeps its text without a dialog: the next send
/// dialog for that session opens with it, and one already open for it receives it too.
#[test]
#[serial]
fn a_superseded_send_keeps_its_text_as_a_draft() {
    use crate::tui::home::live_send::LiveSendTarget;
    #[derive(Clone, Copy)]
    enum By {
        SelectingAnotherRow,
        Esc,
        TogglingTheView,
        TogglingTheTerminalMode,
        SwitchingTheProfile,
        StartingAnotherPreparation,
        OpeningTheSendDialogAgain,
        TypingInTheSendDialogAgain,
        TypingAfterAMultiLineSend,
        TypingThenMovingTheCursor,
    }
    for (case, by, sent_text) in [
        ("select-another-row", By::SelectingAnotherRow, "hello"),
        ("esc", By::Esc, "hello"),
        ("toggle-view", By::TogglingTheView, "hello"),
        ("toggle-terminal-mode", By::TogglingTheTerminalMode, "hello"),
        ("switch-profile", By::SwitchingTheProfile, "hello"),
        (
            "another-preparation",
            By::StartingAnotherPreparation,
            "hello",
        ),
        ("send-dialog-again", By::OpeningTheSendDialogAgain, "hello"),
        // The old text goes on the line above what was typed, and the cursor stays at the end
        // of the typing, so the next keystroke ("!") lands there.
        (
            "send-dialog-again-after-typing",
            By::TypingInTheSendDialogAgain,
            "hello\nmore!",
        ),
        // The cursor moves down by every line the old text adds, not by one.
        (
            "send-dialog-again-after-typing-multi-line",
            By::TypingAfterAMultiLineSend,
            "hello\nworld\nmore!",
        ),
        // The cursor stays inside the typing, not just at its end.
        (
            "send-dialog-again-cursor-inside-typing",
            By::TypingThenMovingTheCursor,
            "hello\nmo!re",
        ),
    ] {
        let typed = matches!(
            by,
            By::TypingInTheSendDialogAgain
                | By::TypingAfterAMultiLineSend
                | By::TypingThenMovingTheCursor
        );
        let old = if matches!(by, By::TypingAfterAMultiLineSend) {
            "hello\nworld"
        } else {
            "hello"
        };
        let (mut env, _native, ids) = a_pending_send(2, old);
        let id = ids[0].clone();
        match by {
            By::SelectingAnotherRow => env.view.select_session_by_id(&ids[1]),
            By::Esc => {
                let _ = env.view.handle_key(key(KeyCode::Esc), None);
            }
            By::TogglingTheView => env.view.view_mode = ViewMode::Terminal,
            By::TogglingTheTerminalMode => env.view.toggle_terminal_mode(&id),
            By::SwitchingTheProfile => {
                env.view
                    .switch_profile(Some("other".into()))
                    .expect("switch the active profile");
            }
            By::StartingAnotherPreparation => {
                env.view
                    .prepare_live_send_target(&id, LiveSendTarget::Agent, None)
                    .expect("prepare a replacement for the pending send");
            }
            By::OpeningTheSendDialogAgain
            | By::TypingInTheSendDialogAgain
            | By::TypingAfterAMultiLineSend
            | By::TypingThenMovingTheCursor => {
                env.view
                    .open_send_dialog_for(id.clone(), &id, LiveSendTarget::Agent, None);
                if typed {
                    let dialog = env.view.send_message_dialog.as_mut().expect("open");
                    dialog.handle_paste("more");
                    if matches!(by, By::TypingThenMovingTheCursor) {
                        for _ in 0..2 {
                            let _ = dialog.handle_key(key(KeyCode::Left));
                        }
                    }
                }
            }
        }
        env.view.reconcile_native_attachment();
        assert!(
            env.view.info_dialog.is_none(),
            "{case}: a superseded send shows nothing"
        );
        let sent = if typed || matches!(by, By::OpeningTheSendDialogAgain) {
            assert_eq!(
                env.view
                    .send_drafts
                    .get(&(id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some(old),
                "{case}: the open dialog took the text, and it is the draft too"
            );
            if typed {
                let dialog = env.view.send_message_dialog.as_mut().expect("open");
                dialog.handle_paste("!");
            } else {
                assert!(
                    env.view
                        .send_message_dialog
                        .as_ref()
                        .is_some_and(|dialog| !dialog.is_empty()),
                    "{case}: the open dialog holds the text"
                );
                // Esc closes the dialog; the draft brings the text back.
                let _ = env.view.handle_key(key(KeyCode::Esc), None);
                assert!(env.view.send_message_dialog.is_none(), "{case}");
                env.view
                    .open_send_dialog_for(id.clone(), &id, LiveSendTarget::Agent, None);
            }
            env.view.handle_key(key(KeyCode::Enter), None)
        } else {
            assert_eq!(
                env.view
                    .send_drafts
                    .get(&(id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some("hello"),
                "{case}: the text is the session's draft"
            );
            send_from_dialog(&mut env, &id, "")
        };
        assert!(
            matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == sent_text),
            "{case}: {sent:?}"
        );
    }
}

/// A session's send draft is its own: another session's dialog opens without it, a submitted
/// send takes it (so a delivered one leaves none, and a superseded one puts it back once), and
/// it goes when the row is trashed or purged, not when another profile is shown. A paste that
/// opens the dialog goes on the line after the draft.
#[test]
#[serial]
fn a_send_draft_belongs_to_its_session_until_sent() {
    use crate::tui::home::live_send::LiveSendTarget;
    use crate::tui::session_feed::SessionFeedResult;
    for case in [
        "another-session",
        "submitted",
        "paste-opener",
        "row-trashed",
        "row-purged",
        "row-in-another-profile",
    ] {
        let (mut env, mut native, ids) = a_pending_send(2, "hello");
        let (id, other) = (ids[0].clone(), ids[1].clone());
        env.view.select_session_by_id(&other);
        env.view.reconcile_native_attachment();
        let draft_key = (id.clone(), LiveSendTarget::Agent);
        assert!(env.view.send_drafts.contains_key(&draft_key), "{case}");
        let typed_only = |sent: &Option<Action>, to: &str| matches!(sent, Some(Action::SendMessage(session, message)) if session == to && message == "x");
        match case {
            "another-session" => {
                let sent = send_from_dialog(&mut env, &other, "x");
                assert!(typed_only(&sent, &other), "{case}: {sent:?}");
                let sent = send_from_dialog(&mut env, &id, "");
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "hello"),
                    "{case}: {sent:?}"
                );
            }
            "submitted" => {
                let sent = send_from_dialog(&mut env, &id, "");
                let Some(Action::SendMessage(_, message)) = sent else {
                    panic!("{case}: {sent:?}");
                };
                // The superseded preparation stays pending until the runtime answers it and a
                // snapshot at that cursor applies; a resend before then is refused, text kept.
                let SessionFeedResult::Snapshot(snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let target = crate::daemon::TerminalTarget {
                    tmux_session: "unused".into(),
                    status: crate::daemon::TerminalTargetStatus::Alive,
                    agent_process_confirmed: false,
                    agent_pane_id: None,
                    agent_pane_identity: None,
                    input_pane: None,
                    lifecycle_generation: 0,
                    profile: "test".into(),
                };
                assert!(
                    native(Ok(snapshot.cursor.clone()), Some(target)).is_some(),
                    "{case}: the first preparation was pending"
                );
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    !env.view.session_feed.any_pending(),
                    "{case}: answered and settled"
                );
                env.view.select_session_by_id(&id);
                env.view
                    .prepare_send_target(&id, LiveSendTarget::Agent, message, None)
                    .expect("the resend prepares");
                assert!(
                    env.view.send_drafts.is_empty(),
                    "{case}: the submitted send took the draft"
                );
                env.view.select_session_by_id(&other);
                env.view.reconcile_native_attachment();
                assert_eq!(
                    env.view.send_drafts.get(&draft_key).map(String::as_str),
                    Some("hello"),
                    "{case}: superseded again, the text comes back once"
                );
            }
            "paste-opener" => {
                // Terminal view: an Agent paste needs a live tmux pane to resolve a target,
                // and unit tests have none. The draft is the terminal pane's.
                env.view.view_mode = ViewMode::Terminal;
                env.view.select_session_by_id(&id);
                env.view
                    .send_drafts
                    .insert((id.clone(), LiveSendTarget::Terminal), "term".into());
                env.view.handle_paste("status?");
                assert!(
                    matches!(&env.view.pending_message, Some(crate::tui::home::MessageIntent::Send(session)) if session == &id)
                        && env.view.pending_send_target == LiveSendTarget::Terminal,
                    "{case}: the paste opens the selected session's dialog"
                );
                let sent = env.view.handle_key(key(KeyCode::Enter), None);
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "term\nstatus?"),
                    "{case}: {sent:?}"
                );
            }
            "row-trashed" | "row-purged" => {
                let SessionFeedResult::Snapshot(mut snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let next = std::sync::Arc::make_mut(&mut snapshot);
                if case == "row-trashed" {
                    next.contents.sessions[0].trashed_at =
                        Some(crate::time::Timestamp::now().to_rfc3339());
                    next.contents.sessions[0].lifecycle_generation += 1;
                } else {
                    next.contents.sessions.retain(|row| row.id != id);
                }
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    !env.view.send_drafts.contains_key(&draft_key),
                    "{case}: the draft goes with the row"
                );
                let sent = send_from_dialog(&mut env, &id, "x");
                assert!(typed_only(&sent, &id), "{case}: {sent:?}");
            }
            "row-in-another-profile" => {
                let SessionFeedResult::Snapshot(mut snapshot) =
                    super::session_feed_tests::daemon_snapshot(&env.view, &id, "Idle")
                else {
                    unreachable!()
                };
                let rows = snapshot.contents.sessions.clone();
                let next = std::sync::Arc::make_mut(&mut snapshot);
                next.contents.sessions[0].profile = "elsewhere".into();
                env.view.active_profile = Some(next.contents.sessions[1].profile.clone());
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(snapshot));
                env.view.apply_session_feed();
                assert!(
                    env.view.get_instance(&id).is_none() && env.view.get_instance(&other).is_some(),
                    "{case}: the snapshot applied and left the row out of this profile"
                );
                assert_eq!(
                    env.view.send_drafts.get(&draft_key).map(String::as_str),
                    Some("hello"),
                    "{case}: the draft stays with its live row"
                );
                // Back in the row's profile, a newer snapshot shows it again and the draft sends.
                env.view.active_profile = Some(rows[0].profile.clone());
                let back = super::fixture_snapshot(
                    rows,
                    "test",
                    "test",
                    env.view.session_feed.next_revision_for_test(),
                );
                env.view
                    .session_feed
                    .publish_for_test(SessionFeedResult::Snapshot(std::sync::Arc::new(back)));
                env.view.apply_session_feed();
                assert!(
                    env.view.get_instance(&id).is_some(),
                    "{case}: the row is back"
                );
                let sent = send_from_dialog(&mut env, &id, "");
                assert!(
                    matches!(&sent, Some(Action::SendMessage(session, message)) if *session == id && message == "hello"),
                    "{case}: {sent:?}"
                );
            }
            _ => unreachable!(),
        }
    }
}
