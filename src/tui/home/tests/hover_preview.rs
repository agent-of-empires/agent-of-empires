//! The row under the pointer previews without becoming the selected Session.

use super::*;
use std::time::{Duration, Instant};

fn ids(view: &HomeView) -> Vec<String> {
    view.flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// Rest the pointer on `id` until its preview shows.
fn rest_on(view: &mut HomeView, id: &str) -> bool {
    let now = Instant::now();
    view.hover_preview_moved(false, None, now);
    view.hover_preview_moved(true, Some(id.to_string()), now);
    view.tick_hover_preview(now + Duration::from_millis(150))
}

#[test]
#[serial]
fn the_pointer_must_rest_and_a_key_or_leaving_brings_the_selected_back() {
    let mut env = create_test_env_with_sessions(3);
    let view = &mut env.view;
    let ids = ids(view);
    view.select_session_by_id(&ids[0]);
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);
    let row = |n: usize| Some(ids[n].clone());

    view.hover_preview_moved(true, row(1), at(0));
    view.hover_preview_moved(true, row(2), at(100));
    assert!(!view.tick_hover_preview(at(200)), "row 1 was only crossed");
    assert!(view.tick_hover_preview(at(250)));
    assert_eq!(view.hover_preview.shown, row(2));
    view.hover_preview_moved(true, None, at(300));
    assert_eq!(view.hover_preview.shown, row(2), "no flicker on a group");
    assert!(view.tick_hover_preview(at(450)));
    assert_eq!(view.hover_preview.shown, None);

    assert!(rest_on(view, &ids[1]));
    assert!(view.hover_preview_moved(false, None, at(0)));
    assert_eq!(view.hover_preview.shown, None, "left the list");

    assert!(rest_on(view, &ids[1]));
    view.handle_key(key(KeyCode::F(9)), None);
    assert_eq!(view.hover_preview.shown, None, "key");
    view.hover_preview_moved(true, row(1), at(0));
    assert!(!view.tick_hover_preview(at(900)), "the pointer only rests");

    assert!(!rest_on(view, &ids[0]), "the selected row");
    view.show_help = true;
    assert!(!rest_on(view, &ids[1]), "dialog");
    view.show_help = false;
    view.system_health_open = true;
    assert!(!rest_on(view, &ids[1]), "System health");
    view.system_health_open = false;
    view.live_send = Some(live_send_state(&ids[0], "live", "aoe_test_hover"));
    assert!(!rest_on(view, &ids[1]), "live mode");
    assert_eq!(view.selected_session, row(0));
}

#[test]
#[serial]
fn a_press_that_ends_a_hover_preview_completes_no_double_click() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let press = MouseEventKind::Down(MouseButton::Left);
    for hovered in [false, true] {
        let mut env = create_test_env_with_sessions(2);
        let view = &mut env.view;
        let ids = ids(view);
        view.select_session_by_id(&ids[0]);
        render_home_to_string(view, 120, 30);
        let (col, row) = (view.preview_pane_area.x + 5, view.preview_pane_area.y + 5);
        let t0 = Instant::now();
        let click = |view: &mut HomeView, ms| {
            assert_eq!(view.press_ends_hover_preview(), hovered && ms > 0);
            let at = t0 + Duration::from_millis(ms);
            view.preview_double_click_action_at(at, press, KeyModifiers::NONE, col, row)
        };
        assert!(click(view, 0).is_none());
        if hovered {
            assert!(rest_on(view, &ids[1]));
        }
        let activates = click(view, 300).is_some();
        assert_eq!(activates, !hovered, "hovered: {hovered}");
    }
}

#[test]
#[serial]
fn a_resting_pointer_follows_the_row_that_moves_under_it() {
    let mut env = create_test_env_with_sessions(3);
    let view = &mut env.view;
    let ids = ids(view);
    view.select_session_by_id(&ids[0]);
    render_home_to_string(view, 120, 30);
    let at = |view: &HomeView, id: &str| {
        let is_row = |item: &Item| matches!(item, Item::Session { id: row, .. } if row == id);
        view.flat_items.iter().position(is_row).unwrap()
    };
    let (one, two) = (at(view, &ids[1]), at(view, &ids[2]));
    let list = view.list_inner_area;
    let row = (list.y..list.bottom())
        .find(|&row| view.resolve_row_to_index(list.x + 2, row) == Some(one))
        .expect("the row is on screen");

    view.handle_hover(list.x + 2, row);
    let rested = Instant::now() + Duration::from_millis(150);
    assert!(view.tick_hover_preview(rested));
    assert_eq!(view.hover_preview.shown, Some(ids[1].clone()));

    view.flat_items.swap(one, two);
    assert!(!view.tick_hover_preview(rested), "the new row waits too");
    assert!(view.tick_hover_preview(rested + Duration::from_millis(150)));
    assert_eq!(view.hover_preview.shown, Some(ids[2].clone()));
}

#[test]
#[serial]
fn the_capture_stops_when_the_pointer_rests_on_a_row_without_a_pane() {
    let mut env = create_test_env_with_sessions(3);
    let view = &mut env.view;
    let ids = ids(view);
    view.select_session_by_id(&ids[0]);
    view.mutate_instance(&ids[1], |inst| inst.status = Status::Idle);
    view.mutate_instance(&ids[2], |inst| inst.status = Status::Stopped);
    for (place, next) in [
        ("group", None),
        ("selected row", Some(ids[0].clone())),
        ("stopped row", Some(ids[2].clone())),
    ] {
        assert!(rest_on(view, &ids[1]), "{place}");
        render_home_to_string(view, 120, 30);
        assert!(view.hover_preview.worker.is_some(), "{place}");

        let now = Instant::now();
        view.hover_preview_moved(true, next, now);
        assert!(view.tick_hover_preview(now + Duration::from_millis(150)));
        render_home_to_string(view, 120, 30);
        assert!(view.hover_preview.worker.is_none(), "{place}");
    }
}

#[test]
#[serial]
fn a_hover_preview_paints_the_row_and_touches_nothing_else() {
    let mut env = create_test_env_with_sessions(2);
    let view = &mut env.view;
    let ids = ids(view);
    view.select_session_by_id(&ids[0]);
    for id in &ids {
        view.mutate_instance(id, |inst| inst.status = Status::Idle);
    }
    view.mutate_instance(&ids[1], |inst| inst.mark_unread());
    render_home_to_string(view, 120, 30);
    let untouched = |view: &HomeView| {
        (
            view.selected_session.clone(),
            view.preview_capture_target.clone(),
            view.preview_pane_pending.clone(),
            view.passive_pane_queued.clone(),
            view.preview_pane_area,
            view.get_instance(&ids[1]).unwrap().is_unread(),
        )
    };
    let before = untouched(view);
    assert!(before.5);

    assert!(rest_on(view, &ids[1]));
    render_home_to_string(view, 120, 30);
    // No such pane runs, so the worker's one frame is empty. It counts, or a pane that
    // went away would keep its last output.
    let deadline = Instant::now() + Duration::from_secs(10);
    while view.hover_preview.cache.is_pending_for(&ids[1]) {
        assert!(Instant::now() < deadline, "the empty frame was dropped");
        std::thread::sleep(Duration::from_millis(10));
        render_home_to_string(view, 120, 30);
    }
    view.hover_preview.cache.store_capture(
        "from the hovered pane\n".into(),
        ids[1].clone(),
        "aoe_test_hovered".into(),
        1,
        (80, 20),
        None,
    );
    let shown = render_home_to_string(view, 120, 30);
    assert!(shown.contains("pointer preview"), "{shown}");
    assert!(shown.contains("from the hovered pane"), "{shown}");
    assert_eq!(untouched(view), before);

    view.handle_key(key(KeyCode::F(9)), None);
    let back = render_home_to_string(view, 120, 30);
    assert!(!back.contains("from the hovered pane"), "{back}");
}

#[test]
#[serial]
fn a_row_without_a_pane_says_so_and_offers_no_key() {
    let cases: [(&str, fn(&mut Instance)); 3] = [
        ("Stopped", |inst| inst.status = Status::Stopped),
        ("Structured view", |inst| {
            inst.runtime = crate::session::View::Structured
        }),
        ("Trash", |inst| {
            inst.trashed_at = Some(crate::time::Timestamp::now())
        }),
    ];
    for (heading, change) in cases {
        let mut env = create_test_env_with_sessions(2);
        let view = &mut env.view;
        let ids = ids(view);
        view.select_session_by_id(&ids[0]);
        view.mutate_instance(&ids[1], change);
        render_home_to_string(view, 120, 30);
        assert!(rest_on(view, &ids[1]), "{heading}");
        let shown = render_home_to_string(view, 120, 30);
        let preview: Vec<String> = shown
            .lines()
            .map(|line| {
                line.chars()
                    .skip(view.preview_outer_area.x.into())
                    .collect()
            })
            .collect();
        let preview = preview.join("\n");
        assert!(preview.contains(heading), "{shown}");
        assert!(
            !preview.contains("Press"),
            "keys act on the selected row: {shown}"
        );
    }
}

#[test]
#[serial]
fn armed_hover_dwell_requests_fast_tick_until_it_fires() {
    let mut env = create_test_env_with_sessions(2);
    let view = &mut env.view;
    let ids = ids(view);
    view.select_session_by_id(&ids[0]);
    assert!(!view.has_pending_async_work());

    let now = Instant::now();
    view.hover_preview_moved(true, Some(ids[1].clone()), now);
    assert!(view.has_pending_async_work());
    assert!(!view.tick_hover_preview(now + Duration::from_millis(100)));
    assert!(view.has_pending_async_work());
    assert!(view.tick_hover_preview(now + Duration::from_millis(150)));
    assert!(!view.has_pending_async_work());
}
