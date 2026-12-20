//! The rows of plugin pages with a terminal view.

use super::suggested_group::recorded_opens;
use super::*;
use crate::session::Item;

/// One session below two rows: Desks, with a count, and a plugin that needs approval.
fn env_with_rows() -> TestEnv {
    let mut env = create_test_env_with_sessions(1);
    env.view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [{ "plugin_id": "acme.desks", "slot": "page", "id": "desks",
                      "payload": { "aoe": { "count": 120 } } }],
        "notifications": [],
        "terminal_pages": [
            { "plugin_id": "acme.desks", "id": "desks", "title": "Desks", "state": "ready" },
            { "plugin_id": "acme.board", "id": "board", "title": "Board", "state": "needs_approval" }
        ]
    }))
    .unwrap();
    env
}

#[test]
#[serial]
fn rows_lead_the_list_and_leave_the_cursor_on_the_session() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone();
    assert!(session.is_some());
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.selected_session, session);
    let screen = render_home_to_string(&mut env.view, 160, 14);
    let rows: Vec<&str> = screen.lines().filter(|line| line.contains('⊞')).collect();
    assert!(
        rows[0].contains("Board") && rows[0].contains("needs approval"),
        "{screen}"
    );
    assert!(
        rows[1].contains("Desks") && rows[1].contains("99+"),
        "{screen}"
    );

    // At startup the rows can come before the first session does.
    env.view.flat_items = env.view.plugin_page_rows();
    env.view.cursor = 0;
    env.view.update_selected();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.selected_session, session);
}

#[test]
#[serial]
fn enter_opens_the_page_or_the_plugin_that_needs_approval() {
    let mut env = env_with_rows();
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view
        .set_sidebar_source(crate::tui::session_feed::SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.serve_url = Some("http://127.0.0.1:8080/?token=secret".to_owned());
    env.view.refresh_projection_presentation();
    let mut enter_on = |title: &str| {
        let is_row =
            |item: &Item| matches!(item, Item::PluginPage { page, .. } if page.title == title);
        env.view.cursor = env.view.flat_items.iter().position(is_row).unwrap();
        env.view.update_selected();
        let opened = recorded_opens(|| {
            env.view.handle_key(key(KeyCode::Enter), None);
        });
        (opened, env.view.plugin_manager_dialog.is_some())
    };
    let url = "http://127.0.0.1:8080/plugins/acme.desks/desks?token=secret";
    assert_eq!(enter_on("Desks"), (vec![url.to_owned()], false));
    assert_eq!(enter_on("Board"), (Vec::new(), true));
}

#[test]
#[serial]
fn a_click_only_selects_the_row_and_a_double_click_or_tab_opens_it() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone().unwrap();
    env.view.refresh_projection_presentation();
    env.view.live_send = Some(live_send_state(&session, "live", "aoe_test_plugin_row"));
    render_geometry(&mut env.view);
    let now = std::time::Instant::now();

    assert_eq!(env.view.handle_click_at(now, 5, 1), None);
    assert!(env.view.plugin_page_at_cursor().is_some());
    assert!(env.view.live_send.is_none());
    assert!(env.view.plugin_manager_dialog.is_none());

    render_geometry(&mut env.view);
    assert_eq!(env.view.handle_click_at(now, 5, 1), None);
    assert!(env.view.plugin_manager_dialog.take().is_some());

    env.view.handle_key(key(KeyCode::Tab), None);
    assert!(env.view.plugin_manager_dialog.is_some());
}

#[test]
#[serial]
fn a_rows_menu_ends_live_mode_and_goes_when_the_row_does() {
    let mut env = env_with_rows();
    let session = env.view.selected_session.clone().unwrap();
    env.view.refresh_projection_presentation();
    env.view.live_send = Some(live_send_state(&session, "live", "aoe_test_live"));
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    assert!(env.view.context_menu.is_some());
    assert!(env.view.live_send.is_none());
    // Board is gone; its index now holds Desks.
    env.view.plugin_ui.snapshot.terminal_pages.pop();
    env.view.refresh_projection_presentation();
    assert!(env.view.context_menu.is_none());

    // So does the last row; the menu of the empty list then stays.
    env.view.instances.clear();
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    env.view.plugin_ui.snapshot.terminal_pages.clear();
    env.view.refresh_projection_presentation();
    assert!(env.view.flat_items.is_empty() && env.view.context_menu.is_none());
    render_geometry(&mut env.view);
    assert!(env.view.handle_right_click(5, 1));
    env.view.refresh_projection_presentation();
    assert!(env.view.context_menu.is_some());
}

#[test]
#[serial]
fn a_list_of_plugin_rows_alone_keeps_the_cursor_on_its_page() {
    let mut env = env_with_rows();
    env.view.instances.clear();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.flat_items.len(), 2);
    let screen = render_home_to_string(&mut env.view, 160, 14);
    assert!(
        screen.contains("Desks") && screen.contains("No sessions yet"),
        "{screen}"
    );
    env.view.cursor = 1;
    env.view.update_selected();
    // Board, above Desks, goes; Zoo, below it, must not get the cursor.
    let pages = &mut env.view.plugin_ui.snapshot.terminal_pages;
    pages[1].id = "zoo".into();
    pages[1].title = "Zoo".into();
    env.view.refresh_projection_presentation();
    assert_eq!(env.view.plugin_page_at_cursor().unwrap().title, "Desks");
}

#[test]
#[serial]
fn a_double_click_is_two_clicks_on_the_same_page() {
    let mut env = env_with_rows();
    env.view.plugin_ui.snapshot.terminal_pages[0].title = "Agenda".into();
    env.view.refresh_projection_presentation();
    let now = std::time::Instant::now();
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert_eq!(env.view.plugin_page_at_cursor().unwrap().title, "Agenda");
    // Agenda goes, so Board takes its place.
    env.view.plugin_ui.snapshot.terminal_pages.remove(0);
    env.view.refresh_projection_presentation();
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert!(env.view.plugin_manager_dialog.is_none());
    render_geometry(&mut env.view);
    env.view.handle_click_at(now, 5, 1);
    assert!(env.view.plugin_manager_dialog.is_some());
}
