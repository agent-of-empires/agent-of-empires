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
