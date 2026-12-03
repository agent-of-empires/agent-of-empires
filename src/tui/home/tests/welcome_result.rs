//! What answering the first-run welcome writes and does.
use super::*;
use crate::session::config::{AttachMode, Config};
use crate::tui::dialogs::{DialogResult, Surface, WelcomeOutcome};

/// The browser pick saves install consent, hands the goal to the web setup and quits; the
/// recommended live mode never replaces an attach mode config.toml already names; Skip
/// only marks the welcome seen.
#[test]
#[serial]
fn welcome_answers_save_consent_and_route_the_first_session() {
    let outcome = |surface, allow_agent_install| {
        DialogResult::Submit(WelcomeOutcome {
            goal: "fix login".into(),
            surface,
            allow_hooks: false,
            pre_trust: false,
            allow_agent_install,
        })
    };
    let cases = [
        (None, outcome(Surface::Browser, true), AttachMode::LiveSend),
        (
            Some("[session]\ndefault_attach_mode = \"tmux\"\n"),
            outcome(Surface::Browser, false),
            AttachMode::Tmux,
        ),
        (
            Some("[session]\ndefault_attach_mode = \"tmux\"\n"),
            outcome(Surface::Terminal, false),
            AttachMode::Tmux,
        ),
        (None, DialogResult::Cancel, AttachMode::Tmux),
    ];
    for (file, result, attach) in cases {
        let (_temp, _guard) = test_home();
        if let Some(file) = file {
            let path = crate::session::get_app_dir().unwrap().join("config.toml");
            std::fs::write(path, file).unwrap();
        }
        let mut view = test_view(Some("test"));
        let case = format!("{file:?} {result:?}");
        let (browser, install) = match &result {
            DialogResult::Submit(o) => (o.surface == Surface::Browser, o.allow_agent_install),
            _ => (false, false),
        };

        let action = view.apply_welcome_result(result);

        let config = Config::load().unwrap();
        assert!(config.app_state.has_seen_welcome, "{case}");
        assert_eq!(config.session.default_attach_mode, attach, "{case}");
        assert_eq!(config.acp.allow_agent_install, install, "{case}");
        assert_eq!(matches!(action, Some(Action::Quit)), browser, "{case}");
        assert_eq!(
            view.take_browser_handoff().map(|h| h.goal),
            browser.then(|| "fix login".to_string()),
            "{case}"
        );
    }
}
