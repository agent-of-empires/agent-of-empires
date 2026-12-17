//! Search mode: matching, committed queries, and cursor behavior.

use super::*;

#[test]
#[serial]
fn test_search_mode_enter_keeps_matches_for_cycling() {
    let mut env = create_test_env_with_sessions(5);
    env.view.handle_key(key(KeyCode::Char('/')), None);
    env.view.handle_key(key(KeyCode::Char('s')), None);
    env.view.handle_key(key(KeyCode::Char('e')), None);
    env.view.handle_key(key(KeyCode::Char('s')), None);
    env.view.handle_key(key(KeyCode::Char('s')), None);
    env.view.handle_key(key(KeyCode::Enter), None);

    let n_matches = env.view.search_matches.len();
    assert!(
        n_matches >= 3,
        "test needs at least 3 matches for wrap coverage"
    );
    assert_eq!(env.view.search_match_index, 0);

    for expected in 1..n_matches {
        env.view.handle_key(key(KeyCode::Char('n')), None);
        assert_eq!(env.view.search_match_index, expected);
        assert_eq!(env.view.cursor, env.view.search_matches[expected]);
    }

    env.view.handle_key(key(KeyCode::Char('n')), None);
    assert_eq!(env.view.search_match_index, 0, "n wraps to first");

    // #3038: Shift+N never cycles. Even with a committed search live, it opens
    // the new-from-selection dialog and leaves the match index untouched.
    assert!(env.view.new_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('N')), None);
    assert!(
        env.view.new_dialog.is_some(),
        "Shift+N opens new-from-selection even during a committed search"
    );
    assert_eq!(
        env.view.search_match_index, 0,
        "Shift+N must not cycle the search"
    );
}

/// `d` opens the session delete dialog on a session row and the group delete options on a
/// group row.
#[test]
#[serial]
fn test_d_opens_delete_dialog_for_session_and_group() {
    let mut env = create_test_env_with_sessions(3);
    disable_delete_to_trash();
    env.view.update_selected();
    assert!(env.view.unified_delete_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert!(env.view.unified_delete_dialog.is_some());

    let mut env = create_test_env_with_groups();
    env.view.cursor = 1;
    env.view.update_selected();
    assert!(env.view.selected_group.is_some());
    assert!(env.view.group_delete_options_dialog.is_none());
    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert!(env.view.group_delete_options_dialog.is_some());
}

/// Search scores titles (case-insensitively), paths and group names without filtering the
/// list, jumps the cursor to the best match, and leaves the whole list navigable.
#[test]
#[serial]
fn test_search_matching_and_cursor() {
    let mut env = create_test_env_with_sessions(5);
    let original_len = env.view.flat_items.len();
    for (query, matches) in [
        ("session2", true),
        ("SESSION2", true),
        ("/tmp/3", true),
        ("zzzznonexistent", false),
        ("", false),
    ] {
        env.view.search_query = Input::new(query.to_string());
        env.view.update_search();
        assert_eq!(!env.view.search_matches.is_empty(), matches, "{query:?}");
        assert_eq!(env.view.flat_items.len(), original_len, "{query:?}");
    }

    env.view.search_query = Input::new("session2".to_string());
    env.view.update_search();
    let best = match &env.view.flat_items[env.view.search_matches[0]] {
        Item::Session { id, .. } => id.clone(),
        _ => panic!("best match should be a session row"),
    };
    assert!(env
        .view
        .get_instance(&best)
        .unwrap()
        .title
        .contains("session2"));

    // With default sort (Newest), session0 is the last row.
    env.view.cursor = 0;
    env.view.search_active = true;
    env.view.search_query = Input::new("session0".to_string());
    env.view.update_search();
    assert_eq!(env.view.cursor, 4);
    env.view.cursor = 0;
    for _ in 0..10 {
        env.view.move_cursor(1);
    }
    assert_eq!(
        env.view.cursor, 4,
        "cursor reaches the last row of the full list"
    );

    let mut env = create_test_env_with_groups();
    env.view.search_query = Input::new("work".to_string());
    env.view.update_search();
    assert!(!env.view.search_matches.is_empty());
}

#[test]
#[serial]
fn persist_tips_outcome_merges_seen_sets_disabled_and_updates_badge() {
    use crate::tui::dialogs::TipsOutcome;

    let mut env = create_test_env_empty();
    earn_tip(&mut env);
    let before = env.view.tips_unseen;
    assert!(before > 0);

    env.view.persist_tips_outcome(TipsOutcome {
        newly_seen: vec!["new-from-selection".to_string()],
        disabled: Some(true),
    });

    let config = crate::session::config::load_config()
        .unwrap()
        .unwrap_or_default();
    assert!(config
        .app_state
        .tips_seen
        .iter()
        .any(|s| s == "new-from-selection"));
    assert!(!config.session.show_tips);
    // Disabling tips zeroes the cached badge count.
    assert_eq!(env.view.tips_unseen, 0);
}

/// Full and compact Tips badges keep hover and click targets separate from shortcuts.
#[test]
#[serial]
fn footer_tips_badge_renders_hovers_and_opens_overlay() {
    let mut env = create_test_env_with_sessions(1);
    pin_tmux_attach();
    // A healthy runtime, so the R entry carries the Web dashboard rather than a Daemon limit.
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    earn_tip(&mut env);
    let n = env.view.tips_unseen;
    assert!(n > 0);
    let badge = format!("{n} tips");

    // Wide: the badge and even a low-priority hint (Diff) both fit.
    let wide = render_home_to_string(&mut env.view, 200, 40);
    assert!(wide.contains(&badge), "badge shows when wide\n{wide}");
    assert!(
        wide.contains("Diff"),
        "low-priority hint present when wide\n{wide}"
    );
    let rect = env
        .view
        .tips_badge_rect
        .expect("badge rect should be captured when shown");

    assert!(!env.view.tips_badge_hovered);
    assert!(env.view.handle_hover(rect.x, rect.y));
    assert!(env.view.tips_badge_hovered);
    assert!(env.view.handle_hover(0, 0));
    assert!(!env.view.tips_badge_hovered);

    assert!(env.view.tips_dialog.is_none());
    assert!(env.view.handle_tips_badge_click(rect.x, rect.y));
    assert!(
        env.view.tips_dialog.is_some(),
        "clicking the badge opens the tips overlay"
    );
    env.view.tips_dialog = None;

    // Compact Tips use their painted icon width beside the critical Enter action, at the
    // right edge of a footer too narrow for anything else.
    let thin = render_home_to_string(&mut env.view, 12, 40);
    assert!(thin.contains('\u{1f4a1}'), "compact badge survives\n{thin}");
    let compact = env.view.tips_badge_rect.expect("compact badge hit area");
    assert_eq!(
        compact.width,
        unicode_width::UnicodeWidthStr::width("\u{1f4a1}") as u16
    );
    let enter = env
        .view
        .footer_buttons
        .iter()
        .find(|(key, _)| key.code == KeyCode::Enter)
        .expect("critical Enter remains available")
        .1;
    assert!(enter.right() <= compact.x, "the badge never covers Enter");
    assert_eq!(compact.right(), 12);
    assert!(env
        .view
        .footer_button_at(enter.right() - 1, compact.y)
        .is_some());
    assert_eq!(env.view.footer_button_at(compact.x, compact.y), None);
    assert!(!env.view.handle_tips_badge_click(compact.x - 1, compact.y));
    assert!(!env.view.handle_tips_badge_click(compact.right(), compact.y));
    assert!(!env.view.handle_tips_badge_click(rect.x, rect.y));
    assert!(env.view.handle_hover(compact.right() - 1, compact.y));
    assert!(env.view.tips_badge_hovered);
    assert!(env.view.handle_hover(compact.right(), compact.y));
    assert!(!env.view.tips_badge_hovered);
    assert!(env
        .view
        .handle_tips_badge_click(compact.right() - 1, compact.y));
    assert!(env.view.tips_dialog.is_some());
    env.view.tips_dialog = None;
    assert!(
        !thin.contains("Diff"),
        "low-priority hints drop to make room for the badge\n{thin}"
    );
    render_home_to_string(&mut env.view, 12 - compact.width, 40);
    assert!(env.view.tips_badge_rect.is_none());
    assert!(!env.view.handle_tips_badge_click(compact.x, compact.y));

    env.view.tips_unseen = 0;
    let hidden = render_home_to_string(&mut env.view, 200, 40);
    assert!(
        !hidden.contains("tips"),
        "no badge when nothing is unseen\n{hidden}"
    );
    assert!(env.view.tips_badge_rect.is_none());
    assert!(!env.view.handle_tips_badge_click(compact.x, compact.y));
}

#[test]
#[serial]
fn test_reload_does_not_snap_cursor_after_enter() {
    let mut env = create_test_env_with_sessions(5);
    // Search and commit with Enter: matches stay non-empty so
    // `refresh_search_matches` fires on reload; the cursor must not snap.
    env.view.handle_key(key(KeyCode::Char('/')), None);
    env.view.handle_key(key(KeyCode::Char('s')), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(!env.view.search_active);

    // Navigate away from the search result
    env.view.cursor = 4;
    env.view.update_selected();

    // Simulate periodic reload
    env.view.reload();

    // Cursor should stay where the user put it, not snap back to best match
    assert_eq!(env.view.cursor, 4);
}
