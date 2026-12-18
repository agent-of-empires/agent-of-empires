//! Clicks on keyboard-driven dialogs replay their key through `handle_key`, so
//! the mouse reaches the same result handling as the keyboard.

use super::*;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;

fn render(env: &mut TestEnv) -> Buffer {
    let theme = crate::tui::styles::load_theme("empire");
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            env.view.render(f, area, &theme, None);
        })
        .unwrap();
    env.view
        .acknowledge_confirmation(env.view.painted_confirmation);
    terminal.backend().buffer().clone()
}

#[test]
#[serial]
fn the_extension_offer_takes_its_own_clicks_and_hands_back_the_creation() {
    let mut env = create_test_env_with_sessions(1);
    env.view.open_new_session_dialog();
    let offer = crate::daemon::AgentExtensionOffer {
        plugin_id: "acme.omp".to_string(),
        plugin_version: "1.0.0".to_string(),
        tool: "omp".to_string(),
        display_name: "OMP".to_string(),
        targets: vec!["extensions/aoe-status.js".to_string()],
        is_update: false,
    };
    env.view.extension_install_dialog =
        Some(crate::tui::dialogs::ExtensionInstallDialog::new(&offer).opened_earlier());
    // A pending creation is what a real offer always holds; the skip must hand
    // it back to the creation flow instead of dropping it.
    env.view.pending_extension_install_data = Some(NewSessionData {
        path: "/nonexistent/project-for-the-extension-offer".to_string(),
        tool: "omp".to_string(),
        ..NewSessionData::default()
    });
    let buf = render(&mut env);
    let (x, y) = crate::tui::dialogs::test_render::find(&buf, "[Skip (Esc)]");
    assert!(env.view.handle_dialog_click(x, y));
    assert!(env.view.extension_install_dialog.is_none());
    assert!(
        env.view.pending_extension_install_data.is_none(),
        "skipping continues the creation it interrupted"
    );
}
