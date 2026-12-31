//! Search mode: matching, committed queries, and cursor behavior.

use super::*;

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
