//! The Filter dialog: the rows its picks leave.

use super::*;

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
        vec![Status::Running],
        "the pick applies while the dialog is open"
    );
    assert_eq!(titles(&env), vec!["session0"]);

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.session_filter_dialog.is_none());
    assert_eq!(
        env.view.sessions_filter.statuses,
        vec![Status::Running],
        "Esc keeps the picks"
    );
    assert_eq!(titles(&env), vec!["session0"]);

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        screen.contains("filtered"),
        "the list title says a filter is on\n{screen}"
    );
}

#[test]
#[serial]
fn status_and_agent_picks_combine() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    // Status: Waiting (0), Running (1), Error (2). Agent: claude (3), codex (4).
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert_eq!(titles(&env), vec!["session1"], "Waiting alone");

    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert_eq!(
        titles(&env),
        vec!["session1", "session0"],
        "two Statuses combine with OR, newest first"
    );

    // Down past Error and Claude Code to Codex.
    for _ in 0..3 {
        env.view.handle_key(key(KeyCode::Down), None);
    }
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert_eq!(
        titles(&env),
        vec!["session1"],
        "an Agent pick narrows both Statuses with AND"
    );
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(titles(&env), vec!["session1"]);
}

/// `c` on the list clears the picks the dialog kept.
#[test]
#[serial]
fn c_on_the_list_clears_the_kept_picks() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(titles(&env), vec!["session0"]);

    env.view.handle_key(key(KeyCode::Char('c')), None);
    assert!(
        !env.view.sessions_filter.is_active(),
        "c clears from the list"
    );
    assert_eq!(titles(&env).len(), 3, "every row is back");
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

/// A filter pick that hides the selected row moves the cursor to that session's group header,
/// not to whichever row slid into its index.
#[test]
#[serial]
fn a_filter_pick_that_hides_the_selected_row_lands_on_its_group_header() {
    let instances = [
        with_status(instance_in("alpha", "/tmp/util", "util"), Status::Running),
        with_status(instance_in("beta", "/tmp/util", "util"), Status::Error),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let alpha = id_of(&env, "alpha");
    env.view.select_session_by_id(&alpha);
    assert_eq!(env.view.selected_session.as_deref(), Some(alpha.as_str()));

    env.view.handle_key(key(KeyCode::Char('F')), None);
    // Status options: Running (0), Error (1).
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert_eq!(env.view.sessions_filter.statuses, vec![Status::Error]);
    assert_eq!(env.view.selected_session, None);
    assert_eq!(env.view.selected_group.as_deref(), Some("util"));
    let header = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { path, .. } if path == "util"))
        .expect("the group header is listed");
    assert_eq!(env.view.cursor, header);
    env.view.handle_key(key(KeyCode::Esc), None);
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
    assert_eq!(env.view.sessions_filter.statuses, vec![Status::Waiting]);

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
