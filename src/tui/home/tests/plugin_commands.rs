//! Plugin commands in the Home command palette.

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
