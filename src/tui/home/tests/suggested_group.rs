//! The Suggested row in the Home list and the suggestions pane it opens.

use super::*;
use crate::session::Item;
use crate::tui::suggestions::{StartAnswer, SuggestionsFeed};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn snapshot(count: usize, dismissed: &[usize]) -> serde_json::Value {
    let items: Vec<_> = (0..count)
        .map(|i| {
            serde_json::json!({
                "provider_id": "gh", "id": format!("i{i}"), "title": format!("Item {i}"),
                "reason": "review requested", "source_url": "https://example.test",
                "source_ref": format!("#{i}"), "preview": "", "dismissed": dismissed.contains(&i),
                "draft": { "prompt": "do it" }
            })
        })
        .collect();
    serde_json::json!({
        "providers": [{ "id": "gh", "name": "GitHub" }],
        "items": items,
        "prefs": { "sidebar": true }
    })
}

fn suggested_rows(env: &TestEnv) -> Vec<&Item> {
    env.view
        .flat_items
        .iter()
        .filter(|item| matches!(item, Item::Suggested { .. }))
        .collect()
}

fn select_suggested_row(env: &mut TestEnv) {
    env.view.cursor = env.view.suggested_row().expect("Suggested row");
    env.view.update_selected();
}

fn pane_notice(env: &TestEnv) -> Option<String> {
    env.view.suggestions_view.as_ref()?.notice.clone()
}

fn pane_error(env: &TestEnv) -> Option<String> {
    env.view.suggestions_view.as_ref()?.error.clone()
}

/// S (Ctrl+S in strict mode) moves the cursor to the Suggested row and
/// focuses its pane; with the row hidden it focuses the pane where the cursor
/// is, and Esc gives the preview back to that Session.
#[test]
#[serial]
fn s_selects_the_row_and_focuses_the_pane() {
    for (strict, shortcut, shown) in [
        (false, key(KeyCode::Char('S')), true),
        (
            true,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            true,
        ),
        (false, key(KeyCode::Char('S')), false),
    ] {
        let mut env = create_test_env_with_sessions(2);
        env.view.strict_hotkeys = strict;
        let mut snap = snapshot(2, &[]);
        snap["prefs"]["sidebar"] = shown.into();
        env.view.suggestions_feed.set_snapshot_for_test(snap);
        env.view.rebuild_flat_items();
        env.view.cursor = 0;
        env.view.update_selected();
        let session = env.view.selected_session.clone();

        env.view.handle_key(shortcut, None);
        assert!(
            env.view.suggestions_focused,
            "strict {strict}, shown {shown}"
        );
        assert_eq!(env.view.on_suggested_row(), shown);
        assert!(env.view.suggestions_pane_shown());
        assert_eq!(env.view.suggestions_view.as_ref().unwrap().strict, strict);

        env.view.handle_key(key(KeyCode::Esc), None);
        assert!(!env.view.suggestions_focused);
        assert_eq!(env.view.suggestions_pane_shown(), shown);
        if !shown {
            assert_eq!(env.view.cursor, 0);
            assert_eq!(env.view.selected_session, session);
        }
    }
}

/// Home's own keys do nothing to Home while the pane has the keys.
#[test]
#[serial]
fn home_keys_do_not_reach_home_while_the_pane_is_focused() {
    let (mut env, _requests) = expanded_env(2);
    let (cursor, width) = (env.view.cursor, env.view.list_width);
    for code in [
        KeyCode::Char('n'),
        KeyCode::Char('d'),
        KeyCode::Char('D'),
        KeyCode::Delete,
        KeyCode::Char('l'),
    ] {
        with_authenticated_local_project_registry(&mut env.view, |view| {
            view.handle_key(key(code), None);
        });
        assert!(env.view.suggestions_focused, "{code:?}");
        assert!(
            !env.view.has_non_live_send_overlay(),
            "{code:?} opened a dialog"
        );
        assert!(env.view.new_dialog.is_none(), "{code:?}");
        assert_eq!(
            (env.view.cursor, env.view.list_width),
            (cursor, width),
            "{code:?}"
        );
    }
}

/// Its menu's Open goes live, and the shell must get the keys then.
#[test]
#[serial]
fn a_right_click_on_the_terminal_row_takes_the_keys_from_the_pane() {
    let (mut env, _requests) = expanded_env(1);
    super::plugin_pages::offer_home_terminal(&mut env.view);
    env.view.show_terminal_row = true;
    env.view.refresh_projection_presentation();
    env.view.shelf_inner_area = ratatui::layout::Rect::new(1, 1, 28, 10);
    assert!(env.view.suggestions_focused);

    assert!(env.view.handle_right_click(5, 2));
    let page = env.view.plugin_page_at_cursor();
    assert!(page.is_some_and(|page| page.is_home_terminal()));
    assert!(env.view.context_menu.is_some());
    assert!(!env.view.suggestions_focused);
}

fn expanded_env(count: usize) -> (TestEnv, mpsc::Receiver<String>) {
    let started = StartAnswer::Started {
        session_id: "s-new".into(),
        title: "Prepared title".into(),
    };
    expanded_env_answering(count, started)
}

/// Home with the cursor on the Suggested row and its pane focused; the
/// suggestions worker records its requests and answers a start with `started`.
fn expanded_env_answering(count: usize, started: StartAnswer) -> (TestEnv, mpsc::Receiver<String>) {
    let mut env = create_test_env_with_sessions(1);
    let (sink, requests) = mpsc::channel();
    env.view.suggestions_feed =
        SuggestionsFeed::recording_start_for_test(snapshot(count, &[]), sink, started);
    env.view
        .suggestions_feed
        .set_snapshot_for_test(snapshot(count, &[]));
    env.view.rebuild_flat_items();
    select_suggested_row(&mut env);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.suggestions_focused);
    (env, requests)
}

fn next_request(requests: &mpsc::Receiver<String>) -> String {
    requests
        .recv_timeout(Duration::from_secs(5))
        .expect("a request reaches the worker")
}

fn poll_until(env: &mut TestEnv, done: impl Fn(&TestEnv) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(env) {
        env.view.apply_suggestions_results();
        assert!(Instant::now() < deadline, "condition not reached in time");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn terminal_view_config() {
    // A structured default would make the dialog check for the ACP adapter on the host.
    crate::session::config::update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Terminal;
    })
    .unwrap();
}

#[test]
#[serial]
fn enter_on_a_suggestion_with_no_linked_project_opens_the_prefilled_dialog() {
    let (mut env, requests) = expanded_env_answering(2, StartAnswer::NoProject);
    terminal_view_config();
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    poll_until(&mut env, |env| env.view.new_dialog.is_some());
    assert_eq!(next_request(&requests), "start gh/i0");
    assert_eq!(next_request(&requests), "prepare gh/i0");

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
    assert_eq!(data.title, "Prepared title");
    assert_eq!(data.initial_prompt.as_deref(), Some("Prepared prompt"));
    assert!(data.worktree_enabled, "the preset's worktree row");
    assert!(data.yolo_mode, "the preset's yolo row");
    assert_eq!(
        data.extra_repo_paths,
        ["/tmp/extra"],
        "the repo's other mapped Projects"
    );
}

#[test]
#[serial]
fn enter_starts_a_suggestion_and_the_row_stops_counting_it() {
    let (mut env, requests) = expanded_env(2);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| {
        pane_notice(env).is_some_and(|text| text == "Started Prepared title · Enter opens it")
    });
    assert_eq!(next_request(&requests), "load");
    assert!(env.view.new_dialog.is_none(), "no wizard for a plain start");
    let linked = env
        .view
        .suggestions_feed
        .started_session_for_test(&("gh".into(), "i0".into()));
    assert_eq!(linked.as_deref(), Some("s-new"));
    assert!(
        matches!(suggested_rows(&env)[..], [Item::Suggested { total: 1, .. }]),
        "the Session is listed under its Project instead"
    );
}

#[test]
#[serial]
fn a_second_enter_does_not_start_twice() {
    let (mut env, requests) = expanded_env(2);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| {
        pane_notice(env).is_some_and(|text| text.contains("Started"))
    });
    // The reload after a start follows the first start; a duplicate would come before it.
    assert_eq!(next_request(&requests), "load", "no duplicate start");
}

#[test]
#[serial]
fn hooks_that_need_trust_show_a_review_and_approving_starts_with_its_fingerprint() {
    let answer = StartAnswer::NeedsTrust {
        mcp_summaries: vec![],
        commands: vec!["on create: make setup".into()],
        fingerprint: serde_json::json!({ "project_path": "/repo", "hooks": "abc" }),
    };
    let (mut env, requests) = expanded_env_answering(2, answer);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| env.view.confirm_dialog.is_some());
    assert_eq!(
        env.view.confirm_dialog.as_ref().unwrap().action(),
        "approve_suggestion_hooks"
    );
    env.view.handle_key(key(KeyCode::Char('y')), None);
    assert_eq!(
        next_request(&requests),
        r#"start gh/i0 {"project_path":"/repo","hooks":"abc"}"#
    );
}

#[test]
#[serial]
fn a_hooks_review_does_not_replace_an_open_dialog() {
    let answer = StartAnswer::NeedsTrust {
        mcp_summaries: vec![],
        commands: vec!["on create: make setup".into()],
        fingerprint: serde_json::json!({ "project_path": "/repo" }),
    };
    let (mut env, requests) = expanded_env_answering(2, answer);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    env.view.confirm_dialog = Some(crate::tui::dialogs::ConfirmDialog::new(
        "Prompt not delivered",
        "",
        "other",
    ));
    poll_until(&mut env, |env| pane_error(env).is_some());
    assert_eq!(env.view.confirm_dialog.as_ref().unwrap().action(), "other");
    assert!(pane_error(&env).unwrap().contains("hooks need review"));
}

#[test]
#[serial]
fn the_hooks_review_lists_the_mcp_servers_the_daemon_summarised() {
    let answer = StartAnswer::NeedsTrust {
        commands: vec!["on create: make setup".into()],
        mcp_summaries: vec!["github: npx @modelcontextprotocol/server-github".into()],
        fingerprint: serde_json::json!({ "project_path": "/repo" }),
    };
    let (mut env, requests) = expanded_env_answering(2, answer);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| env.view.confirm_dialog.is_some());
    let text = render_home_to_string(&mut env.view, 140, 40);
    assert!(text.contains("MCP server: github"), "{text}");
}

#[test]
#[serial]
fn a_changed_trust_asks_the_daemon_for_a_fresh_review_without_approval() {
    let (mut env, requests) = expanded_env_answering(2, StartAnswer::TrustChanged);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    let deadline = Instant::now() + Duration::from_secs(5);
    let second = loop {
        env.view.apply_suggestions_results();
        if let Ok(request) = requests.try_recv() {
            break request;
        }
        assert!(Instant::now() < deadline, "no second start");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(second, "start gh/i0");
}

#[test]
#[serial]
fn a_failed_start_in_the_pane_shows_its_whole_reason() {
    let reason = format!("Docker isn't running{}. Start it.", ", really".repeat(20));
    let (mut env, requests) = expanded_env_answering(2, StartAnswer::Failed(reason));
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| env.view.suggestions_feed.failed.is_some());
    let text: String = render_home_to_string(&mut env.view, 100, 40)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("really. Start it."),
        "the end of the reason: {text}"
    );
}

#[test]
#[serial]
fn cancelling_the_hooks_review_in_the_pane_says_nothing_started() {
    let answer = StartAnswer::NeedsTrust {
        mcp_summaries: vec![],
        commands: vec!["on create: make setup".into()],
        fingerprint: serde_json::json!({ "project_path": "/repo" }),
    };
    let (mut env, requests) = expanded_env_answering(2, answer);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(next_request(&requests), "start gh/i0");
    poll_until(&mut env, |env| env.view.confirm_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);
    env.view.apply_suggestions_results();

    assert!(!env.view.suggestions_feed.has_held_trust());
    let text = render_home_to_string(&mut env.view, 120, 40);
    assert!(!text.contains("Starting…"), "{text}");
    assert!(text.contains("Not started"), "{text}");
}

#[test]
#[serial]
fn a_profile_switch_closes_the_hooks_review_and_nothing_is_approved() {
    let answer = StartAnswer::NeedsTrust {
        mcp_summaries: vec![],
        commands: vec!["on create: make setup".into()],
        fingerprint: serde_json::json!({ "project_path": "/repo" }),
    };
    let (mut env, requests) = expanded_env_answering(2, answer);
    env.view.active_profile = Some("A".into());
    env.view.apply_suggestions_results();
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Enter), None);
    });
    poll_until(&mut env, |env| env.view.confirm_dialog.is_some());
    env.view.active_profile = Some("B".into());
    env.view.apply_suggestions_results();
    assert!(env.view.confirm_dialog.is_none(), "the review is gone");
    env.view.handle_key(key(KeyCode::Char('y')), None);
    let sent: Vec<String> = requests.try_iter().collect();
    assert!(
        sent.iter().all(|r| !r.contains("project_path")),
        "no approval was sent: {sent:?}"
    );
}

#[test]
#[serial]
fn enter_on_an_unstarted_suggestion_is_refused_while_mutations_are_unavailable() {
    let (mut env, requests) = expanded_env(2);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(pane_error(&env).unwrap().contains("Disconnected"));
    assert!(requests.try_recv().is_err(), "no start was sent");
}

#[test]
#[serial]
fn z_in_the_pane_dismisses_then_restores_within_the_undo_window() {
    let mut env = create_test_env_with_sessions(1);
    let (sink, requests) = mpsc::channel();
    // The worker answers every request with i0 dismissed, as the daemon would after a dismiss.
    env.view.suggestions_feed = SuggestionsFeed::recording_for_test(snapshot(2, &[0]), sink);
    env.view
        .suggestions_feed
        .set_snapshot_for_test(snapshot(2, &[]));
    env.view.rebuild_flat_items();
    select_suggested_row(&mut env);
    env.view.handle_key(key(KeyCode::Enter), None);

    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Char('z')), None);
    });
    assert_eq!(next_request(&requests), "dismiss gh/i0 true");
    let key_i0 = ("gh".to_string(), "i0".to_string());
    poll_until(&mut env, |env| env.view.suggestions_feed.is_recent(&key_i0));
    assert_eq!(
        env.view.suggestions_view.as_ref().unwrap().selected_key(),
        Some(key_i0),
        "the dismissed item stays selected for the undo window"
    );

    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Char('z')), None);
    });
    assert_eq!(next_request(&requests), "dismiss gh/i0 false");
}

fn ctrl_k() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)
}

/// Runs `body` with `AOE_OPEN_URL_TO` pointing at a fresh file and returns the
/// URLs recorded there.
pub(super) fn recorded_opens(body: impl FnOnce()) -> Vec<String> {
    let file = tempfile::NamedTempFile::new().unwrap();
    {
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_OPEN_URL_TO", file.path())]);
        body();
    }
    std::fs::read_to_string(file.path())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
#[serial]
fn open_in_source_is_offered_for_an_http_source_only() {
    let (mut env, _requests) = expanded_env(1);
    let key = ("gh".to_string(), "i0".to_string());
    let command = env.view.open_source_command(&key).expect("an entry");
    assert_eq!(command.title, "Open in GitHub");
    assert!(matches!(
        command.payload,
        crate::tui::dialogs::PaletteAction::OpenLink(ref url) if url == "https://example.test"
    ));

    let mut hostile = snapshot(1, &[]);
    hostile["items"][0]["source_url"] = "javascript:alert(1)".into();
    env.view.suggestions_feed.set_snapshot_for_test(hostile);
    assert!(env.view.open_source_command(&key).is_none());
}

#[test]
#[serial]
fn open_in_source_is_offered_for_a_session_started_from_a_suggestion() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instances().next().expect("fixture row").id.clone();
    env.view.selected_session = Some(id.clone());
    env.view
        .suggestions_feed
        .set_snapshot_for_test(snapshot(1, &[]));
    env.view.mutate_instance(&id, |inst| {
        inst.suggestion = Some(crate::session::SuggestionOrigin {
            provider_id: "gh".into(),
            id: "i0".into(),
            profile: None,
            source_url: Some("https://example.test/record".into()),
        });
    });
    let commands = env.view.selected_session_source_commands();
    let command = commands.first().expect("an entry");
    assert_eq!(command.title, "Open session0 in GitHub");
    assert!(matches!(
        command.payload,
        crate::tui::dialogs::PaletteAction::OpenLink(ref url)
            if url == "https://example.test/record"
    ));
    let opened = recorded_opens(|| {
        env.view.context_menu = Some(
            crate::tui::dialogs::ContextMenuDialog::for_session(
                (0, 0),
                false,
                None,
                None,
                false,
                None,
            )
            .with_source_links([(
                "Open in GitHub".to_string(),
                "https://example.test/record".to_string(),
                None,
            )]),
        );
        env.view
            .dispatch_context_menu_action(crate::tui::dialogs::ContextMenuAction::OpenSource(0));
    });
    assert_eq!(opened, ["https://example.test/record"]);

    env.view.mutate_instance(&id, |inst| {
        inst.suggestion.as_mut().expect("origin").source_url = Some("javascript:alert(1)".into());
    });
    assert!(env.view.selected_session_source_commands().is_empty());
}

#[test]
#[serial]
fn open_in_source_is_offered_for_plugin_row_status_links() {
    let loaded = |id: &str, name: &str| {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(&format!(
            "id = \"{id}\"\nname = \"{name}\"\nversion = \"1.0.0\"\napi_version = 1\ncapabilities = [\"browser_open\"]\n"
        ))
        .unwrap();
        crate::plugin::registry::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }
    };
    let mut no_open = loaded("no-open", "No Open");
    no_open.manifest.capabilities.clear();
    let _registry = crate::plugin::install_test_registry(vec![
        loaded("gh", "GitHub"),
        loaded("linear", "Linear"),
        no_open,
    ]);
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instances().next().expect("fixture row").id.clone();
    env.view.selected_session = Some(id.clone());
    env.view
        .suggestions_feed
        .set_snapshot_for_test(snapshot(1, &[]));
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [
            {"plugin_id":"no-open","plugin_name":"No Open","links_openable":false,"slot":"row-badge","id":"secret","session_id": id,
             "payload":{"text":"x","href":"https://example.test/pr/42"}},
            {"plugin_id":"gh","plugin_name":"GitHub","links_openable":true,"slot":"row-badge","id":"pr","session_id": id,
             "payload":{"items":[{"text":"⇄","href":"https://example.test/pr/42","tooltip":"PR #42"}]}},
            {"plugin_id":"linear","plugin_name":"Linear","links_openable":true,"slot":"row-column","id":"issue","session_id": id,
             "payload":{"text":"In Progress","href":"https://example.test/issue/7","tooltip":"ENG-7"}},
            {"plugin_id":"no-open","plugin_name":"No Open","links_openable":false,"slot":"row-badge","id":"secret-2","session_id": id,
             "payload":{"text":"x","href":"https://example.test/no-open"}}
        ],
        "notifications": []
    }))
    .unwrap();

    let commands = env.view.selected_session_source_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].title, "Open PR #42 in GitHub");
    assert!(matches!(
        commands[0].payload,
        crate::tui::dialogs::PaletteAction::OpenPluginLink { ref plugin_id, ref url }
            if plugin_id == "gh" && url == "https://example.test/pr/42"
    ));
    assert_eq!(commands[1].title, "Open ENG-7 in Linear");
    assert!(matches!(
        commands[1].payload,
        crate::tui::dialogs::PaletteAction::OpenPluginLink { ref plugin_id, ref url }
            if plugin_id == "linear" && url == "https://example.test/issue/7"
    ));

    let opened = recorded_opens(|| {
        env.view.context_menu = Some(
            crate::tui::dialogs::ContextMenuDialog::for_session(
                (0, 0),
                false,
                None,
                None,
                false,
                None,
            )
            .with_source_links([
                (
                    "Open PR #42 in GitHub".to_string(),
                    "https://example.test/pr/42".to_string(),
                    Some("gh".to_string()),
                ),
                (
                    "Open ENG-7 in Linear".to_string(),
                    "https://example.test/issue/7".to_string(),
                    Some("linear".to_string()),
                ),
            ]),
        );
        env.view
            .dispatch_context_menu_action(crate::tui::dialogs::ContextMenuAction::OpenSource(1));
    });
    assert_eq!(opened, ["https://example.test/issue/7"]);

    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [],
        "notifications": []
    }))
    .unwrap();
    let opened = recorded_opens(|| {
        env.view.context_menu = Some(
            crate::tui::dialogs::ContextMenuDialog::for_session(
                (0, 0),
                false,
                None,
                None,
                false,
                None,
            )
            .with_source_links([(
                "Open ENG-7 in Linear".to_string(),
                "https://example.test/issue/7".to_string(),
                Some("linear".to_string()),
            )]),
        );
        env.view
            .dispatch_context_menu_action(crate::tui::dialogs::ContextMenuAction::OpenSource(0));
    });
    assert!(
        opened.is_empty(),
        "a removed plugin publication must not open"
    );
}

#[test]
#[serial]
fn the_full_view_palette_opens_the_selected_source_and_esc_returns_to_the_view() {
    let (mut env, _requests) = expanded_env(2);
    env.view.focus_suggestions();

    env.view.handle_key(ctrl_k(), None);
    assert!(env.view.command_palette.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.command_palette.is_none());
    assert!(env.view.suggestions_view.is_some());

    let opened = recorded_opens(|| {
        env.view.handle_key(ctrl_k(), None);
        env.view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(opened, ["https://example.test"]);
    assert!(env.view.suggestions_view.is_some());
}

#[test]
#[serial]
fn clicking_the_suggested_row_leaves_live_send() {
    use crate::tui::home::live_send::{LiveSendState, LiveSendTarget};
    let (mut env, _requests) = expanded_env(1);
    env.view.list_inner_area = ratatui::layout::Rect::new(1, 1, 28, 5);
    env.view.shelf_inner_area = ratatui::layout::Rect::new(1, 7, 28, 5);
    let (click_row, idx) = (1..12)
        .find_map(|r| {
            let idx = env.view.resolve_row_to_index(5, r)?;
            matches!(env.view.flat_items[idx], Item::Suggested { .. }).then_some((r, idx))
        })
        .expect("the Suggested row on screen");
    env.view.live_send = Some(LiveSendState {
        session_id: Some("live".to_string()),
        title: "live".to_string(),
        tmux_name: "aoe_test_suggestion_click".to_string(),
        target: LiveSendTarget::Agent,
        exit_chords: Vec::new(),
        leader: None,
    });

    env.view.handle_click(5, click_row);
    assert_eq!(env.view.cursor, idx);
    assert!(env.view.live_send.is_none());
}

#[test]
#[serial]
fn the_row_shows_without_any_session() {
    let mut env = create_test_env_with_sessions(0);
    env.view
        .suggestions_feed
        .set_snapshot_for_test(snapshot(1, &[]));
    env.view.rebuild_flat_items();
    let theme = crate::tui::styles::Theme::default();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| env.view.render(f, f.area(), &theme, None))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("Suggested"), "{text}");
    assert!(!text.contains("No sessions yet"));
}

/// A selected endpoint with causally held HTTP replies. Home dispatches its real worker and
/// shared DaemonClient; tests never manufacture a pending operation or remove its queue.
pub(in crate::tui) struct LeftContainerDaemon {
    pub(in crate::tui) client: crate::daemon::DaemonClient,
    requests: tokio::sync::mpsc::UnboundedReceiver<HeldLeftContainerAck>,
    pub(in crate::tui) counts: Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    pub(in crate::tui) fail_reads: Arc<std::sync::atomic::AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

#[derive(Debug)]
pub(in crate::tui) struct HeldLeftContainerAck {
    pub(in crate::tui) id: String,
    pub(in crate::tui) count: u64,
    reply: tokio::sync::oneshot::Sender<(StatusCode, serde_json::Value)>,
}

impl HeldLeftContainerAck {
    pub(in crate::tui) fn saved(self, count: u64) {
        self.reply
            .send((StatusCode::OK, serde_json::json!({"count": count})))
            .unwrap();
    }

    fn refused(self, status: StatusCode) {
        self.reply
            .send((status, serde_json::json!({"error": "refused"})))
            .unwrap();
    }
}

impl Drop for LeftContainerDaemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl LeftContainerDaemon {
    pub(in crate::tui) async fn start() -> Self {
        use axum::{
            extract::{Path, Query},
            routing::{get, post},
            Json, Router,
        };
        use std::collections::HashMap;
        let counts = Arc::new(std::sync::Mutex::new(HashMap::<String, u64>::new()));
        let fail_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, requests) = tokio::sync::mpsc::unbounded_channel();
        let read_counts = counts.clone();
        let write_counts = counts.clone();
        let failures = fail_reads.clone();
        let app = Router::new()
            .route(
                "/api/app-state/left-container-acknowledgements",
                get(move |Query(query): Query<HashMap<String, String>>| {
                    let counts = read_counts.clone();
                    let failures = failures.clone();
                    async move {
                        assert_eq!(query.get("surface").map(String::as_str), Some("tui"));
                        if failures.swap(0, std::sync::atomic::Ordering::SeqCst) > 0 {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(serde_json::json!({"error": "read failed"})),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(serde_json::to_value(&*counts.lock().unwrap()).unwrap()),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/sessions/{id}/left-container-acknowledgement",
                post(
                    move |Path(id): Path<String>, Json(body): Json<serde_json::Value>| {
                        let tx = tx.clone();
                        let counts = write_counts.clone();
                        async move {
                            assert_eq!(body["surface"], "tui");
                            let count = body["count"].as_u64().unwrap();
                            let (reply, result) = tokio::sync::oneshot::channel();
                            tx.send(HeldLeftContainerAck {
                                id: id.clone(),
                                count,
                                reply,
                            })
                            .unwrap();
                            let response = result.await.unwrap();
                            if response.0 == StatusCode::OK {
                                counts
                                    .lock()
                                    .unwrap()
                                    .insert(id, response.1["count"].as_u64().unwrap());
                            }
                            (response.0, Json(response.1))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::daemon::DaemonClient::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            client,
            requests,
            counts,
            fail_reads,
            server,
        }
    }

    pub(in crate::tui) fn announce(view: &mut HomeView, id: &str, count: u64, warning: &str) {
        let mut row = crate::server::api::sessions::session_response_from_instance(
            view.get_instance(id).unwrap(),
        );
        row.left_container_count = count;
        row.left_container = Some(warning.into());
        view.announce_left_container(&row);
    }

    pub(in crate::tui) fn connect(&self, view: &mut HomeView) {
        view.session_feed.connect_for_test(self.client.clone());
        view.apply_session_feed_before_input();
        Self::wait_seed(view);
        view.apply_session_feed_before_input();
        assert!(view.left_containers_seeded);
    }

    pub(in crate::tui) async fn next_ack(&mut self) -> HeldLeftContainerAck {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }

    pub(in crate::tui) fn no_more_writes(&mut self, view: &HomeView) {
        assert!(view.pending_left_container_ack.is_none());
        assert!(self.requests.try_recv().is_err());
    }

    /// Await the actual worker response, then put that exact response back for the production
    /// nonblocking drain. This is a completion barrier, not a fabricated success or queue edit.
    pub(in crate::tui) fn wait_seed(view: &mut HomeView) {
        ready_receiver(
            view.pending_left_container_seed
                .as_mut()
                .expect("seed was dispatched"),
        );
    }

    pub(in crate::tui) fn wait_ack(view: &mut HomeView) {
        ready_receiver(
            &mut view
                .pending_left_container_ack
                .as_mut()
                .expect("ack was dispatched")
                .result,
        );
    }
}

fn ready_receiver<T: Send>(receiver: &mut mpsc::Receiver<T>) {
    let actual = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("actual worker completion");
    let (tx, rx) = mpsc::channel();
    tx.send(actual).ok().unwrap();
    *receiver = rx;
}

fn draw_left_container(view: &mut HomeView) -> String {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
    let mut presented = None;
    terminal
        .draw(|frame| {
            presented = view.promote_left_container(frame.area());
            view.render(
                frame,
                frame.area(),
                &crate::tui::styles::Theme::default(),
                None,
            );
        })
        .unwrap();
    if let Some((id, count)) = presented {
        view.acknowledge_presented_left_container(id, count);
    }
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn left_container_daemon_seed_and_held_responses_preserve_occurrences_and_corrected_text() {
    let mut env = create_test_env_with_sessions(1);
    let instance = env.view.instances().next().unwrap().clone();
    let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
    row.left_container = Some("left at A".into());
    row.left_container_count = 1;
    crate::session::config::update_app_state(|state| {
        state.left_containers_shown.insert(row.id.clone(), 99);
    })
    .unwrap();
    let mut daemon = LeftContainerDaemon::start().await;
    daemon.counts.lock().unwrap().insert(row.id.clone(), 1);
    env.view.announce_left_container(&row);
    env.view.apply_session_feed();
    assert!(
        env.view.pending_left_container_seed.is_none(),
        "no discovery before a successful feed connection"
    );
    daemon.no_more_writes(&env.view);
    daemon.connect(&mut env.view);
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    daemon.no_more_writes(&env.view);

    row.left_container_count = 2;
    env.view.announce_left_container(&row);
    env.view.apply_session_feed();
    row.left_container = Some("verified parked name A".into());
    env.view.announce_left_container(&row);
    let text = draw_left_container(&mut env.view);
    assert!(text.contains("verified parked name A"), "{text}");
    let held = daemon.next_ack().await;
    assert_eq!((&held.id, held.count), (&row.id, 2));
    row.left_container_count = 3;
    row.left_container = Some("a different occurrence at B".into());
    env.view.announce_left_container(&row);
    assert!(!draw_left_container(&mut env.view).contains("at B"));
    held.saved(2);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.apply_session_feed();
    env.view.info_dialog = None;
    assert!(draw_left_container(&mut env.view).contains("at B"));
    let held = daemon.next_ack().await;
    assert_eq!(held.count, 3);
    // Another TUI already acknowledged the next occurrence: the response raises our floor.
    row.left_container_count = 4;
    env.view.announce_left_container(&row);
    held.saved(4);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.apply_session_feed();
    env.view.info_dialog = None;
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    assert_eq!(env.view.left_containers[&row.id], 4);
    daemon.no_more_writes(&env.view);
    assert_eq!(
        crate::session::config::load_config()
            .unwrap()
            .unwrap()
            .app_state
            .left_containers_shown[&row.id],
        99
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn left_container_failed_seed_retries_only_read_and_failed_write_is_process_local() {
    let mut env = create_test_env_with_sessions(1);
    let instance = env.view.instances().next().unwrap().clone();
    let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
    row.left_container = Some("recover files at A".into());
    row.left_container_count = 2;
    let mut daemon = LeftContainerDaemon::start().await;
    daemon
        .fail_reads
        .store(1, std::sync::atomic::Ordering::SeqCst);
    env.view
        .session_feed
        .connect_for_test(daemon.client.clone());
    env.view.announce_left_container(&row);
    env.view.apply_session_feed();
    LeftContainerDaemon::wait_seed(&mut env.view);
    env.view.apply_session_feed();
    assert!(!env.view.left_containers_seeded);
    assert!(
        env.view.pending_left_container_seed.is_none(),
        "read backoff is bounded, not a busy loop"
    );
    daemon.no_more_writes(&env.view);
    env.view.left_container_seed_retry_at = Some(Instant::now());
    env.view.apply_session_feed_before_input();
    LeftContainerDaemon::wait_seed(&mut env.view);
    env.view.apply_session_feed();
    assert!(draw_left_container(&mut env.view).contains("recover files at A"));
    let held = daemon.next_ack().await;
    assert_eq!(held.count, 2);
    held.refused(StatusCode::INTERNAL_SERVER_ERROR);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.apply_session_feed();
    assert!(env
        .view
        .info_dialog
        .as_ref()
        .unwrap()
        .message()
        .contains("recover files at A"));
    assert!(!env.view.left_containers.contains_key(&row.id));
    assert_eq!(env.view.left_containers_presented[&row.id], 2);
    env.view.info_dialog = None;
    env.view.announce_left_container(&row);
    env.view.apply_session_feed();
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    daemon.no_more_writes(&env.view);
    row.left_container_count = 3;
    env.view.announce_left_container(&row);
    assert!(draw_left_container(&mut env.view).contains("recover files at A"));
    daemon.next_ack().await.refused(StatusCode::NOT_FOUND);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.apply_session_feed();
    assert!(!env.view.left_containers.contains_key(&row.id));
    env.view.info_dialog = None;
    env.view.announce_left_container(&row);
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    daemon.no_more_writes(&env.view);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn left_container_hidden_profile_waits_and_visible_profile_can_present_first() {
    let mut env = create_test_env_with_sessions(1);
    let visible = env.view.instances().next().unwrap().clone();
    let mut hidden = Instance::new("Other profile", "/tmp/other");
    hidden.source_profile = "other".into();
    seed_profile("other", std::slice::from_ref(&hidden));
    let warning_row = |instance: &Instance, warning: &str| {
        let mut row = crate::server::api::sessions::session_response_from_instance(instance);
        row.left_container_count = 1;
        row.left_container = Some(warning.into());
        row
    };
    let snapshot = fixture_snapshot(
        vec![
            warning_row(&hidden, "hidden profile guest"),
            warning_row(&visible, "visible profile guest"),
        ],
        "test",
        "test",
        1,
    );
    let mut daemon = LeftContainerDaemon::start().await;
    daemon.connect(&mut env.view);
    env.view
        .session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            Arc::new(snapshot),
        ));
    env.view.apply_session_feed();
    let text = draw_left_container(&mut env.view);
    assert!(text.contains("visible profile guest"), "{text}");
    assert!(!text.contains("hidden profile guest"), "{text}");
    let held = daemon.next_ack().await;
    assert_eq!(held.id, visible.id);
    held.saved(1);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.reconnect_left_container_acknowledgements();
    daemon.connect(&mut env.view);
    env.view.info_dialog = None;
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    daemon.no_more_writes(&env.view);
    env.view.switch_profile(Some("other".into())).unwrap();
    assert!(draw_left_container(&mut env.view).contains("hidden profile guest"));
    let held = daemon.next_ack().await;
    assert_eq!(held.id, hidden.id);
    held.saved(1);
    LeftContainerDaemon::wait_ack(&mut env.view);
    env.view.apply_session_feed();
    daemon.no_more_writes(&env.view);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn left_container_snapshot_discards_purged_queued_notice() {
    let mut env = create_test_env_with_sessions(1);
    let instance = env.view.instances().next().unwrap().clone();
    let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
    row.left_container = Some("recover files at A".into());
    row.left_container_count = 1;
    let mut daemon = LeftContainerDaemon::start().await;
    daemon.connect(&mut env.view);
    env.view.announce_left_container(&row);
    env.view.apply_session_feed();
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, groups| {
            rows.clear();
            groups.clear();
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    assert!(!draw_left_container(&mut env.view).contains("Sandbox Container Left Behind"));
    assert!(env.view.left_container_queue.is_empty());
    assert!(env.view.left_containers.is_empty());
    daemon.no_more_writes(&env.view);
}

#[test]
#[serial]
fn an_undelivered_first_prompt_is_announced_once_per_failure() {
    let mut env = create_test_env_with_sessions(1);
    let instance = env.view.instances().next().unwrap().clone();
    let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
    row.initial_prompt_error = Some("the agent was not ready".into());
    let announce = |env: &mut TestEnv, row: &crate::daemon::SessionResponse| {
        env.view.announce_prompt_failure(row);
        env.view.promote_prompt_failure();
    };

    // As on launch, before the first snapshot is applied.
    env.view.prompt_failures_seeded = false;
    announce(&mut env, &row);
    assert!(
        env.view.info_dialog.is_none(),
        "a failure the first snapshot already carries is not announced"
    );
    env.view.prompt_failures_seeded = true;
    announce(&mut env, &row);
    assert!(env.view.info_dialog.is_none(), "nor on later snapshots");

    row.initial_prompt_error = None;
    announce(&mut env, &row);
    row.initial_prompt_error = Some("the agent was not ready".into());
    // The pre-input path only queues it, so a key cannot close it unseen.
    env.view.announce_prompt_failure(&row);
    assert!(env.view.info_dialog.is_none());
    // Another dialog holds it back until it closes.
    env.view.confirm_dialog = Some(crate::tui::dialogs::ConfirmDialog::new(
        "Other", "", "other",
    ));
    assert!(!env.view.promote_prompt_failure());
    env.view.confirm_dialog = None;
    assert!(env.view.promote_prompt_failure());
    assert!(env.view.info_dialog.is_some(), "a new failure is announced");
    env.view.info_dialog = None;
    announce(&mut env, &row);
    assert!(
        env.view.info_dialog.is_none(),
        "the same failure is not repeated"
    );

    // With a retained prompt, the clipboard is written only by the Copy button.
    env.view
        .instances
        .get_mut(&row.id)
        .unwrap()
        .pending_initial_turn =
        Some(serde_json::from_value(serde_json::json!({ "text": "fix the bug" })).unwrap());
    row.initial_prompt_error = None;
    announce(&mut env, &row);
    row.initial_prompt_error = Some("the agent was not ready".into());
    announce(&mut env, &row);
    let dialog = env.view.confirm_dialog.as_ref().expect("Copy is offered");
    assert_eq!(dialog.action(), "copy_undelivered_prompt");
    assert_eq!(env.view.undelivered_prompt.as_deref(), Some("fix the bug"));

    // A suggestion's Session holds no turn locally, so its link's prompt is offered.
    env.view.confirm_dialog = None;
    env.view
        .instances
        .get_mut(&row.id)
        .unwrap()
        .pending_initial_turn = None;
    let mut linked = snapshot(1, &[]);
    linked["items"][0]["started_session"] = serde_json::json!({
        "id": row.id, "status": "Idle", "started_via": "start",
        "initial_prompt": "review the pull request"
    });
    env.view.suggestions_feed.set_snapshot_for_test(linked);
    row.initial_prompt_error = None;
    announce(&mut env, &row);
    row.initial_prompt_error = Some("the agent was not ready".into());
    announce(&mut env, &row);
    let dialog = env.view.confirm_dialog.as_ref().expect("Copy is offered");
    assert_eq!(dialog.action(), "copy_undelivered_prompt");
    assert_eq!(
        env.view.undelivered_prompt.as_deref(),
        Some("review the pull request")
    );
}

/// Home with the pane focused on a one-click started item whose Session is
/// blocked on folder trust; the suggestions worker records its requests.
fn blocked_on_folder_trust() -> (TestEnv, String, mpsc::Receiver<String>) {
    use crate::tui::session_feed::SessionFeedResult;
    let mut env = create_test_env_with_sessions(1);
    let instance = env.view.instances().next().unwrap().clone();
    let mut row = crate::server::api::sessions::session_response_from_instance(&instance);
    row.initial_prompt_error = Some("Claude Code is asking whether to trust this folder.".into());
    row.initial_prompt_error_code = Some("agent_folder_not_trusted".into());
    let rows = fixture_snapshot(vec![row], "test", "test", 5);
    env.view
        .session_feed
        .publish_for_test(SessionFeedResult::Snapshot(Arc::new(rows)));
    env.view.apply_session_feed();
    env.view.info_dialog = None;
    let mut snap = snapshot(1, &[]);
    snap["items"][0]["started_session"] =
        serde_json::json!({ "id": instance.id, "status": "Idle", "started_via": "start" });
    let (sink, requests) = mpsc::channel();
    env.view.suggestions_feed = SuggestionsFeed::recording_for_test(snap.clone(), sink);
    env.view.suggestions_feed.set_snapshot_for_test(snap);
    env.view.apply_suggestions_results();
    env.view.focus_suggestions();
    (env, instance.id, requests)
}

fn trashed_at(epoch: &str) -> crate::tui::session_feed::SessionCommandOutcome {
    crate::tui::session_feed::SessionCommandOutcome::Trashed(crate::daemon::MutationReceipt {
        cursor: crate::daemon::RuntimeCursor {
            epoch: epoch.into(),
            revision: 6,
        },
        outcome: crate::daemon::TrashOutcome {
            relocation: crate::daemon::TrashRelocationOutcome::Skipped { reason: None },
        },
    })
}

/// Publishes the applied rows again at `revision`, confirming receipts up to it.
fn publish_revision(env: &mut TestEnv, revision: u64) {
    let mut rows = (*env.view.session_feed.applied_snapshot().unwrap()).clone();
    rows.cursor.revision = revision;
    env.view
        .session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            Arc::new(rows),
        ));
}

fn apply_feed_until(env: &mut TestEnv, done: impl Fn(&TestEnv) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(env) {
        env.view.apply_session_feed();
        assert!(Instant::now() < deadline, "condition not reached in time");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[serial]
fn a_prompt_blocked_on_folder_trust_turns_on_pre_trust_then_tries_again() {
    let (mut env, id, requests) = blocked_on_folder_trust();
    let text = render_home_to_string(&mut env.view, 120, 40);
    assert!(text.contains("t turn on pre-trust"), "{text}");
    let mut commands = env.view.session_feed.request_driver_for_test();
    env.view.handle_key(key(KeyCode::Char('t')), None);
    let text = render_home_to_string(&mut env.view, 120, 40);
    assert!(text.contains("Turn on pre-trust"), "{text}");
    env.view.handle_key(key(KeyCode::Char('y')), None);
    poll_until(&mut env, |env| {
        env.view
            .suggestions_view
            .as_ref()
            .is_some_and(|view| view.pretrusted)
    });
    assert!(requests.try_iter().any(|r| r == "pre-trust"));
    env.view.handle_key(key(KeyCode::Enter), None);
    let (trashed, _) = commands(Ok(trashed_at("test"))).expect("Trash was sent");
    assert_eq!(trashed, id);
    publish_revision(&mut env, 6);
    apply_feed_until(&mut env, |env| env.view.start_after_trash.is_none());
    // The start may queue behind a reload, which a poll sends on.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !requests.try_iter().any(|r| r == "start gh/i0") {
        env.view.apply_suggestions_results();
        assert!(Instant::now() < deadline, "the retry never started");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A pre-trust confirmation acts only on the daemon and profile it was opened for.
#[test]
#[serial]
fn pre_trust_is_refused_when_the_list_changes_under_its_confirmation() {
    let (mut env, _id, requests) = blocked_on_folder_trust();
    let _commands = env.view.session_feed.request_driver_for_test();
    env.view.handle_key(key(KeyCode::Char('t')), None);
    assert!(env.view.confirm_dialog.is_some());
    let mut other = snapshot(1, &[]);
    other["profile"] = "other".into();
    env.view.suggestions_feed.set_snapshot_for_test(other);
    env.view.handle_key(key(KeyCode::Char('y')), None);
    env.view.suggestions_feed.reload();
    assert_eq!(
        next_request(&requests),
        "load",
        "no pre-trust was sent first"
    );
    let error = env.view.suggestions_view.as_ref().unwrap().error.clone();
    assert!(error.is_some_and(|e| e.contains("list changed")));
}

/// While one retry waits for its Trash, a second is refused before its Trash.
#[test]
#[serial]
fn a_second_try_again_is_refused_while_one_is_in_flight() {
    let (mut env, _id, _requests) = blocked_on_folder_trust();
    env.view.suggestions_view.as_mut().unwrap().pretrusted = true;
    let mut commands = env.view.session_feed.request_driver_for_test();
    let pending = crate::tui::home::RetryAfterTrash {
        session_id: "other".into(),
        key: ("gh".into(), "other".into()),
        epoch: "test".into(),
        origin: None,
    };
    env.view.start_after_trash = Some(pending);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        commands(Ok(trashed_at("test"))).is_none(),
        "no second Trash"
    );
    let retry = env.view.start_after_trash.as_ref().unwrap();
    assert_eq!(retry.session_id, "other", "the first retry is kept");
    let error = env.view.suggestions_view.as_ref().unwrap().error.clone();
    assert!(error.is_some_and(|e| e.contains("still moving to Trash")));
}

#[test]
#[serial]
fn a_failed_try_again_trash_disarms_so_a_later_trash_starts_nothing() {
    let (mut env, id, requests) = blocked_on_folder_trust();
    env.view.suggestions_view.as_mut().unwrap().pretrusted = true;
    let mut commands = env.view.session_feed.request_driver_for_test();
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(commands(Err("refused".into())).is_some(), "Trash was sent");
    apply_feed_until(&mut env, |env| env.view.start_after_trash.is_none());
    let shown = env.view.suggestions_view.as_ref().unwrap();
    assert!(
        shown
            .error
            .as_deref()
            .is_some_and(|e| e.contains("nothing started")),
        "{:?}",
        shown.error
    );

    env.view.info_dialog = None;
    assert!(env.view.trash_session_by_id(&id));
    assert!(commands(Ok(trashed_at("test"))).is_some());
    publish_revision(&mut env, 6);
    apply_feed_until(&mut env, |env| env.view.session_feed.can_submit(&id));
    env.view.apply_suggestions_results();
    let sent: Vec<String> = requests.try_iter().collect();
    assert!(sent.iter().all(|r| !r.starts_with("start")), "{sent:?}");
}

#[test]
#[serial]
fn marked_suggestions_start_in_one_daemon_call_and_say_how_many_started() {
    let (mut env, requests) = expanded_env(3);
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Char(' ')), None);
        view.handle_key(key(KeyCode::Char('j')), None);
        view.handle_key(key(KeyCode::Char(' ')), None);
        assert_eq!(
            view.suggestions_view.as_ref().unwrap().notice.as_deref(),
            Some("2 marked. Enter starts them.")
        );
        view.handle_key(key(KeyCode::Enter), None);
    });
    poll_until(&mut env, |env| {
        pane_notice(env).is_some_and(|text| text == "Started 2.")
    });
    let starts: Vec<String> = requests
        .try_iter()
        .filter(|r| r.starts_with("start"))
        .collect();
    assert_eq!(
        starts,
        ["start-batch gh/i0 gh/i1"],
        "one daemon call, and the unmarked one stays a suggestion"
    );
}

fn auto_start_snapshot(auto_start: serde_json::Value) -> serde_json::Value {
    let mut snap = snapshot(1, &[]);
    snap["providers"][0]["sources"] =
        serde_json::json!([{ "criterion": "assigned", "auto_start": auto_start }]);
    snap["items"][0]["criterion"] = "assigned".into();
    snap["items"][0]["start"] =
        serde_json::json!({ "agent": "claude", "view": "terminal", "yolo": true });
    snap
}

#[test]
#[serial]
fn auto_start_asks_first_says_who_wrote_the_text_and_mentions_yolo() {
    let (mut env, requests) = expanded_env(1);
    env.view
        .suggestions_feed
        .set_snapshot_for_test(auto_start_snapshot(serde_json::Value::Null));
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Char('a')), None);
    });
    let text = render_home_to_string(&mut env.view, 140, 50);
    assert!(text.contains("Turn on auto start"), "{text}");
    // The dialog wraps its text, so each phrase stays within one line.
    assert!(text.contains("Auto start launches an agent"), "{text}");
    assert!(text.contains("written"), "{text}");
    assert!(text.contains("by others (issue and PR content)"), "{text}");
    assert!(text.contains("no human"), "{text}");
    assert!(text.contains("Right away"), "{text}");
    assert!(text.contains("YOLO mode"), "{text}");
    assert!(
        !requests.try_iter().any(|r| r.starts_with("auto-start")),
        "nothing is sent before the answer"
    );
    env.view.handle_key(key(KeyCode::Char('y')), None);
    assert_eq!(next_request(&requests), "auto-start gh/assigned true");
}

/// A trash keeps the worktree of a Session with a container, and says so without asking.
#[test]
#[serial]
fn a_trash_that_keeps_the_worktree_says_so() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instances().next().unwrap().id.clone();
    env.view.info_dialog = None;
    let mut requests = env.view.session_feed.capture_request_driver_for_test();
    assert!(env.view.trash_session_by_id(&id));
    let mut outcome = trashed_at("test");
    let crate::tui::session_feed::SessionCommandOutcome::Trashed(receipt) = &mut outcome else {
        unreachable!()
    };
    receipt.outcome.relocation = crate::daemon::TrashRelocationOutcome::Skipped {
        reason: Some("the reason".into()),
    };
    requests().expect("Trash was sent").finish(Ok(outcome));
    publish_revision(&mut env, 6);
    apply_feed_until(&mut env, |env| env.view.info_dialog.is_some());
    let text = render_home_to_string(&mut env.view, 120, 40);
    assert!(text.contains("the reason"), "{text}");
    assert!(env.view.confirm_dialog.is_none());
}

/// A change the Daemon refuses because of the Session's container asks first. Only Remove sends
/// it again, with the consent.
#[test]
#[serial]
fn a_change_blocked_by_the_container_is_sent_again_only_on_consent() {
    use crate::tui::session_feed::SessionRequest;
    for key_pressed in ['y', 'n'] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instances().next().unwrap().id.clone();
        env.view.info_dialog = None;
        let mut requests = env.view.session_feed.capture_request_driver_for_test();
        let project = crate::session::Project::new(
            "added",
            "/tmp/added",
            crate::session::ProjectScope::Global,
        );
        env.view.finish_add_project(&id, &project);
        requests()
            .expect("Attach was sent")
            .refuse_for_container("the reason");
        apply_feed_until(&mut env, |env| env.view.confirm_dialog.is_some());
        let text = render_home_to_string(&mut env.view, 120, 40);
        assert!(text.contains("the reason"), "{key_pressed}: {text}");
        assert!(requests().is_none(), "nothing is sent unasked");

        env.view.handle_key(key(KeyCode::Char(key_pressed)), None);
        match (key_pressed, requests().map(|sent| sent.request)) {
            ('n', None) => assert!(env.view.pending_container_removal.is_none()),
            ('y', Some(SessionRequest::AttachProject(body))) => {
                assert!(body.remove_container);
                assert_eq!(body.project, "/tmp/added");
            }
            _ => panic!("{key_pressed}: unexpected request"),
        }
    }
}
