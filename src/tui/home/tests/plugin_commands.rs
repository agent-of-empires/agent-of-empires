//! Plugin commands in the Home command palette.

use super::suggested_group::recorded_opens;
use super::*;
use crate::acp::client::{HttpError, PluginCommandView};
use crate::tui::plugin_ui_poller::InvokeSeam;
use crate::tui::worker::Worker;

fn command(fqid: &str, title: &str, keybind: Option<&str>) -> PluginCommandView {
    PluginCommandView {
        fqid: fqid.into(),
        plugin_id: "acme.desks".into(),
        title: title.into(),
        keybinds: keybind.map(str::to_string).into_iter().collect(),
        action: None,
    }
}

pub(super) fn open_palette_and_pick(env: &mut TestEnv, query: &str) {
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.command_palette.is_some());
    for c in query.chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
}

#[test]
#[serial]
fn the_palette_lists_actionless_plugin_commands() {
    let mut env = create_test_env_with_sessions(1);
    env.view.plugin_ui.commands.push(command(
        "plugin.acme.desks.open",
        "Open desks",
        Some("Ctrl+G"),
    ));
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for c in "open desks".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    let screen = render_home_to_string(&mut env.view, 120, 30);
    assert!(screen.contains("Open desks"), "{screen}");
    assert!(screen.contains("Ctrl+G"), "{screen}");
}

#[test]
#[serial]
fn palette_omits_a_plugin_shortcut_that_home_sends_elsewhere() {
    let mut env = create_test_env_with_sessions(1);
    env.view.plugin_ui.commands.push(command(
        "plugin.acme.desks.open",
        "Open desks",
        Some("Ctrl+K"),
    ));
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.nav", "Nav desks", Some("j")));
    // App probes the Quit key with modifiers stripped, so Ctrl+Q never runs it.
    env.view.plugin_ui.commands.push(command(
        "plugin.acme.desks.quit",
        "Quit desks",
        Some("Ctrl+Q"),
    ));
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for c in "desks".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    let screen = render_home_to_string(&mut env.view, 160, 40);
    for title in ["Open desks", "Nav desks", "Quit desks"] {
        assert!(screen.contains(title), "missing {title}: {screen}");
    }
    for line in screen.lines().filter(|l| l.contains("desks")) {
        assert!(!line.contains("Ctrl+K"), "{line}");
        assert!(!line.contains(" j "), "{line}");
        assert!(!line.contains("Ctrl+Q"), "{line}");
    }
}

#[test]
#[serial]
fn a_pick_invokes_the_command_in_the_selected_session() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    let seam = std::sync::Arc::new(InvokeSeam::new(true));
    env.view.plugin_ui.invoke_seam = Some(seam.clone());

    open_palette_and_pick(&mut env, "open desks");

    assert_eq!(
        seam.calls(),
        vec![("plugin.acme.desks.open".to_string(), selected)]
    );
    assert!(env.view.info_dialog.is_none());
    assert!(env.view.status_flash.is_none());
}

#[test]
#[serial]
fn no_selection_shows_an_info_dialog() {
    let mut env = create_test_env_with_sessions(1);
    env.view.selected_session = None;
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    let seam = std::sync::Arc::new(InvokeSeam::new(true));
    env.view.plugin_ui.invoke_seam = Some(seam.clone());

    open_palette_and_pick(&mut env, "open desks");

    assert!(seam.calls().is_empty());
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.title()),
        Some("Select a session first")
    );
}

#[test]
#[serial]
fn a_refused_invoke_shows_a_transient_status() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    let worker = Worker::seeded_for_test("aoe-plugin-command-invoke", Err(HttpError::Transport));
    env.view.plugin_ui.pending_invoke = Some(worker);

    assert!(matches!(
        env.view
            .plugin_ui
            .invoke_command("plugin.acme.desks.open", &selected),
        Err(HttpError::PluginJobActive)
    ));

    env.view.apply_plugin_ui_updates();

    assert_eq!(
        env.view.status_flash_text(),
        Some("Plugin command outcome unknown")
    );
}

#[test]
#[serial]
fn a_lost_unix_socket_reply_shows_unknown_outcome_not_a_failure() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    // A dropped Unix socket or TCP connection propagates as a
    // DaemonClientError wrapped in HttpError::Daemon, never as
    // HttpError::Transport; the reply outcome is unknown.
    let worker = Worker::seeded_for_test(
        "aoe-plugin-command-invoke",
        Err(HttpError::Daemon(
            crate::daemon::DaemonClientError::UnixTransport,
        )),
    );
    env.view.plugin_ui.pending_invoke = Some(worker);

    assert!(matches!(
        env.view
            .plugin_ui
            .invoke_command("plugin.acme.desks.open", &selected),
        Err(HttpError::PluginJobActive)
    ));

    env.view.apply_plugin_ui_updates();

    assert_eq!(
        env.view.status_flash_text(),
        Some("Plugin command outcome unknown")
    );
}

#[test]
#[serial]
fn a_plugin_command_refuses_when_the_selection_changes_while_the_palette_is_open() {
    let mut env = create_test_env_with_sessions(2);
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    let seam = std::sync::Arc::new(InvokeSeam::new(true));
    env.view.plugin_ui.invoke_seam = Some(seam.clone());

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.command_palette.is_some());
    for c in "open desks".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    // A feed update moves the selection to the other session while the palette stays open.
    env.view.selected_session = Some("session1".to_string());

    env.view.handle_key(key(KeyCode::Enter), None);

    assert!(seam.calls().is_empty());
    assert_eq!(
        env.view.info_dialog.as_ref().map(|dialog| dialog.title()),
        Some("Session Changed")
    );
}

#[test]
#[serial]
fn same_title_plugin_commands_show_their_fqid_in_the_title() {
    let mut env = create_test_env_with_sessions(1);
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", None));
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.other.open", "Open desks", None));

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.command_palette.is_some());
    for c in "open desks".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }

    // Both commands render, each disambiguated by its qualified id.
    let screen = render_home_to_string(&mut env.view, 160, 40);
    assert!(
        screen.contains("Open desks (plugin.acme.desks.open)"),
        "{screen}"
    );
    assert!(
        screen.contains("Open desks (plugin.acme.other.open)"),
        "{screen}"
    );
}

#[test]
#[serial]
fn a_keybind_opens_the_link_picker_and_the_chosen_link() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view.plugin_ui.dashboard_url = Some("http://127.0.0.1:8080/?token=secret".into());
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{
            "plugin_id": "acme.desks",
            "slot": "detail-badge",
            "id": "pr",
            "session_id": selected,
            "payload": { "items": [
                { "href": "https://example.com/pr/1", "text": "PR 1" },
                { "href": "/session/xyz?tab=activity", "text": "Session" }
            ]}
        }],
        "notifications": []
    }))
    .unwrap();
    env.view.plugin_ui.commands.push(PluginCommandView {
        fqid: "plugin.acme.desks.open".into(),
        plugin_id: "acme.desks".into(),
        title: "Open desks".into(),
        keybinds: vec!["Ctrl+G".into()],
        action: Some(aoe_plugin_api::ClientAction::OpenUiLink {
            slot: aoe_plugin_api::UiSlot::DetailBadge,
            id: "pr".into(),
        }),
    });

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.plugin_link_picker_dialog.is_some());

    let opened = recorded_opens(|| {
        env.view.handle_key(key(KeyCode::Down), None);
        env.view.handle_key(key(KeyCode::Enter), None);
    });
    assert!(env.view.plugin_link_picker_dialog.is_none());
    assert_eq!(
        opened,
        ["http://127.0.0.1:8080/session/xyz?token=secret&tab=activity"]
    );
}

#[test]
#[serial]
fn a_mixed_link_command_keeps_the_picker_and_blocks_paste() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{
            "plugin_id": "acme.desks",
            "slot": "detail-badge",
            "id": "pr",
            "session_id": selected,
            "payload": { "items": [
                { "href": "https://example.com/pr/1", "text": "PR 1" },
                { "href": "/session/xyz", "text": "Session" }
            ]}
        }],
        "notifications": []
    }))
    .unwrap();
    // No dashboard_url: the relative link cannot resolve, the absolute one can.
    env.view.plugin_ui.commands.push(PluginCommandView {
        fqid: "plugin.acme.desks.open".into(),
        plugin_id: "acme.desks".into(),
        title: "Open desks".into(),
        keybinds: vec!["Ctrl+G".into()],
        action: Some(aoe_plugin_api::ClientAction::OpenUiLink {
            slot: aoe_plugin_api::UiSlot::DetailBadge,
            id: "pr".into(),
        }),
    });

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.plugin_link_picker_dialog.is_some());
    env.view.handle_paste("ignored");
    assert!(env.view.send_message_dialog.is_none());
    assert!(env.view.pending_paste.is_none());
    // Terminal view would otherwise open a compose dialog for the paste.
    env.view.view_mode = ViewMode::Terminal;
    env.view.handle_paste("ignored");
    assert!(env.view.send_message_dialog.is_none());
    assert!(env.view.pending_paste.is_none());
    env.view.view_mode = ViewMode::Structured;

    // The second option has no URL; choosing it explains why and opens nothing.
    env.view.handle_key(key(KeyCode::Down), None);
    let opened = recorded_opens(|| {
        env.view.handle_key(key(KeyCode::Enter), None);
    });
    assert!(opened.is_empty());
    assert!(env
        .view
        .status_flash_text()
        .unwrap()
        .contains("Could not open the link"));

    // The absolute link opens without printing its URL in the flash.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        None,
    );
    let opened = recorded_opens(|| {
        env.view.handle_key(key(KeyCode::Enter), None);
    });
    assert_eq!(opened, ["https://example.com/pr/1"]);
    let flash = env.view.status_flash_text().unwrap_or_default();
    assert!(!flash.contains("example.com"), "{flash}");
}

#[test]
#[serial]
fn absolute_link_without_a_browser_flashes_the_url() {
    let _env = crate::session::test_support::EnvGuard::unset(&[
        "AOE_OPEN_URL_TO",
        "BROWSER",
        "DISPLAY",
        "WAYLAND_DISPLAY",
    ])
    .and_set("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22");
    let mut env = create_test_env_with_sessions(1);
    env.view
        .open_plugin_link("https://example.com/pr/1", true, "Open desks");
    let flash = env.view.status_flash_text().unwrap_or_default();
    assert!(flash.contains("https://example.com/pr/1"), "{flash}");
}

#[test]
#[serial]
fn a_long_link_label_keeps_its_tail_in_the_picker_detail() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view.plugin_ui.dashboard_url = Some("http://127.0.0.1:8080/?token=secret".into());
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{
            "plugin_id": "acme.desks",
            "slot": "detail-badge",
            "id": "pr",
            "session_id": selected,
            "payload": { "items": [
                { "href": "/pr/1001", "text": "Pull request in the acme desks review queue for this week, waiting on the second reviewer, number 1001" },
                { "href": "/pr/1002", "text": "Pull request in the acme desks review queue for this week, waiting on the second reviewer, number 1002" }
            ]}
        }],
        "notifications": []
    }))
    .unwrap();
    env.view.plugin_ui.commands.push(PluginCommandView {
        fqid: "plugin.acme.desks.open".into(),
        plugin_id: "acme.desks".into(),
        title: "Open desks".into(),
        keybinds: vec!["Ctrl+G".into()],
        action: Some(aoe_plugin_api::ClientAction::OpenUiLink {
            slot: aoe_plugin_api::UiSlot::DetailBadge,
            id: "pr".into(),
        }),
    });
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        None,
    );

    // A list row clips at the dialog edge; the wrapped detail keeps the tail
    // that tells the two links apart.
    let screen = render_home_to_string(&mut env.view, 120, 30);
    assert!(screen.contains("number 1001"), "{screen}");
    env.view.handle_key(key(KeyCode::Down), None);
    let screen = render_home_to_string(&mut env.view, 120, 30);
    assert!(screen.contains("number 1002"), "{screen}");
}

#[test]
#[serial]
fn strict_mode_keeps_a_bare_lowercase_letter_for_typing() {
    let mut env = create_test_env_with_sessions(1);
    env.view.strict_hotkeys = true;
    let seam = std::sync::Arc::new(InvokeSeam::new(true));
    env.view.plugin_ui.invoke_seam = Some(seam.clone());
    env.view
        .plugin_ui
        .commands
        .push(command("plugin.acme.desks.open", "Open desks", Some("x")));

    // `x` is not a strict binding, so the letter reaches the typing guard.
    env.view.handle_key(key(KeyCode::Char('x')), None);

    assert!(seam.calls().is_empty());
    // No live session, so the guard stashes the letter for the next compose.
    assert_eq!(env.view.pending_paste.as_deref(), Some("x"));
}

#[test]
#[serial]
fn a_keybind_opens_a_single_resolved_link() {
    let mut env = create_test_env_with_sessions(1);
    let selected = env.view.selected_session.clone().expect("session selected");
    env.view.plugin_ui.dashboard_url = Some("http://127.0.0.1:8080/?token=secret".into());
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{
            "plugin_id": "acme.desks",
            "slot": "detail-badge",
            "id": "pr",
            "session_id": selected,
            "payload": { "href": "/session/xyz?tab=activity" }
        }],
        "notifications": []
    }))
    .unwrap();
    env.view.plugin_ui.commands.push(PluginCommandView {
        fqid: "plugin.acme.desks.open".into(),
        plugin_id: "acme.desks".into(),
        title: "Open desks".into(),
        keybinds: vec!["Ctrl+G".into()],
        action: Some(aoe_plugin_api::ClientAction::OpenUiLink {
            slot: aoe_plugin_api::UiSlot::DetailBadge,
            id: "pr".into(),
        }),
    });

    let opened = recorded_opens(|| {
        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None,
        );
    });
    assert!(env.view.plugin_link_picker_dialog.is_none());
    assert_eq!(
        opened,
        ["http://127.0.0.1:8080/session/xyz?token=secret&tab=activity"]
    );
}
