//! The Filter dialog: the rows its picks leave.

use super::*;
use crate::session::config::update_config;
use crate::tui::home::session_filter::StatusPick;

/// Three sessions with distinct Statuses and Agents, refreshed into the list.
fn env_with_mixed_rows() -> TestEnv {
    let mut env = create_test_env_with_sessions(3);
    let rows = [
        ("session0", Status::Running, "claude"),
        ("session1", Status::Waiting, "codex"),
        ("session2", Status::Error, "claude"),
    ];
    for (title, status, tool) in rows {
        let id = env
            .view
            .instances
            .values()
            .find(|inst| inst.title == title)
            .map(|inst| inst.id.clone())
            .expect("the fixture's session");
        env.view.mutate_instance(&id, |inst| {
            inst.status = status;
            inst.tool = tool.to_string();
        });
    }
    env.view.refresh_flat_items();
    env.view.update_selected();
    env
}

fn titles(env: &TestEnv) -> Vec<String> {
    env.view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Session { id, .. } => env.view.get_instance(id).map(|inst| inst.title.clone()),
            _ => None,
        })
        .collect()
}

#[test]
#[serial]
fn picking_a_status_keeps_only_its_rows_and_esc_keeps_the_pick() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    // The first option is the first Status in the menu order, Waiting; Running follows it.
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert_eq!(
        env.view.sessions_filter.statuses,
        vec![StatusPick::Is(Status::Running)],
        "the pick applies while the dialog is open"
    );
    assert_eq!(titles(&env), vec!["session0"]);

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.session_filter_dialog.is_none());
    assert_eq!(
        env.view.sessions_filter.statuses,
        vec![StatusPick::Is(Status::Running)],
        "Esc keeps the picks"
    );
    assert_eq!(titles(&env), vec!["session0"]);

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        screen.contains("filtered"),
        "the list title says a filter is on\n{screen}"
    );
}

fn with_status(mut inst: Instance, status: Status) -> Instance {
    inst.status = status;
    inst
}

fn id_of(env: &TestEnv, title: &str) -> String {
    env.view
        .instances
        .values()
        .find(|inst| inst.title == title)
        .map(|inst| inst.id.clone())
        .unwrap_or_else(|| panic!("no {title} session"))
}

/// Revealing a session the Filter dialog hides, as creating one does, clears the picks so the
/// session shows and can be attached.
#[test]
#[serial]
fn revealing_a_session_the_filter_hides_clears_the_picks() {
    let instances = [
        with_status(Instance::new("one", "/tmp/a"), Status::Running),
        with_status(Instance::new("two", "/tmp/b"), Status::Waiting),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let one = id_of(&env, "one");

    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(
        env.view.sessions_filter.statuses,
        vec![StatusPick::Is(Status::Waiting)]
    );

    assert!(env.view.reveal_session(&one, true).unwrap());
    assert!(
        !env.view.sessions_filter.is_active(),
        "the picks step aside"
    );
    assert_eq!(env.view.selected_session.as_deref(), Some(one.as_str()));
    assert!(
        env.view.pending_created_attach.is_some(),
        "the new session can attach"
    );
}

#[test]
#[serial]
fn unread_is_a_choice_of_its_own_and_idle_leaves_it_out() {
    let mut unread = with_status(Instance::new("unread", "/tmp/a"), Status::Idle);
    unread.mark_unread();
    let read = with_status(Instance::new("read", "/tmp/b"), Status::Idle);
    let mut env = seeded_env(test_home(), &[unread, read], true);

    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Char('u')), None);
    assert_eq!(titles(&env), vec!["unread"]);

    env.view.handle_key(key(KeyCode::Char('u')), None);
    env.view.handle_key(key(KeyCode::Char('i')), None);
    assert_eq!(titles(&env), vec!["read"]);

    // Turned off meanwhile, for example in the dashboard.
    env.view.handle_key(key(KeyCode::Char('u')), None);
    update_config(|config| config.session.unread_indicator = false).unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    let idle = [StatusPick::Is(Status::Idle)];
    assert_eq!(env.view.sessions_filter.statuses, idle);
    assert_eq!(titles(&env).len(), 2);
    let screen = render_home_to_string(&mut env.view, 100, 30);
    assert!(!screen.contains("Unread"), "{screen}");
    crate::session::set_unread_enabled(true);
}
