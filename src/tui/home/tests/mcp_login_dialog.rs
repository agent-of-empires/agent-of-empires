use super::*;
use crate::tui::home::bindings::ActionId;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn screen(env: &mut TestEnv) -> String {
    let theme = crate::tui::styles::load_theme("empire");
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            env.view.render(f, area, &theme, None);
        })
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
#[serial]
fn mcp_login_is_in_the_palette_and_says_when_the_daemon_is_unreachable() {
    let home = TempDir::new().unwrap();
    let _home = crate::session::test_support::isolate_home(home.path());
    let _env =
        crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_URL", "AOE_DAEMON_TOKEN"]);
    let mut env = create_test_env_with_sessions(1);

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "log in to an mcp".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    assert!(screen(&mut env).contains("Log in to an MCP server"));
    env.view.handle_key(key(KeyCode::Esc), None);

    env.view.run_action(ActionId::McpLogin, None);
    env.view
        .mcp_login_dialog
        .as_mut()
        .unwrap()
        .settle_for_test();
    assert!(screen(&mut env).contains("Could not reach the daemon."));
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.mcp_login_dialog.is_none());
}
