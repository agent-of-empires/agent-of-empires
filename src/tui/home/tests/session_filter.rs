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
        waiting.trim_end_matches(['│', ' ']).ends_with('1'),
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

    // Move the selection off the row so it is not kept listed until the cursor leaves it, then
    // let the picked session leave the view; the dialog still offers the pick that is on.
    env.view.selected_session = None;
    env.view.sessions_filter_kept = None;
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

/// Publish a Status change through the session feed, as the daemon does.
fn publish_statuses(view: &mut HomeView, updates: &[(&str, Status)]) {
    let mut snapshot = view
        .session_feed
        .applied_snapshot()
        .unwrap()
        .as_ref()
        .clone();
    snapshot.cursor.revision += 1;
    for (id, status) in updates {
        let row = snapshot
            .contents
            .sessions
            .iter_mut()
            .find(|row| row.id == *id)
            .unwrap();
        row.status = status.wire_str().to_string();
    }
    let cursor = snapshot.cursor.clone();
    view.session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            Arc::new(snapshot),
        ));
    assert!(view.apply_session_feed());
    assert!(view.session_feed.receipt_applied(&cursor));
}

/// A selected row whose Status changes out of the picked Statuses stays listed and selected
/// until the selection leaves it, as the needs-you filter keeps a read row.
#[test]
#[serial]
fn a_selected_row_stays_listed_when_its_status_leaves_the_pick() {
    let instances = [
        with_status(Instance::new("one", "/tmp/a"), Status::Running),
        with_status(Instance::new("two", "/tmp/b"), Status::Waiting),
        with_status(Instance::new("three", "/tmp/c"), Status::Error),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let two = id_of(&env, "two");
    let three = id_of(&env, "three");

    env.view.handle_key(key(KeyCode::Char('F')), None);
    // Status options: Waiting (0), Running (1), Error (2).
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    let mut listed = titles(&env);
    listed.sort();
    assert_eq!(listed, vec!["three", "two"]);

    env.view.select_session_by_id(&two);
    assert_eq!(env.view.selected_session.as_deref(), Some(two.as_str()));

    publish_statuses(&mut env.view, &[(&two, Status::Running)]);
    assert!(
        titles(&env).contains(&"two".to_string()),
        "the selected row stays listed"
    );
    assert_eq!(env.view.selected_session.as_deref(), Some(two.as_str()));
    assert_eq!(env.view.session_row(&two), Some(env.view.cursor));

    env.view.select_session_by_id(&three);
    assert_eq!(
        titles(&env),
        vec!["three"],
        "once the selection leaves it, the row drops out"
    );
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

/// A reveal that clears the picks while the dialog is open closes it, so closing the
/// dialog cannot bring the old picks back.
#[test]
#[serial]
fn revealing_while_the_dialog_is_open_closes_it() {
    let instances = [
        with_status(Instance::new("one", "/tmp/a"), Status::Running),
        with_status(Instance::new("two", "/tmp/b"), Status::Waiting),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let one = id_of(&env, "one");

    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert!(env.view.session_filter_dialog.is_some());

    assert!(env.view.reveal_session(&one, true).unwrap());
    assert!(!env.view.sessions_filter.is_active());
    assert!(
        env.view.session_filter_dialog.is_none(),
        "the dialog closes with the picks"
    );
}

/// In Terminal view `c` is the container toggle, so the hint points at the dialog's clear
/// key instead of the list shortcut.
#[test]
#[serial]
fn the_kept_filter_hint_is_context_aware() {
    let mut env = env_with_mixed_rows();
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(
        env.view.status_flash_text(),
        Some("Filters kept; F to change; c to clear")
    );

    env.view.view_mode = ViewMode::Terminal;
    env.view.handle_key(key(KeyCode::Char('F')), None);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert_eq!(
        env.view.status_flash_text(),
        Some("Filters kept; F to change; c in the dialog to clear")
    );
}

/// Clearing a filter restores committed search matches that the filter had hidden, and the
/// next `n` with the cursor off both lands on the first restored match rather than skipping it.
#[test]
#[serial]
fn clearing_a_filter_rescores_the_committed_search() {
    let instances = [
        with_status(Instance::new("match-one", "/tmp/a"), Status::Running),
        with_status(Instance::new("match-two", "/tmp/b"), Status::Running),
        with_status(Instance::new("other", "/tmp/c"), Status::Error),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    env.view.handle_key(key(KeyCode::Char('/')), None);
    for c in "match".chars() {
        env.view.handle_key(key(KeyCode::Char(c)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.search_matches.len(), 2);

    env.view.handle_key(key(KeyCode::Char('F')), None);
    // Running (0), Error (1); the Error pick hides both matches.
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
    assert!(
        env.view.search_matches.is_empty(),
        "the pick hides both matches"
    );
    env.view.handle_key(key(KeyCode::Esc), None);

    let other = id_of(&env, "other");
    let other_row = env
        .view
        .session_row(&other)
        .expect("the other session is listed");
    env.view.cursor = other_row;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('c')), None);
    assert_eq!(
        env.view.search_matches.len(),
        2,
        "clearing the pick restores both matches"
    );
    assert!(
        !env.view.search_matches.contains(&env.view.cursor),
        "the cursor is off both restored matches"
    );
    env.view.handle_key(key(KeyCode::Char('n')), None);
    assert_eq!(env.view.cursor, env.view.search_matches[0]);
}
