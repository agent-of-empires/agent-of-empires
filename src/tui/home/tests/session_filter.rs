//! The Filter dialog: its sections, its counts, and the rows its picks leave.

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
fn filter_key_opens_a_dialog_with_status_and_agent_counts() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);

    let dialog = env
        .view
        .session_filter_dialog
        .as_ref()
        .expect("Shift+F opens the filter dialog");
    assert!(!dialog.filter().is_active(), "it opens with no pick");

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Filter Sessions"), "{screen}");
    for expected in [
        "Status",
        "Running",
        "Waiting",
        "Error",
        "Agent",
        "Claude Code",
        "Project",
        "Clear filters",
    ] {
        assert!(screen.contains(expected), "missing {expected}\n{screen}");
    }
    let waiting = screen
        .lines()
        .find(|line| line.contains("Waiting"))
        .expect("the Waiting option is listed");
    assert!(
        waiting
            .trim_end_matches(|c: char| c == '│' || c == ' ')
            .ends_with('1'),
        "the option ends with its row count\n{waiting}"
    );

    // Keys go to the dialog, not to the session list.
    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert!(env.view.unified_delete_dialog.is_none());
    assert!(env.view.session_filter_dialog.is_some());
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
fn c_clears_every_pick_and_brings_back_every_row() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    // Down past Error and Claude Code to Codex.
    for _ in 0..3 {
        env.view.handle_key(key(KeyCode::Down), None);
    }
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert!(env.view.sessions_filter.is_active());
    assert!(!env.view.sessions_filter.agents.is_empty(), "an Agent pick");

    env.view.handle_key(key(KeyCode::Char('c')), None);
    assert!(!env.view.sessions_filter.is_active(), "c clears the picks");
    assert_eq!(titles(&env).len(), 3, "every row is back");

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(!env.view.sessions_filter.is_active());
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(!screen.contains("filtered"), "{screen}");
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

#[test]
#[serial]
fn a_pick_stays_listed_after_its_last_row_goes() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(titles(&env), vec!["session0"]);

    // The picked session leaves the view; the dialog still offers the pick that is on.
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Stopped;
    });
    env.view.refresh_flat_items();
    env.view.handle_key(key(KeyCode::Char('F')), None);

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Running"), "{screen}");
    assert_eq!(env.view.flat_items.len(), 0, "no row carries the pick");
    assert_eq!(
        env.view
            .session_filter_dialog
            .as_ref()
            .unwrap()
            .filter()
            .statuses,
        vec![Status::Running]
    );
}

/// A Project pick keeps its Repository's rows, and combines with the other sections.
#[test]
#[serial]
fn a_project_pick_keeps_only_its_repository() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    // The fixture's rows live in /tmp/0, /tmp/1 and /tmp/2, labelled by their folder.
    env.view.handle_key(key(KeyCode::Char('2')), None);
    assert_eq!(
        env.view.sessions_filter.projects.iter().collect::<Vec<_>>(),
        vec!["/tmp/2"],
        "the label's letter picks the option"
    );
    assert_eq!(titles(&env), vec!["session2"]);

    env.view.handle_key(key(KeyCode::Char('2')), None);
    assert!(!env.view.sessions_filter.is_active(), "the letter toggles");
    assert_eq!(titles(&env).len(), 3);
    env.view.handle_key(key(KeyCode::Esc), None);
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

/// The counts leave out the archived and trashed rows, which sit in their own sections.
#[test]
#[serial]
fn counts_leave_out_the_trashed_rows() {
    let mut env = env_with_mixed_rows();
    let id = env
        .view
        .instances
        .values()
        .find(|inst| inst.title == "session1")
        .map(|inst| inst.id.clone())
        .expect("the fixture's session");
    env.view.mutate_instance(&id, |inst| {
        inst.trashed_at = Some(crate::time::Timestamp::now());
    });
    env.view.refresh_flat_items();
    env.view.handle_key(key(KeyCode::Char('F')), None);

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        !screen.contains("Waiting"),
        "the only Waiting row is trashed\n{screen}"
    );
    assert!(screen.contains("Running"), "{screen}");
}

/// `c` clears every pick, and the `Clear filters` row does the same by Enter or click.
#[test]
#[serial]
fn the_clear_row_clears_every_pick() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Char('2')), None);
    assert!(env.view.sessions_filter.is_active());

    env.view.handle_key(key(KeyCode::End), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(!env.view.sessions_filter.is_active(), "Enter clears");

    env.view.handle_key(key(KeyCode::Char('w')), None);
    assert_eq!(env.view.sessions_filter.statuses, vec![Status::Waiting]);
    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Clear filters"), "{screen}");
}
