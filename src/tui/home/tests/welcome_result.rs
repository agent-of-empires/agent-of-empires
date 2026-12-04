//! What answering the first-run welcome writes and does.
use super::*;
use crate::session::config::Config;
use crate::tui::dialogs::{DialogResult, Surface, WelcomeOutcome};

/// The browser pick saves install consent, hands the folder to the web setup and quits; Skip
/// only marks the welcome seen.
#[test]
#[serial]
fn welcome_answers_save_consent_and_route_the_first_session() {
    let outcome = |surface, allow_agent_install| {
        DialogResult::Submit(WelcomeOutcome {
            surface,
            allow_hooks: false,
            pre_trust: false,
            allow_agent_install,
        })
    };
    let cases = [
        outcome(Surface::Browser, true),
        outcome(Surface::Terminal, false),
        DialogResult::Cancel,
    ];
    for result in cases {
        let (_temp, _guard) = test_home();
        let mut view = test_view(Some("test"));
        let case = format!("{result:?}");
        let (browser, install) = match &result {
            DialogResult::Submit(o) => (o.surface == Surface::Browser, o.allow_agent_install),
            _ => (false, false),
        };

        let action = view.apply_welcome_result(result);

        let config = Config::load().unwrap();
        assert!(config.app_state.has_seen_welcome, "{case}");
        assert_eq!(config.acp.allow_agent_install, install, "{case}");
        assert_eq!(matches!(action, Some(Action::Quit)), browser, "{case}");
        assert_eq!(view.take_browser_handoff().is_some(), browser, "{case}");
    }
}
