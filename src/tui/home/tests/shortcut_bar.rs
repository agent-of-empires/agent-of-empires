use super::*;
use crate::session::config::{update_app_state, update_config, AppStateConfig};
use crate::tips::SHORTCUT_BAR_TIP_ID;
use crate::tui::home::live_send::{parse_chord, parse_chord_list, LiveSendState, LiveSendTarget};

fn live_state() -> LiveSendState {
    LiveSendState {
        session_id: Some("unused".into()),
        title: "session".into(),
        tmux_name: "unused".into(),
        target: LiveSendTarget::Agent,
        exit_chords: parse_chord_list("C-q"),
        leader: parse_chord("C-Space"),
    }
}

#[test]
#[serial]
fn hidden_bar_preserves_temporary_feedback_and_keyboard_actions() {
    let mut env = create_test_env_with_sessions(2);
    env.view.show_shortcut_bar = false;
    env.view.flash_status("Copied selection");
    let screen = render_home_to_string(&mut env.view, 120, 24);
    assert!(screen.contains("Copied selection"));
    assert_eq!(env.view.preview_outer_area.bottom(), 23);
    env.view.status_flash.as_mut().unwrap().until = Some(std::time::Instant::now());
    assert!(env.view.expire_status_flash());
    render_home_to_string(&mut env.view, 120, 24);
    assert_eq!(env.view.preview_outer_area.bottom(), 24);

    env.view.handle_key(key(KeyCode::Char('?')), None);
    assert!(env.view.show_help);
    env.view.handle_key(key(KeyCode::Esc), None);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.command_palette.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);
    env.view.open_tips_dialog();
    assert!(env.view.tips_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);

    env.view.live_send = Some(live_state());
    env.view.live_send_pending_leader = true;
    let screen = render_home_to_string(&mut env.view, 120, 24);
    assert!(screen.contains("k palette"));
    env.view.live_send_pending_leader = false;
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.live_send.is_none());
}

#[test]
#[serial]
fn shortcut_bar_setting_reloads_and_is_global_across_profiles() {
    let mut env = create_test_env_empty();
    assert!(env.view.show_shortcut_bar);
    let profile_dir = crate::session::get_app_dir().unwrap().join("profiles/test");
    std::fs::write(
        profile_dir.join("config.toml"),
        "[session]\nshow_shortcut_bar = true\n",
    )
    .unwrap();
    update_config(|config| config.session.show_shortcut_bar = false).unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    assert!(!env.view.show_shortcut_bar);
    assert!(!test_view(Some("test")).show_shortcut_bar);
    seed_profile("other", &[]);
    assert!(!test_view(Some("other")).show_shortcut_bar);
    update_config(|config| config.session.show_shortcut_bar = true).unwrap();
    env.view.try_refresh_from_config_watcher().unwrap();
    assert!(env.view.show_shortcut_bar);
}

#[test]
#[serial]
fn shortcut_bar_tip_waits_for_idle_and_persists_seen_state() {
    let mut env = create_test_env_empty();
    update_app_state(|state| state.sessions_created = 30).unwrap();
    env.view.refresh_shortcut_bar_tip();
    assert!(!env.view.try_present_shortcut_bar_tip());
    crate::tips::record_session_creations(1);
    env.view.reload();
    assert_eq!(
        env.view.pending_tip_pop.map(|tip| tip.id),
        Some(SHORTCUT_BAR_TIP_ID)
    );
    for picker_key in ['g', 'o'] {
        env.view.handle_key(key(KeyCode::Char(picker_key)), None);
        assert!(env.view.group_picker_dialog.is_some() || env.view.sort_picker_dialog.is_some());
        assert!(!env.view.try_present_shortcut_bar_tip());
        env.view.handle_key(key(KeyCode::Esc), None);
        assert!(env.view.group_picker_dialog.is_none());
        assert!(env.view.sort_picker_dialog.is_none());
    }
    env.view.show_help = true;
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.show_help = false;
    env.view.search_active = true;
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.search_active = false;
    env.view.live_send = Some(live_state());
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.live_send = None;
    let mut structured =
        crate::tui::structured_view::embedded::EmbeddedView::offline_for_test("test", None);
    structured.activate();
    env.view.structured_preview = Some(structured);
    assert!(!env.view.try_present_shortcut_bar_tip());
    env.view.structured_preview.as_mut().unwrap().deactivate();

    // A queued tip must not swallow the key that opens another action.
    env.view.handle_key(key(KeyCode::Char('?')), None);
    assert!(env.view.show_help);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.try_present_shortcut_bar_tip());
    let screen = render_home_to_string(&mut env.view, 120, 28);
    assert!(screen.contains("More room for your sessions"));
    assert!(env.view.show_shortcut_bar);
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(AppStateConfig::load()
        .unwrap()
        .tips_seen
        .iter()
        .any(|id| id == SHORTCUT_BAR_TIP_ID));
    env.view.reload();
    assert!(!env.view.try_present_shortcut_bar_tip());
    let mut restarted = test_view(Some("test"));
    assert!(!restarted.try_present_shortcut_bar_tip());
}
