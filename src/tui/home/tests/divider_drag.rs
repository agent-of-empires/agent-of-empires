//! Click-and-drag on the list/preview divider resizes `list_width`.
//! Persistence is checked via `load_config()` (the same path the
//! keyboard `<`/`>` tests exercise indirectly via save_list_width).

use super::*;
use crate::session::config::load_config;
use ratatui::layout::Rect;

/// Stage the geometry a real side-by-side render would produce: a
/// list at column 0, divider at column 35, terminal 100 wide. The
/// list area mirrors what `render_list` would assign.
fn stage_side_by_side(env: &mut TestEnv) {
    env.view.list_area = Rect::new(0, 0, 35, 20);
    env.view.divider_col = Some(35);
    env.view.main_area_width = 100;
    env.view.list_width = 35;
}

#[test]
#[serial]
fn drag_follows_pointer_clamps_and_persists_once() {
    let mut env = create_test_env_empty();
    stage_side_by_side(&mut env);
    assert!(!env.view.handle_drag_move(50, 5), "move without start");
    assert_eq!(env.view.list_width, 35);
    assert!(
        env.view.handle_drag_start(35, 5),
        "divider click starts drag"
    );
    assert!(env.view.handle_drag_move(45, 5));
    assert_eq!(env.view.list_width, 45);
    // main_area_width=100, PREVIEW_MIN_WIDTH=40 -> ceiling=60.
    env.view.handle_drag_move(200, 5);
    assert_eq!(env.view.list_width, 60);
    // Far left of column 0: the i32 math must absorb the negative without wrapping u16.
    env.view.handle_drag_move(0, 5);
    assert_eq!(env.view.list_width, 10);
    assert!(env.view.handle_drag_move(50, 5));
    assert!(env.view.handle_drag_end());
    let config = load_config().unwrap().expect("config saved");
    assert_eq!(config.app_state.home_list_width, Some(50));
    assert!(!env.view.handle_drag_end());
}
