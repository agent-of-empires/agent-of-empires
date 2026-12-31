//! What answering the first-run welcome writes and does.
use super::*;
use crate::session::config::Config;
use crate::tui::dialogs::{DialogResult, Surface};

/// The browser pick hands the folder to the dashboard and quits; every answer, Skip included,
/// marks the welcome seen.
#[test]
#[serial]
fn welcome_answers_route_the_first_session() {
    for result in [
        DialogResult::Submit(Surface::Browser),
        DialogResult::Submit(Surface::Terminal),
        DialogResult::Cancel,
    ] {
        let (_temp, _guard) = test_home();
        let mut view = test_view(Some("test"));
        let case = format!("{result:?}");
        let browser = matches!(result, DialogResult::Submit(Surface::Browser));

        let action = view.apply_welcome_result(result);

        assert!(Config::load().unwrap().app_state.has_seen_welcome, "{case}");
        assert_eq!(matches!(action, Some(Action::Quit)), browser, "{case}");
        assert_eq!(view.take_browser_handoff().is_some(), browser, "{case}");
    }
}
