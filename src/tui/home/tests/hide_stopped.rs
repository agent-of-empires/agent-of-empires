//! `y` hides stopped sessions inside groups and shows `shown/total` on their headers.

use super::*;
use crate::session::config::GroupByMode;
use crate::session::Status;

fn with_status(mut inst: Instance, status: Status) -> Instance {
    inst.status = status;
    inst
}

/// `util`: one idle session and two stopped; `ops`: two stopped; one stopped session in no group.
fn env_with_stopped(manual: bool) -> TestEnv {
    let instances = [
        with_status(instance_in("util-live", "/tmp/util", "util"), Status::Idle),
        with_status(
            instance_in("util-stopped-a", "/tmp/util", "util"),
            Status::Stopped,
        ),
        with_status(
            instance_in("util-stopped-b", "/tmp/util", "util"),
            Status::Stopped,
        ),
        with_status(
            instance_in("ops-stopped-a", "/tmp/ops", "ops"),
            Status::Stopped,
        ),
        with_status(
            instance_in("ops-stopped-b", "/tmp/ops", "ops"),
            Status::Stopped,
        ),
        with_status(
            Instance::new("loose-stopped", "/tmp/loose"),
            Status::Stopped,
        ),
    ];
    seeded_env(test_home(), &instances, manual)
}

fn session_titles(view: &HomeView) -> Vec<String> {
    view.flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Session { id, .. } => view.get_instance(id).map(|i| i.title.clone()),
            _ => None,
        })
        .collect()
}

fn header_text(view: &HomeView, group: &str) -> String {
    let item = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Group { path, .. } if path == group))
        .unwrap_or_else(|| panic!("no {group} header"));
    rendered_row_text(view, item)
}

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

fn press_y(env: &mut TestEnv) {
    env.view.handle_key(key(KeyCode::Char('y')), None);
}

#[test]
#[serial]
fn y_hides_stopped_sessions_in_groups_and_counts_them_on_the_header() {
    let mut env = env_with_stopped(true);
    assert_eq!(session_titles(&env.view).len(), 6);
    assert!(header_text(&env.view, "util").contains("util (3)"));

    press_y(&mut env);
    let shown = session_titles(&env.view);
    assert!(shown.contains(&"util-live".to_string()));
    assert!(
        shown.contains(&"loose-stopped".to_string()),
        "a session in no group is never hidden"
    );
    assert!(shown.iter().all(|t| !t.contains("-stopped-")), "{shown:?}");
    assert!(header_text(&env.view, "util").contains("util (1/3)"));
    assert!(
        header_text(&env.view, "ops").contains("ops (0/2)"),
        "a group whose sessions are all hidden keeps its header"
    );

    press_y(&mut env);
    assert_eq!(session_titles(&env.view).len(), 6);
    assert!(header_text(&env.view, "util").contains("util (3)"));
}

fn select_session(env: &mut TestEnv, title: &str) -> String {
    let (row, id) = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .find_map(|(row, item)| match item {
            Item::Session { id, .. }
                if env.view.get_instance(id).is_some_and(|i| i.title == title) =>
            {
                Some((row, id.clone()))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {title} row"));
    env.view.cursor = row;
    env.view.update_selected();
    id
}

/// A session menu closes when its session stops and drops out under it, rather than acting on the
/// group header the selection falls back to.
#[test]
#[serial]
fn a_session_menu_closes_when_its_session_is_hidden() {
    let mut env = env_with_stopped(true);
    press_y(&mut env);
    let id = select_session(&mut env, "util-live");
    env.view.list_inner_area = ratatui::layout::Rect::new(1, 1, 28, 20);
    env.view.list_area = ratatui::layout::Rect::new(0, 0, 30, 22);
    assert!(env
        .view
        .handle_right_click(5, env.view.list_inner_area.y + env.view.cursor as u16));
    assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
    assert!(env.view.context_menu.is_some());

    publish_statuses(&mut env.view, &[(&id, Status::Stopped)]);

    assert_eq!(env.view.selected_group.as_deref(), Some("util"));
    assert!(env.view.context_menu.is_none());
}

/// Live-send on a session's terminal ends when the session is stopped elsewhere and hiding takes
/// its row away: the terminal can outlive the agent, and keys must not reach a pane no longer
/// shown.
#[test]
#[serial]
fn live_send_ends_when_its_session_is_hidden() {
    let mut env = env_with_stopped(true);
    press_y(&mut env);
    let id = select_session(&mut env, "util-live");
    live_send_to_terminal(&mut env, &id);

    publish_statuses(&mut env.view, &[(&id, Status::Stopped)]);

    assert!(!session_titles(&env.view).contains(&"util-live".to_string()));
    assert!(env.view.live_send.is_none(), "live-send ends with its row");
    assert_eq!(env.view.selected_group.as_deref(), Some("util"));
}

fn live_send_to_terminal(env: &mut TestEnv, id: &str) {
    let title = env.view.get_instance(id).unwrap().title.clone();
    let mut state = live_send_state(
        id,
        &title,
        &crate::tmux::TerminalSession::resolve_name(id, &title),
    );
    state.target = crate::tui::home::live_send::LiveSendTarget::Terminal;
    env.view.live_send = Some(state);
}

/// Headers count the rows that need you, and the "Needs you" filter keeps only those rows,
/// in their usual places and under their own headers.
#[test]
#[serial]
fn needs_you_counts_on_headers_and_filters_the_list() {
    let mut env = env_with_stopped(true);
    let waiting = select_session(&mut env, "util-stopped-a");
    let error = select_session(&mut env, "ops-stopped-b");
    publish_statuses(
        &mut env.view,
        &[(&waiting, Status::Waiting), (&error, Status::Error)],
    );
    assert!(header_text(&env.view, "util").contains("util (3) \u{25cf}1"));
    assert!(header_text(&env.view, "ops").contains("ops (2) \u{25cf}1"));

    // A finished turn nobody has looked at yet needs you too.
    let unread = select_session(&mut env, "util-live");
    env.view.mutate_instance(&unread, |inst| inst.unread = true);
    assert!(header_text(&env.view, "util").contains("util (3) \u{25cf}2"));

    env.view.toggle_needs_you_only();
    let mut shown = session_titles(&env.view);
    shown.sort();
    assert_eq!(shown, ["ops-stopped-b", "util-live", "util-stopped-a"]);

    env.view.toggle_needs_you_only();
    assert_eq!(session_titles(&env.view).len(), 6);

    // A hidden row needs you nowhere: not under its Group or the Hidden section, nor in the filter.
    env.view.mutate_instance(&waiting, |inst| inst.hide());
    let counts = env.view.needs_you_counts();
    let under = |path: &str| counts.under(path, None, env.view.group_by);
    assert_eq!(
        (under("util"), under(crate::session::HIDDEN_SECTION_PATH)),
        (1, 0)
    );
    env.view.toggle_needs_you_only();
    let mut shown = session_titles(&env.view);
    shown.sort();
    assert_eq!(shown, ["ops-stopped-b", "util-live"]);
}

/// The filter reads Hide from the stored row, not from Repository grouping's display path, and
/// leaves out a hidden row even while it is the selection kept.
#[test]
#[serial]
fn needs_you_reads_hide_from_the_stored_row() {
    let mut env = env_with_stopped(true);
    let waiting = select_session(&mut env, "util-stopped-a");
    publish_statuses(&mut env.view, &[(&waiting, Status::Waiting)]);
    let tree = env.view.group_trees.get_mut("test").unwrap();
    tree.set_hidden("ops", true);
    let mut shown = env.view.get_instance(&waiting).unwrap().clone();
    shown.group_path = "ops/util".into();
    assert!(env.view.listed_by_needs_you(&shown));

    env.view.mutate_instance(&waiting, |inst| inst.hide());
    env.view.needs_you_kept = Some(waiting.clone());
    assert!(!env.view.listed_by_needs_you(&shown));
}

/// Right-clicking another row under the needs-you filter drops the kept row above it, and
/// the menu opens on the row clicked.
#[test]
#[serial]
fn a_right_click_that_drops_the_kept_row_opens_on_the_row_clicked() {
    let mut env = env_with_stopped(false);
    // Repository drops the headers left with no rows, so the clicked row is the last.
    env.view.apply_group_by(GroupByMode::Project);
    let a = select_session(&mut env, "util-stopped-b");
    let b = select_session(&mut env, "util-stopped-a");
    publish_statuses(
        &mut env.view,
        &[(&a, Status::Waiting), (&b, Status::Waiting)],
    );
    env.view.toggle_needs_you_only();
    select_session(&mut env, "util-stopped-b");
    publish_statuses(
        &mut env.view,
        &[(&a, Status::Running), (&b, Status::Waiting)],
    );
    assert_eq!(
        session_titles(&env.view),
        ["util-stopped-b", "util-stopped-a"]
    );
    env.view.list_inner_area = ratatui::layout::Rect::new(1, 1, 28, 20);
    env.view.list_area = ratatui::layout::Rect::new(0, 0, 30, 22);
    let clicked = env.view.session_row(&b).unwrap();
    assert_eq!(clicked + 1, env.view.flat_items.len(), "the last row");

    assert!(env
        .view
        .handle_right_click(5, env.view.list_inner_area.y + clicked as u16));

    assert_eq!(session_titles(&env.view), ["util-stopped-a"]);
    assert_eq!(env.view.selected_session.as_deref(), Some(b.as_str()));
    assert!(matches!(&env.view.flat_items[env.view.cursor], Item::Session { id, .. } if *id == b));
    assert!(env.view.context_menu.is_some());
}

/// Right-clicking a Repository header whose only row is the kept one drops that header, so
/// no menu opens on the row that takes its place.
#[test]
#[serial]
fn a_right_click_on_a_header_that_drops_opens_no_menu() {
    let mut env = env_with_stopped(false);
    env.view.apply_group_by(GroupByMode::Project);
    let kept = select_session(&mut env, "util-stopped-a");
    let other = select_session(&mut env, "ops-stopped-b");
    publish_statuses(
        &mut env.view,
        &[(&kept, Status::Waiting), (&other, Status::Waiting)],
    );
    env.view.toggle_needs_you_only();
    select_session(&mut env, "util-stopped-a");
    publish_statuses(&mut env.view, &[(&kept, Status::Running)]);
    let clicked = env
        .view
        .flat_items
        .windows(2)
        .position(|pair| {
            matches!(&pair[0], Item::Group { .. })
                && matches!(&pair[1], Item::Session { id, .. } if *id == kept)
        })
        .expect("the kept row's header");
    env.view.list_inner_area = ratatui::layout::Rect::new(1, 1, 28, 20);
    env.view.list_area = ratatui::layout::Rect::new(0, 0, 30, 22);

    assert!(env
        .view
        .handle_right_click(5, env.view.list_inner_area.y + clicked as u16));

    assert_eq!(session_titles(&env.view), ["ops-stopped-b"]);
    assert!(env.view.context_menu.is_none());
}

/// Under Repository, a needs-you filter that matches nothing leaves no rows, and no session or
/// group stays selected for the preview or the next action.
#[test]
#[serial]
fn a_needs_you_filter_with_no_matches_clears_the_selection() {
    let mut env = env_with_stopped(false);
    env.view.apply_group_by(GroupByMode::Project);
    select_session(&mut env, "util-live");

    env.view.toggle_needs_you_only();

    assert!(env.view.flat_items.is_empty());
    assert_eq!(env.view.selected_session, None);
    assert_eq!(env.view.selected_group, None);
}
