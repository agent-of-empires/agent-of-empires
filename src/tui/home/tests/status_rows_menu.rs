//! Status updates, row decoration, and the context menu.

use super::*;

/// Paste over a group header must stash to `pending_paste`, never open a compose dialog
/// targeted at "the first running session": the old fallback fired whenever
/// `selected_session` was None and silently misrouted dictation across groups.
#[test]
#[serial]
fn paste_on_group_header_stashes_instead_of_misrouting() {
    let mut env = create_test_env_with_groups();

    // Find the cursor index of the first group header in flat_items.
    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { .. }))
        .expect("fixture should produce at least one group header");
    env.view.cursor = group_idx;
    env.view.update_selected();

    // Cursor on a group sets selected_session to None.
    assert!(
        env.view.selected_session.is_none(),
        "cursor on a group header must clear selected_session"
    );

    env.view
        .handle_paste("voice dictation that must not misroute");

    assert!(
        env.view.send_message_dialog.is_none(),
        "paste over a group must NOT open a compose dialog against an unrelated session"
    );
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("voice dictation that must not misroute"),
        "paste over a group must stash to pending_paste"
    );
}

/// Trashing a session hides it from the active list and surfaces it under
/// the synthetic Trash section; the shelve/unshelve key (`z`) restores it.
#[tokio::test]
#[serial]
async fn trash_then_restore_round_trip() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    // Keep the Trash section expanded so the trashed row stays reachable.
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    assert!(!env.view.instance_at(0).is_trashed());

    super::pickers_groups_sort::settle_trash(&state, &mut env.view, &id).await;
    assert!(
        env.view.get_instance(&id).unwrap().is_trashed(),
        "session must be trashed"
    );

    // The Trash section header is present, and the trashed row is not in the
    // active flow (it renders under that header).
    let items = env.view.build_flat_items();
    assert!(
        items.iter().any(|it| matches!(
            it,
            Item::Group { path, .. } if crate::session::is_trash_section_path(path)
        )),
        "Trash section header must be present after trashing"
    );

    // Restore via the shelve/unshelve key.
    env.view.select_session_by_id(&id);
    super::pickers_groups_sort::settle_restore(&state, &mut env.view, &id).await;
    assert!(
        !env.view.get_instance(&id).unwrap().is_trashed(),
        "session must be restored out of trash"
    );
}

/// A daemon trash whose worktree move landed degraded reaches the TUI runtime dialog.
#[tokio::test]
#[serial]
async fn trash_relocation_warning_reaches_the_dialog() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.instance_at(0).id.clone();
    let mut respond = env.view.session_feed.request_driver_for_test();
    env.view.trash_session_by_id(&id);
    let (status, headers, value) = request_with_headers(
        &state,
        "POST",
        &format!("/api/sessions/{id}/trash"),
        serde_json::json!({"kill_pane":true}),
    )
    .await;
    assert!(status.is_success(), "{status}: {value}");
    let mut outcome: crate::daemon::TrashOutcome =
        serde_json::from_value(value["outcome"].clone()).unwrap();
    outcome.relocation = crate::daemon::TrashRelocationOutcome::Relocated {
        warning: Some("submodule x is not repointed".to_string()),
    };
    let receipt = crate::daemon::MutationReceipt {
        cursor: super::pickers_groups_sort::receipt_cursor(&headers),
        outcome,
    };
    assert!(respond(Ok(
        crate::tui::session_feed::SessionCommandOutcome::Trashed(receipt)
    ))
    .is_some());
    env.view.apply_session_feed();
    apply_published(&mut env.view, &state).await;
    let dialog = env.view.info_dialog.as_ref().expect("runtime dialog");
    assert!(dialog.message().contains("submodule x is not repointed"));
}

/// A plain session's no-relocation teardown releases its durable Trash reservation
/// before the worker publishes completion.
#[tokio::test]
#[serial]
async fn trash_teardown_release_clears_durable_claim() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::settle_trash(&state, &mut env.view, &id).await;
    let row = Storage::new_unwatched("test")
        .unwrap()
        .load()
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.is_trashed());
    assert!(row.lifecycle_generation > 0);
    assert_eq!(row.lifecycle_reservation, None);
    assert!(env.view.get_instance(&id).unwrap().is_trashed());
}

/// The Trash and Archived sections render in the pinned shelf. Right-clicking their synthetic
/// headers opens bulk menus, not a real group's Rename/Delete: Trash offers Empty Trash, Archived
/// has no destructive action. The Trash header shows its type glyph and count, and the sort
/// indicator is not duplicated on the shelf divider.
#[test]
#[serial]
fn right_click_trash_header_shows_bulk_menu() {
    // Trash header menu.
    {
        let mut env = create_test_env_with_sessions(2);
        env.view.trashed_section_collapsed = false;
        let id = env.view.instance_at(0).id.clone();
        super::pickers_groups_sort::fixture_trash(&mut env.view, &id);

        let header_idx = env
            .view
            .flat_items
            .iter()
            .position(|it| {
                matches!(it, Item::Group { path, .. }
                    if crate::session::is_trash_section_path(path))
            })
            .expect("Trash header must render");
        render_geometry(&mut env.view);
        let row = shelf_row_for_idx(&env.view, header_idx);
        assert!(env.view.handle_right_click(5, row));

        let labels: Vec<&str> = env
            .view
            .context_menu
            .as_ref()
            .unwrap()
            .items_for_test()
            .iter()
            .map(|(_, l)| l.as_str())
            .collect();
        assert_eq!(labels, vec!["Empty Trash", "Restore All", "Collapse"]);
    }
    // Archived header menu.
    {
        let mut env = create_test_env_with_sessions(2);
        env.view.archived_section_collapsed = false;
        env.view.cursor = 0;
        env.view.update_selected();
        with_canonical_archive(&mut env, |env| {
            env.view.toggle_archive_at_cursor().unwrap();
        });

        let header_idx = env
            .view
            .flat_items
            .iter()
            .position(|it| {
                matches!(it, Item::Group { path, .. }
                    if crate::session::is_archived_section_path(path))
            })
            .expect("Archived header must render");
        render_geometry(&mut env.view);
        let row = shelf_row_for_idx(&env.view, header_idx);
        assert!(env.view.handle_right_click(5, row));

        let labels: Vec<&str> = env
            .view
            .context_menu
            .as_ref()
            .unwrap()
            .items_for_test()
            .iter()
            .map(|(_, l)| l.as_str())
            .collect();
        assert_eq!(labels, vec!["Restore All", "Collapse"]);
    }
    // Trash shelf rendering.
    {
        use crate::tui::styles::load_theme;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut env = create_test_env_with_sessions(2);
        env.view.trashed_section_collapsed = false;
        let id = env.view.instance_at(0).id.clone();
        super::pickers_groups_sort::fixture_trash(&mut env.view, &id);

        let theme = load_theme("empire");
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                env.view.render(f, area, &theme, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }

        assert!(
            screen.contains(crate::tui::home::ICON_TRASH_SECTION),
            "shelf must show the Trash type glyph"
        );
        assert!(
            screen.contains("Trash (1)"),
            "shelf must show the Trash count"
        );
        assert!(
            !screen.contains("sort:"),
            "the shelf divider must not duplicate the header's sort indicator"
        );
        assert!(
            env.view.shelf_inner_area.height > 0,
            "a shelf rect must be populated when trash is present"
        );
    }
}

/// `d` on the Trash header and the palette's "Empty trash" both open the empty-trash
/// confirm, which ignores `session.confirm_delete` because the purge is irreversible.
#[test]
#[serial]
fn trash_header_d_and_palette_open_empty_trash_confirm() {
    for via_palette in [false, true] {
        let mut env = create_test_env_with_sessions(2);
        disable_confirm_delete();
        env.view.trashed_section_collapsed = false;
        let id = env.view.instance_at(0).id.clone();
        super::pickers_groups_sort::fixture_trash(&mut env.view, &id);

        if via_palette {
            env.view.handle_key(
                KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
                None,
            );
            for ch in "empty trash".chars() {
                env.view.handle_key(key(KeyCode::Char(ch)), None);
            }
            env.view.handle_key(key(KeyCode::Enter), None);
        } else {
            env.view.cursor = env
                .view
                .flat_items
                .iter()
                .position(|it| {
                    matches!(it, Item::Group { path, .. }
                        if crate::session::is_trash_section_path(path))
                })
                .expect("Trash header must render");
            env.view.update_selected();
            env.view.handle_key(key(KeyCode::Char('d')), None);
        }

        assert_eq!(
            env.view.confirm_dialog.as_ref().map(|d| d.action()),
            Some("empty_trash"),
            "via_palette={via_palette}"
        );
        assert!(
            env.view.get_instance(&id).unwrap().is_trashed(),
            "nothing is purged before the confirm, via_palette={via_palette}"
        );
    }
}

/// Escalation comes from canonical failure markers and remains bound to the selected trash
/// lifecycle. Peer restores and held lifecycle locks never become a local drop fallback.
#[tokio::test]
#[serial]
async fn empty_trash_escalates_a_row_that_keeps_failing() {
    use crate::daemon::{DeleteSessionBody, MutationReceipt};
    use crate::tui::session_feed::{SessionCommandOutcome, SessionRequest};
    for peer in ["idle", "restores", "holds_lock"] {
        let mut env = create_test_env_with_sessions(2);
        let id = env.view.instance_at(0).id.clone();
        let storage = Storage::new_unwatched("test").unwrap();
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.worktree_info = Some(crate::session::WorktreeInfo {
                    branch: "gone".into(),
                    main_repo_path: "/nonexistent/aoe-test-repo".into(),
                    managed_by_aoe: true,
                    created_at: crate::time::Timestamp::now(),
                    base_branch: None,
                });
                row.trash();
                Ok(())
            })
            .unwrap();
        let state = native_state(&["test"]).await;
        apply_published(&mut env.view, &state).await;
        let mut respond = env.view.session_feed.request_driver_for_test();
        for round in 0..3 {
            if round > 0 {
                env.view.handle_key(key(KeyCode::Esc), None);
                assert!(env.view.info_dialog.is_none());
            }
            let row = env.view.session_feed.applied_session(&id).unwrap();
            assert_eq!(
                row.failed_purge_forced,
                match round {
                    0 => None,
                    1 => Some(false),
                    _ => Some(true),
                }
            );
            let body = DeleteSessionBody {
                expected_trash: true,
                expected_trashed_at: Some(
                    crate::time::Timestamp::parse_rfc3339(row.trashed_at.as_ref().unwrap())
                        .unwrap(),
                ),
                expected_generation: Some(row.lifecycle_generation),
                expected_trash_lifecycle_id: row.trash_lifecycle_id.clone(),
                use_cleanup_defaults: true,
                force_failed: round == 1,
                drop_failed: round == 2,
                ..Default::default()
            };
            env.view.prompt_empty_trash();
            let dialog = env.view.confirm_dialog.as_mut().unwrap();
            assert_eq!(
                dialog.checkbox_labels_for_test().len(),
                usize::from(round > 0)
            );
            if round > 0 {
                dialog.handle_key(key(KeyCode::Down));
                dialog.handle_key(key(KeyCode::Char(' ')));
            }
            render_geometry(&mut env.view);
            let before = payload_bytes("test");
            let lock = (round == 2 && peer == "holds_lock")
                .then(|| storage.acquire_instance_lifecycle_lock(&id).unwrap());
            if round == 2 && peer == "restores" {
                let (status, _, _) = request_with_headers(
                    &state,
                    "POST",
                    &format!("/api/sessions/{id}/restore"),
                    serde_json::json!({}),
                )
                .await;
                assert!(status.is_success());
            }
            env.view.handle_key(key(KeyCode::Char('y')), None);
            assert!(env.view.get_instance(&id).unwrap().is_trashed());
            if peer != "restores" || round != 2 {
                assert_eq!(payload_bytes("test"), before);
            }
            env.view.prompt_empty_trash();
            assert!(env
                .view
                .confirm_dialog
                .as_ref()
                .unwrap()
                .checkbox_labels_for_test()
                .is_empty());
            env.view.confirm_dialog = None;
            let request_state = state.clone();
            let path = format!("/api/sessions/{id}");
            let wire = serde_json::to_value(&body).unwrap();
            let work = tokio::spawn(async move {
                request_with_headers(&request_state, "DELETE", &path, wire).await
            });
            if lock.is_some() {
                tokio::task::yield_now().await;
                assert!(!work.is_finished(), "the held lock cannot complete a drop");
                assert!(env.view.get_instance(&id).unwrap().is_trashed());
            }
            drop(lock);
            let (status, headers, value) = work.await.unwrap();
            let result = if status.is_success() {
                Ok(SessionCommandOutcome::Purged(MutationReceipt {
                    cursor: super::pickers_groups_sort::receipt_cursor(&headers),
                    outcome: serde_json::from_value(value).unwrap(),
                }))
            } else {
                assert!(status.is_client_error());
                Err(value.to_string())
            };
            let (submitted, request) = respond(result).unwrap();
            assert_eq!(submitted, id);
            let SessionRequest::Purge(captured) = request else {
                panic!("expected purge");
            };
            assert_eq!(
                serde_json::to_value(captured).unwrap(),
                serde_json::to_value(&body).unwrap()
            );
            env.view.apply_session_feed();
            assert!(
                env.view.get_instance(&id).is_some(),
                "ACK does not remove a row before publication"
            );
            apply_published(&mut env.view, &state).await;
            if round == 2 {
                if peer == "restores" {
                    assert!(!env.view.get_instance(&id).unwrap().is_trashed());
                } else {
                    assert!(env.view.get_instance(&id).is_none());
                }
            }
        }
    }
}

#[tokio::test]
#[serial]
async fn captured_trash_purge_keeps_a_peer_restored_or_retrashed_row() {
    use crate::daemon::PurgeOutcome;
    use crate::tui::session_feed::SessionRequest;
    for retrash in [false, true] {
        let mut env = create_test_env_with_sessions(1);
        let id = env.view.instance_at(0).id.clone();
        let storage = Storage::new_unwatched("test").unwrap();
        storage
            .update(|rows, _| {
                rows.iter_mut().find(|row| row.id == id).unwrap().trash();
                Ok(())
            })
            .unwrap();
        let state = native_state(&["test"]).await;
        apply_published(&mut env.view, &state).await;
        env.view.selected_session = Some(id.clone());
        env.view.view_mode = ViewMode::Terminal;
        let mut requests = env.view.session_feed.request_driver_for_test();
        env.view.open_delete_for_selected();
        render_geometry(&mut env.view);
        env.view
            .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), None);
        let (_, SessionRequest::Purge(body)) =
            requests(Err("capture before peer restore".into())).unwrap()
        else {
            panic!("expected captured purge");
        };
        assert!(body.expected_trash);
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.untrash();
                if retrash {
                    row.trash();
                }
                Ok(())
            })
            .unwrap();
        let before = payload_bytes("test");
        let (status, value) = request(
            &state,
            "DELETE",
            &format!("/api/sessions/{id}"),
            serde_json::to_value(body).unwrap(),
        )
        .await;
        assert!(status.is_success(), "{status}: {value}");
        assert!(matches!(
            serde_json::from_value::<PurgeOutcome>(value).unwrap(),
            PurgeOutcome::Kept {
                teardown_started: false,
                ..
            }
        ));
        assert_eq!(payload_bytes("test"), before, "retrash={retrash}");
    }
}

/// Canonical failure history and stale removal consent are invalidated by a new UUID,
/// even when a peer restore/re-trash reuses both the timestamp and generation.
#[tokio::test]
#[serial]
async fn failed_purge_retry_identity_survives_storage_and_rejects_peer_retrash() {
    use crate::daemon::DeleteSessionBody;
    use crate::tui::session_feed::SessionRequest;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    let storage = Storage::new_unwatched("test").unwrap();
    storage
        .update(|instances, _| {
            let row = instances.iter_mut().find(|row| row.id == id).unwrap();
            row.trash();
            row.record_failed_purge(true);
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let mut respond = env.view.session_feed.request_driver_for_test();
    let requested = env.view.get_instance(&id).unwrap().clone();
    assert_eq!(
        env.view
            .session_feed
            .applied_session(&id)
            .unwrap()
            .failed_purge_forced,
        Some(true)
    );
    assert!(env.view.session_feed.can_submit(&id));
    assert!(requested.trash_lifecycle_id.is_some());
    assert_eq!(env.view.failed_delete_forced(&requested), Some(true));
    let body = DeleteSessionBody {
        expected_trash: true,
        expected_trashed_at: requested.trashed_at,
        expected_generation: Some(requested.lifecycle_generation),
        expected_trash_lifecycle_id: requested.trash_lifecycle_id.clone(),
        use_cleanup_defaults: true,
        drop_failed: true,
        ..Default::default()
    };
    env.view.empty_trash_all(false, true);
    assert_eq!(env.view.failed_delete_forced(&requested), None);
    storage
        .update(|instances, _| {
            let peer = instances.iter_mut().find(|row| row.id == id).unwrap();
            peer.untrash();
            peer.trash();
            peer.trashed_at = requested.trashed_at;
            peer.lifecycle_generation = requested.lifecycle_generation;
            // A stale durable marker must not authorize this newly identified lifecycle.
            peer.failed_purge = requested.failed_purge.clone();
            Ok(())
        })
        .unwrap();
    let peer_state = native_state(&["test"]).await;
    let before = payload_bytes("test");
    let (status, _, value) = request_with_headers(
        &peer_state,
        "DELETE",
        &format!("/api/sessions/{id}"),
        serde_json::to_value(&body).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(
        payload_bytes("test"),
        before,
        "stale consent must not write storage"
    );
    let (submitted, request) = respond(Err(value.to_string())).unwrap();
    assert_eq!(submitted, id);
    let SessionRequest::Purge(captured) = request else {
        panic!("expected native purge");
    };
    assert_eq!(
        serde_json::to_value(captured).unwrap(),
        serde_json::to_value(&body).unwrap()
    );
    env.view.apply_session_feed();
    assert_eq!(
        env.view.get_instance(&id).unwrap().trash_lifecycle_id,
        requested.trash_lifecycle_id,
        "a rejected ACK cannot project peer metadata before a snapshot"
    );
    apply_published(&mut env.view, &peer_state).await;
    assert!(env.view.session_feed.can_submit(&id));
    assert_eq!(
        env.view
            .session_feed
            .applied_session(&id)
            .unwrap()
            .failed_purge_forced,
        None
    );
    let current = env.view.get_instance(&id).unwrap();
    assert_eq!(current.trashed_at, requested.trashed_at);
    assert_eq!(current.lifecycle_generation, requested.lifecycle_generation);
    assert_ne!(current.trash_lifecycle_id, requested.trash_lifecycle_id);
    assert_eq!(env.view.failed_delete_forced(current), None);
    env.view.prompt_empty_trash();
    assert!(env
        .view
        .confirm_dialog
        .as_ref()
        .unwrap()
        .checkbox_labels_for_test()
        .is_empty());
}

/// Shelf bulk actions submit daemon mutations after confirmation. Receipts leave the
/// displayed rows unchanged until publication; restore actions untrash or unarchive
/// every row of their section.
#[tokio::test]
#[serial]
async fn empty_trash_confirm_purges_every_trashed_row() {
    use crate::tui::session_feed::{SessionCommandOutcome, SessionRequest};
    for purge in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut a = Instance::new("trash-a", "/tmp/trash-a");
        a.trash();
        let mut b = Instance::new("trash-b", "/tmp/trash-b");
        b.trash();
        let active = Instance::new("active", "/tmp/active");
        let active_id = active.id.clone();
        let mut ids = vec![a.id.clone(), b.id.clone()];
        ids.sort();
        crate::server::test_support::seed_instances_on_disk_for_test("bulk", vec![a, b, active]);
        let state = native_state(&["bulk"]).await;
        let mut view = HomeView::new_for_test(
            Some("bulk".into()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        apply_published(&mut view, &state).await;
        let before = payload_bytes("bulk");
        let mut respond = view.session_feed.request_driver_for_test();
        if purge {
            view.prompt_empty_trash();
            assert_eq!(
                view.confirm_dialog.as_ref().unwrap().action(),
                "empty_trash"
            );
            render_geometry(&mut view);
            view.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), None);
        } else {
            view.restore_all_from_trash();
        }
        assert_eq!(payload_bytes("bulk"), before);
        assert!(ids
            .iter()
            .all(|id| view.get_instance(id).unwrap().is_trashed()));
        for id in &ids {
            let (method, path, body) = if purge {
                (
                    "DELETE",
                    format!("/api/sessions/{id}"),
                    serde_json::to_value(crate::daemon::DeleteSessionBody {
                        expected_trash: true,
                        use_cleanup_defaults: true,
                        expected_trashed_at: Some(
                            crate::time::Timestamp::parse_rfc3339(
                                view.session_feed
                                    .applied_session(id)
                                    .unwrap()
                                    .trashed_at
                                    .as_ref()
                                    .unwrap(),
                            )
                            .unwrap(),
                        ),
                        expected_generation: Some(
                            view.session_feed
                                .applied_session(id)
                                .unwrap()
                                .lifecycle_generation,
                        ),
                        expected_trash_lifecycle_id: view
                            .session_feed
                            .applied_session(id)
                            .unwrap()
                            .trash_lifecycle_id
                            .clone(),
                        ..Default::default()
                    })
                    .unwrap(),
                )
            } else {
                (
                    "POST",
                    format!("/api/sessions/{id}/restore"),
                    serde_json::json!({}),
                )
            };
            let (status, headers, value) =
                request_with_headers(&state, method, &path, body.clone()).await;
            assert!(status.is_success(), "{status}: {value}");
            let cursor = super::pickers_groups_sort::receipt_cursor(&headers);
            let outcome = if purge {
                SessionCommandOutcome::Purged(crate::daemon::MutationReceipt {
                    cursor,
                    outcome: serde_json::from_value(value).unwrap(),
                })
            } else {
                SessionCommandOutcome::Restored(crate::daemon::MutationReceipt {
                    cursor,
                    outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
                })
            };
            let (submitted, request) = respond(Ok(outcome)).unwrap();
            assert_eq!(&submitted, id);
            if purge {
                let SessionRequest::Purge(captured) = request else {
                    panic!("expected native purge");
                };
                assert_eq!(serde_json::to_value(captured).unwrap(), body);
            } else {
                assert!(matches!(request, SessionRequest::Restore));
            }
        }
        view.apply_session_feed();
        assert!(ids
            .iter()
            .all(|id| view.get_instance(id).unwrap().is_trashed()));
        apply_published(&mut view, &state).await;
        let stored = crate::server::test_support::load_instances_from_disk_for_test("bulk");
        assert!(stored
            .iter()
            .any(|row| row.id == active_id && !row.is_trashed()));
        for id in &ids {
            if purge {
                assert!(!stored.iter().any(|row| &row.id == id));
                assert!(view.get_instance(id).is_none());
            } else {
                assert!(!stored
                    .iter()
                    .find(|row| &row.id == id)
                    .unwrap()
                    .is_trashed());
                assert!(!view.get_instance(id).unwrap().is_trashed());
            }
        }
        view.prompt_empty_trash();
        assert!(view.confirm_dialog.is_none());
        assert!(view.info_dialog.is_some());
    }
    // Archived Restore All uses real mutation receipts and leaves active rows untouched.
    let _home = crate::session::test_support::isolate_app_dir();
    let mut a = Instance::new("archived-a", "/tmp/archived-a");
    a.archive();
    let mut b = Instance::new("archived-b", "/tmp/archived-b");
    b.archive();
    let active = Instance::new("active", "/tmp/active");
    let mut ids = vec![a.id.clone(), b.id.clone()];
    ids.sort();
    crate::server::test_support::seed_instances_on_disk_for_test("bulk", vec![a, b, active]);
    let state = native_state(&["bulk"]).await;
    let mut view = HomeView::new_for_test(
        Some("bulk".into()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    apply_published(&mut view, &state).await;
    let before = payload_bytes("bulk");
    let mut respond = view.session_feed.command_driver_for_test();
    view.unarchive_all();
    assert_eq!(payload_bytes("bulk"), before);
    for id in &ids {
        let (status, headers, value) = request_with_headers(
            &state,
            "PATCH",
            &format!("/api/sessions/{id}/archive"),
            serde_json::json!({"archived":false}),
        )
        .await;
        assert!(status.is_success(), "{status}: {value}");
        respond(Ok(super::pickers_groups_sort::receipt_cursor(&headers))).unwrap();
    }
    view.apply_session_feed();
    assert_eq!(view.instances().filter(|row| row.is_archived()).count(), 2);
    apply_published(&mut view, &state).await;
    assert!(view.instances().all(|row| !row.is_archived()));
    assert!(
        crate::server::test_support::load_instances_from_disk_for_test("bulk")
            .iter()
            .all(|row| !row.is_archived())
    );
}

/// A trashed row whose permanent delete failed carries `Status::Error` +
/// `last_error` (set by `apply_deletion_results`). The preview must surface
/// that failure instead of the calm "Trash" placeholder, and the shelf row
/// must show the error glyph instead of the uniform muted one.
#[test]
#[serial]
fn trashed_preview_surfaces_delete_failure() {
    use crate::session::Status;
    let mut env = create_test_env_with_sessions(2);
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::fixture_trash(&mut env.view, &id);
    env.view.select_session_by_id(&id);

    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Error;
        inst.last_error
            .set("worktree removal failed: directory locked".to_string());
    });

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        screen.contains("worktree removal failed"),
        "a failed delete's error must show in the trashed preview.\n{screen}"
    );
    assert!(
        screen.contains(crate::tui::home::ICON_ERROR),
        "the shelf row must show the error glyph after a failed delete.\n{screen}"
    );
}

/// Restart (`e`) on an archived or trashed row is intentionally refused, but
/// the refusal must be visible: an info dialog, not a silent no-op.
#[test]
#[serial]
fn restart_on_trashed_row_surfaces_refusal() {
    let mut env = create_test_env_with_sessions(2);
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::fixture_trash(&mut env.view, &id);
    env.view.select_session_by_id(&id);

    env.view
        .restart_selected_session(None, None, None, None)
        .unwrap();
    assert!(
        env.view.info_dialog.is_some(),
        "restarting a trashed row must explain why nothing happened"
    );
}

/// While a trashed row's permanent delete is in flight (`Status::Deleting`),
/// restart must stay a silent drop: the "press z to restore it first" dialog
/// would race the purge (same rationale as the Deleting preview body, which
/// drops the restore/delete hints).
#[test]
#[serial]
fn restart_on_deleting_trashed_row_stays_silent() {
    use crate::session::Status;
    let mut env = create_test_env_with_sessions(2);
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::fixture_trash(&mut env.view, &id);
    env.view.select_session_by_id(&id);
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Deleting;
    });

    env.view
        .restart_selected_session(None, None, None, None)
        .unwrap();
    assert!(
        env.view.info_dialog.is_none(),
        "a mid-purge row must not get a restore hint that races the delete"
    );
}

/// The default gesture: `d` opens the confirm dialog and a second `d` accepts
/// it, trashing the session both in memory and on disk. See #3364.
#[tokio::test]
#[serial]
async fn d_then_d_confirms_the_trash_and_persists_the_marker() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.selected_session.clone().unwrap();

    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert!(
        !env.view.get_instance(&id).unwrap().is_trashed(),
        "the first d must only open the dialog"
    );
    let generation = env.view.get_instance(&id).unwrap().lifecycle_generation;
    let expected_epoch = env.view.session_feed.applied_epoch().unwrap().to_owned();
    super::pickers_groups_sort::settle_row_command(
        &state,
        &mut env.view,
        &id,
        crate::tui::session_feed::SessionRequest::Trash {
            body: crate::daemon::TrashSessionBody {
                kill_pane: true,
                expected_generation: Some(generation),
                expected_profile: Some("test".into()),
            },
            expected_epoch,
        },
        |view| {
            view.handle_key(key(KeyCode::Char('d')), None);
            Ok(())
        },
    )
    .await
    .unwrap();

    assert!(
        env.view.confirm_dialog.is_none(),
        "the confirming d must close the dialog"
    );
    assert!(
        env.view.get_instance(&id).unwrap().is_trashed(),
        "a confirmed delete with default trash-first config must mark the row trashed in memory"
    );
    assert!(
        env.view.unified_delete_dialog.is_none(),
        "trash-first d must not open the permanent-delete dialog"
    );
    let disk_row = Storage::new_unwatched("test")
        .unwrap()
        .load()
        .unwrap()
        .into_iter()
        .find(|inst| inst.id == id)
        .expect("disk row present");
    assert!(
        disk_row.is_trashed(),
        "confirming must persist trashed_at so a storage refresh cannot resurrect a killed session"
    );
}

/// Cancelling the `session.confirm_delete` dialog leaves the session untouched
/// and clears the pending target. See #2583.
#[test]
#[serial]
fn confirm_delete_dialog_cancel_leaves_session() {
    let mut env = create_test_env_with_sessions(2);
    let id = env.view.selected_session.clone().unwrap();

    env.view.handle_key(key(KeyCode::Char('d')), None);
    assert!(env.view.confirm_dialog.is_some());

    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(
        env.view.confirm_dialog.is_none(),
        "Esc must dismiss the confirm dialog"
    );
    assert!(
        !env.view.get_instance(&id).unwrap().is_trashed(),
        "cancelling the confirm dialog must not trash the session"
    );
    assert!(
        env.view.pending_trash_session.is_none(),
        "cancelling must clear the pending trash target"
    );
}

/// The sidebar header's `web ↗` link shows only while the dashboard is served and the runtime
/// is connected, and never names the URL: not in the text, nor as an OSC 8 target a terminal
/// shows on hover. A title too long to share the row keeps the row; the link drops.
#[test]
#[serial]
fn web_link_shows_only_for_a_served_dashboard_and_yields_to_the_title() {
    use crate::session::config::GroupByMode;
    use crate::tui::session_feed::SidebarSource;
    let url = "http://127.0.0.1:8080/?token=secret";
    let link = "web \u{2197}";
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    // (running, url, connected, shown)
    for (running, has_url, connected, shown) in [
        (true, true, true, true),
        (false, true, true, false),
        (true, false, true, false),
        (true, true, false, false),
    ] {
        let case = format!("running={running} url={has_url} connected={connected}");
        env.view.serve_running = running;
        env.view.serve_url = has_url.then(|| url.to_owned());
        let source = if connected {
            SidebarSource::Daemon
        } else {
            SidebarSource::Disconnected
        };
        env.view.set_sidebar_source(source, None);
        let screen = render_home_to_string(&mut env.view, 160, 12);
        let top = screen.lines().next().unwrap_or_default();
        assert_eq!(top.contains(link), shown, "{case}\n{screen}");
        assert_eq!(env.view.web_link_rect.is_some(), shown, "{case}");
        assert!(!screen.contains("secret"), "{case}\n{screen}");
        assert!(
            env.view.hyperlink_cells.lock().unwrap().is_empty(),
            "{case}: no OSC 8 target"
        );
    }

    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.group_by = GroupByMode::Group;
    env.view.list_width = 18;
    let top = |env: &mut TestEnv, url: Option<&str>| {
        env.view.serve_url = url.map(str::to_owned);
        let screen = render_home_to_string(&mut env.view, 160, 12);
        screen.lines().next().unwrap_or_default().to_owned()
    };
    let without = top(&mut env, None);
    assert_eq!(top(&mut env, Some(url)), without, "the title keeps its row");
    assert!(env.view.web_link_rect.is_none());
}

/// Clicking the link, or picking "Open web dashboard" in the palette, opens the probed URL
/// through `open_url` and flashes without the token. A click beside it opens nothing.
#[test]
#[serial]
fn web_link_click_and_palette_entry_open_the_dashboard() {
    use crate::tui::session_feed::SidebarSource;
    let url = "http://127.0.0.1:8080/?token=secret";
    let dir = tempfile::tempdir().unwrap();
    let opened = dir.path().join("opened.txt");
    let _env = crate::session::test_support::EnvGuard::set(&[("AOE_OPEN_URL_TO", &opened)]);
    let read = || std::fs::read_to_string(&opened).unwrap_or_default();
    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.serve_url = Some(url.to_owned());
    render_home_to_string(&mut env.view, 160, 12);

    let rect = env.view.web_link_rect.expect("link drawn");
    assert!(!env.view.handle_web_link_click(rect.x - 1, rect.y));
    assert_eq!(read(), "");
    assert!(env.view.handle_web_link_click(rect.right() - 1, rect.y));
    assert_eq!(read(), format!("{url}\n"));
    assert_eq!(
        env.view.status_flash_text(),
        Some("opened the web dashboard")
    );

    let open_palette = |env: &mut TestEnv| {
        env.view.handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None,
        );
        for ch in "open web dashboard".chars() {
            env.view.handle_key(key(KeyCode::Char(ch)), None);
        }
    };
    open_palette(&mut env);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.command_palette.is_none());
    assert_eq!(read(), format!("{url}\n{url}\n"));

    // A failed browser launch reports clipboard admission, not delivery.
    {
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_OPEN_URL_TO", dir.path())]);
        assert!(env.view.handle_web_link_click(rect.right() - 1, rect.y));
        let status = env.view.status_flash_text().unwrap();
        assert!(
            status.contains("Copy queued") || status.contains("Copy failed:"),
            "{status}"
        );
        assert!(!status.contains("secret"), "{status}");
    }

    // With no dashboard served the palette offers no such entry.
    env.view.serve_running = false;
    open_palette(&mut env);
    let screen = render_home_to_string(&mut env.view, 160, 30);
    assert!(!screen.contains("Open web dashboard"), "{screen}");
}
