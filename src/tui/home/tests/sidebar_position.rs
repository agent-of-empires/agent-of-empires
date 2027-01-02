use super::*;
use crate::session::config::{update_config, NarrowLayout, SidebarPosition};
use crate::tui::styles::load_theme;
use ratatui::{backend::TestBackend, buffer::Buffer, layout::Rect, Terminal};

/// Offset the viewport to expose accidental assumptions about the terminal origin.
fn render(view: &mut HomeView, width: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width + 8, 36)).unwrap();
    terminal
        .draw(|frame| {
            view.render(
                frame,
                Rect::new(4, 2, width, 32),
                &load_theme("empire"),
                None,
            );
        })
        .unwrap();
    view.acknowledge_rows(view.painted_rows);
    terminal.backend().buffer().clone()
}

/// Both sides retain one shared border, including collapsed and diagnostics layouts.
#[test]
#[serial]
fn sidebar_position_preserves_geometry_and_single_separator() {
    let mut env = create_test_env_with_sessions(3);
    for position in [SidebarPosition::Left, SidebarPosition::Right] {
        env.view.sidebar_position = position;
        for width in [80, 120] {
            for collapsed in [false, true] {
                for diagnostics in [false, true] {
                    env.view.sidebar_collapsed = collapsed;
                    env.view.show_diagnostics = diagnostics;
                    let buf = render(&mut env.view, width);
                    let list = if collapsed {
                        env.view.expand_strip_area
                    } else {
                        env.view.list_area
                    };
                    let preview = env.view.preview_outer_area;
                    let (seam, adjacent) = match position {
                        SidebarPosition::Left => {
                            assert_eq!(list.x, 4);
                            assert_eq!(list.right(), preview.x);
                            assert_eq!(preview.right(), 4 + width);
                            (preview.x, preview.x - 1)
                        }
                        SidebarPosition::Right => {
                            assert_eq!(preview.x, 4);
                            assert_eq!(preview.right(), list.x);
                            assert_eq!(list.right(), 4 + width);
                            (preview.right() - 1, list.x)
                        }
                    };
                    assert_eq!(buf[(seam, 6)].symbol(), "│");
                    assert_ne!(buf[(adjacent, 6)].symbol(), "│", "double border");
                    assert_eq!(env.view.divider_col, (!collapsed).then_some(seam));
                    assert!(preview.width >= crate::tui::responsive::PREVIEW_MIN_WIDTH);
                    if diagnostics {
                        assert_eq!(env.view.diagnostics_area.x, list.x);
                        assert_eq!(env.view.diagnostics_area.width, list.width);
                    }
                    if collapsed {
                        assert_eq!(env.view.list_inner_area, Rect::default());
                    } else {
                        assert_eq!(list.width, env.view.list_width);
                        assert_eq!(env.view.list_inner_area.width, list.width - 3);
                        if position == SidebarPosition::Right {
                            assert_eq!(buf[(list.right() - 1, list.y)].symbol(), "╮");
                        }
                    }
                }
            }
        }
    }
}

/// `one_pane` hands the whole narrow screen to the preview while live mode relays keys,
/// and clears the hidden list's hit rects.
#[test]
#[serial]
fn narrow_one_pane_gives_live_mode_the_whole_screen() {
    let mut env = create_test_env_with_sessions(3);
    env.view.narrow_layout = NarrowLayout::OnePane;
    let width = 60;
    render(&mut env.view, width);
    env.view.live_send = Some(live_send_state("s1", "one", "aoe_one"));
    render(&mut env.view, width);
    let height = env.view.main_area_height;
    assert_eq!(env.view.preview_outer_area, Rect::new(4, 2, width, height));
    assert_eq!(env.view.list_area, Rect::default());
    assert_eq!(env.view.list_inner_area, Rect::default());
    assert_eq!(env.view.diagnostics_area, Rect::default());
    assert_eq!(env.view.divider_row, None);
}

/// A Structured view Session has no live mode, so its interactive transcript is the signal
/// that swaps `one_pane` over to the preview, the same way live-send is for a terminal.
#[test]
#[serial]
fn narrow_one_pane_swaps_to_an_interactive_structured_session() {
    let mut inst = Instance::new("acp", "/tmp/acp");
    inst.runtime = crate::session::View::Structured;
    let mut env = seeded_env(test_home(), &[inst.clone()], true);
    env.view.select_session_by_id(&inst.id);
    env.view.view_mode = ViewMode::Structured;
    env.view.narrow_layout = NarrowLayout::OnePane;
    let width = 60;
    render(&mut env.view, width);
    assert_eq!(env.view.list_area.width, width);
    assert_eq!(
        env.view.preview_outer_area,
        Rect::default(),
        "a read-only transcript does not take the screen"
    );

    let mut structured =
        crate::tui::structured_view::embedded::EmbeddedView::offline_for_test(&inst.id, None);
    structured.activate();
    env.view.structured_preview = Some(structured);
    render(&mut env.view, width);
    let height = env.view.main_area_height;
    assert_eq!(env.view.preview_outer_area, Rect::new(4, 2, width, height));
    assert_eq!(env.view.list_area, Rect::default());

    env.view.structured_preview.as_mut().unwrap().deactivate();
    render(&mut env.view, width);
    assert_eq!(env.view.list_area.width, width);
    assert_eq!(env.view.preview_outer_area, Rect::default());
}

/// File reloads and a fresh view resolve the same persisted preference.
#[test]
#[serial]
fn sidebar_position_reloads_and_survives_reopening() {
    let mut env = create_test_env_empty();
    render(&mut env.view, 120);
    assert_eq!(env.view.list_area.x, 4, "missing setting defaults to left");

    for position in [SidebarPosition::Right, SidebarPosition::Left] {
        update_config(|config| config.session.sidebar_position = position).unwrap();
        env.view.try_refresh_from_config_watcher().unwrap();
        render(&mut env.view, 120);
        assert_eq!(env.view.sidebar_position, position);
        assert_eq!(env.view.list_area.x == 4, position == SidebarPosition::Left);

        let mut reopened = HomeView::new_for_test(
            Some("test".to_string()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        render(&mut reopened, 120);
        assert_eq!(reopened.list_area, env.view.list_area);
    }
}
