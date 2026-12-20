use super::*;
use crate::session::config::AppStateConfig;
use crate::tui::{responsive, styles::load_theme};
use ratatui::{backend::TestBackend, layout::Rect, Terminal};

fn render(view: &mut HomeView, width: u16, height: u16) {
    let mut terminal = Terminal::new(TestBackend::new(width + 4, height + 2)).unwrap();
    terminal
        .draw(|frame| {
            view.render(
                frame,
                Rect::new(4, 2, width, height),
                &load_theme("empire"),
                None,
            );
        })
        .unwrap();
    view.acknowledge_rows(view.painted_rows);
}

#[test]
#[serial]
fn stacked_drag_uses_shared_border_clamps_and_survives_reopening() {
    let mut env = create_test_env_with_sessions(3);
    for diagnostics in [false, true] {
        env.view.show_diagnostics = diagnostics;
        render(&mut env.view, 60, 45);
        let row = env.view.divider_row.unwrap();
        let col = env.view.list_area.x + 20;
        assert!(env.view.hit_divider(col, row));
        let id = env.view.selected_session.clone().unwrap();
        env.view.live_send = Some(live_send_state(&id, "live", "aoe_test_stacked"));
        assert!(!env.view.leave_live_on_click_away(col, row));
        assert!(env.view.leave_live_on_click_away(col, row - 1));
        for (x, y) in [(col, row - 1), (col, row + 1), (3, row), (64, row)] {
            assert!(!env.view.hit_divider(x, y), "({x}, {y})");
        }
        assert!(env.view.handle_drag_start(col, row));
        assert!(env.view.handle_drag_move(col, u16::MAX));
        render(&mut env.view, 60, 45);
        assert_eq!(
            env.view.preview_outer_area.height,
            responsive::STACKED_PREVIEW_MIN
        );
        assert!(env.view.handle_drag_move(col, 0));
        render(&mut env.view, 60, 45);
        assert_eq!(
            env.view.divider_row.unwrap() - 2,
            responsive::STACKED_LIST_HEIGHT_MIN
        );
        assert!(env.view.handle_drag_move(col, 22));
        render(&mut env.view, 60, 45);
        assert_eq!(env.view.divider_row, Some(22));
        assert!(!env.view.handle_drag_move(col, 22));
        assert!(env.view.handle_drag_end());
        assert!(!env.view.handle_drag_end());
        assert_eq!(AppStateConfig::load().unwrap().home_list_height, Some(20));
        assert_eq!(env.view.list_width, 35);
    }
    let mut reopened = test_view(Some("test"));
    render(&mut reopened, 60, 45);
    assert_eq!(reopened.divider_row, Some(22));
    render(&mut reopened, 60, 18);
    assert_eq!(
        reopened.preview_outer_area.height,
        responsive::STACKED_PREVIEW_MIN
    );
    assert_eq!(reopened.list_height, Some(20));
    render(&mut reopened, 120, 45);
    assert_eq!(reopened.list_area.width, 35);
    render(&mut reopened, 60, 45);
    assert_eq!(reopened.divider_row, Some(22));
}
