//! Status updates, row decoration, and the context menu.

use super::*;
use crate::tui::home::update_bar::UpdateBar;
use crate::tui::home::ServeProbe;

#[test]
#[serial]
fn wants_text_selection_tracks_copy_friendly_surfaces() {
    use crate::tui::dialogs::ChangelogDialog;

    let mut env = create_test_env_empty();

    // Fresh dashboard: mouse capture should stay on (wheel-scroll works).
    assert!(!env.view.wants_text_selection());

    // info_dialog (e.g. an error message the user might want to copy).
    env.view.info_dialog = Some(InfoDialog::new("Error", "something went wrong"));
    assert!(env.view.wants_text_selection());
    env.view.info_dialog = None;
    assert!(!env.view.wants_text_selection());

    // changelog_dialog (release notes).
    env.view.changelog_dialog = Some(ChangelogDialog::new(Some("1.0.0".to_string())));
    assert!(env.view.wants_text_selection());
    env.view.changelog_dialog = None;
    assert!(!env.view.wants_text_selection());

    use crate::tui::dialogs::ServeView;
    env.view.serve_view = Some(ServeView::new(&mut env.view.serve_jobs));
    assert!(env.view.wants_text_selection());
    env.view.serve_view = None;
    assert!(!env.view.wants_text_selection());
}

#[test]
#[serial]
fn archived_running_session_renders_stopped_icon_not_spinner() {
    // Regression for af711cb: archived and snoozed rows cycled through animated spinner
    // frames driven by their underlying Running status, reading as "still alive". Pin the
    // icon to ICON_STOPPED for archived rows even when the status is Running.
    use crate::session::Status;
    use crate::tui::home::render::agent_row_icon;
    use crate::tui::home::ICON_STOPPED;

    let mut env = create_test_env_with_sessions(1);
    let id = match env.view.flat_items.first() {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected one session"),
    };

    // Archive the session AND keep its underlying status as Running so the
    // spinner branch would fire in the absence of the override.
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
        inst.archived_at = Some(crate::time::Timestamp::now());
    });

    let inst = env.view.get_instance(&id).expect("session present");
    let icon = agent_row_icon(inst);

    assert_eq!(
        icon, ICON_STOPPED,
        "archived row must render stopped icon, not animated spinner"
    );

    // Same expectation for snooze: a row snoozed into the future must not
    // animate even if it's also Running underneath.
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
        inst.archived_at = None;
        inst.snoozed_until =
            Some(crate::time::Timestamp::now() + crate::time::Duration::minutes(15));
    });
    let inst = env.view.get_instance(&id).expect("session present");
    assert_eq!(
        agent_row_icon(inst),
        ICON_STOPPED,
        "snoozed row must render stopped icon, not animated spinner"
    );

    // Sanity: a plain Running row must not collapse to ICON_STOPPED, or the test would
    // pass trivially on a helper that always returned the stopped glyph.
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
        inst.archived_at = None;
        inst.snoozed_until = None;
    });
    let inst = env.view.get_instance(&id).expect("session present");
    assert_ne!(
        agent_row_icon(inst),
        ICON_STOPPED,
        "non-archived Running row should keep its spinner; helper would be a no-op otherwise"
    );
}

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

/// Regression: a transient status toast must render even when no aoe update
/// is pending. Before the fix, the update-bar row was only laid out when
/// `update_info.is_some()`, so toasts produced by paths like the
/// restart-during-attach failure or `Action::SendMessage`'s "Reviving
/// session..." were silently dropped on the floor for the common-case user
/// with no update available.
#[test]
#[serial]
fn update_bar_renders_status_toast_without_update_info() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_empty();
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = load_theme("empire");

    let toast = "restart failed: tmux session unreachable";

    terminal
        .draw(|f| {
            let area = f.area();
            env.view
                .render(f, area, &theme, Some(UpdateBar::Status(toast)));
        })
        .unwrap();

    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }

    assert!(
        out.contains("restart failed:"),
        "expected the toast to be rendered even when update_info is None.\n\
         Full buffer:\n{out}"
    );
    assert!(
        out.contains("[Ctrl+X] dismiss"),
        "expected the dismiss hint alongside the toast.\nFull buffer:\n{out}"
    );
}

/// The sandbox-image banner renders with its `[u] pull` / `[Ctrl+X] dismiss` hints in the lowest
/// slot of `render_update_bar`, and an app update wins the shared row over it so the `u` and
/// Ctrl+x keys stay unambiguous.
#[test]
#[serial]
fn update_bar_renders_sandbox_image_banner() {
    // Image banner alone; its pull key is the registry's Update chord.
    for (strict, pull) in [(false, "[u] pull"), (true, "[Ctrl+U] pull")] {
        use crate::containers::image_update::ImageUpdate;
        use crate::tui::styles::load_theme;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut env = create_test_env_empty();
        env.view.strict_hotkeys = strict;
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = load_theme("empire");

        let image_update = ImageUpdate {
            image: "ghcr.io/agent-of-empires/aoe-sandbox:latest".to_string(),
            remote_digest: "sha256:abc".to_string(),
        };

        terminal
            .draw(|f| {
                let area = f.area();
                env.view
                    .render(f, area, &theme, Some(UpdateBar::ImageUpdate(&image_update)));
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }

        assert!(
            out.contains("sandbox image update available"),
            "expected the sandbox image banner to render.\nFull buffer:\n{out}"
        );
        assert!(
            out.contains(pull) && out.contains("[Ctrl+X] dismiss"),
            "expected the pull/dismiss hints alongside the image banner.\nFull buffer:\n{out}"
        );
    }
    // App update hides the image banner.
    {
        use crate::containers::image_update::ImageUpdate;
        use crate::tui::styles::load_theme;
        use crate::update::UpdateInfo;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut env = create_test_env_empty();
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = load_theme("empire");

        let update_info = UpdateInfo {
            available: true,
            current_version: "1.0.0".to_string(),
            latest_version: "1.1.0".to_string(),
        };
        let image_update = ImageUpdate {
            image: "ghcr.io/agent-of-empires/aoe-sandbox:latest".to_string(),
            remote_digest: "sha256:abc".to_string(),
        };

        terminal
            .draw(|f| {
                let area = f.area();
                let bar = UpdateBar::pick(
                    None,
                    None,
                    None,
                    Some(&update_info),
                    Some(&image_update),
                    false,
                );
                env.view.render(f, area, &theme, bar);
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }

        assert!(
            out.contains("update available 1.0.0"),
            "expected the app update banner to win the row.\nFull buffer:\n{out}"
        );
        assert!(
            !out.contains("sandbox image update available"),
            "image banner must stay hidden while an app update is shown.\nFull buffer:\n{out}"
        );
    }
}

/// Regression for the e2e CI failure (job 76034901940):
/// `test_command_palette_fuzzy_search_settings` and
/// `test_profile_picker_create_new_profile` failed because the harness types
/// fast enough to trip the paste-burst detector, and the resulting "paste"
/// got stashed in `pending_paste` instead of reaching the dialog's input.
/// `wants_paste_burst` must be false for dialogs that capture keys via
/// `handle_key` but do not implement `handle_paste`.
#[test]
#[serial]
fn wants_paste_burst_only_for_paste_aware_dialogs() {
    let mut env = create_test_env_empty();

    // No dialog open: burst is needed (home shortcuts at risk).
    assert!(
        env.view.wants_paste_burst(),
        "burst must be enabled when no dialog is open"
    );

    // Command palette: captures keys, no handle_paste. Burst would
    // strand input in pending_paste — must be disabled.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.command_palette.is_some(),
        "Ctrl+K must open the command palette"
    );
    assert!(
        !env.view.wants_paste_burst(),
        "burst must be disabled when command palette is open"
    );
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.command_palette.is_none());
    assert!(
        env.view.wants_paste_burst(),
        "burst should re-enable after dialog closes"
    );
}

/// The System Health panel survives a refresh but closes on selection change, and its tip is
/// earned only after three consecutive samples with six or more agents.
#[test]
#[serial]
fn system_health_survives_refresh_but_closes_on_selection_change() {
    {
        let mut env = create_test_env_with_sessions(2);
        env.view.update_selected();
        env.view.open_system_health();

        env.view.update_selected();
        assert!(env.view.system_health_open);

        env.view.cursor = 1;
        env.view.update_selected();
        assert!(!env.view.system_health_open);
    }
    // Tip earning.
    {
        let mut env = create_test_env_empty();
        env.view.metrics.counts.agents = 6;

        env.view.observe_system_health_tip_load();
        env.view.observe_system_health_tip_load();
        assert!(!env.view.system_health_tip_earned);
        assert!(env.view.pending_tip_pop.is_none());

        env.view.metrics.counts.agents = 5;
        env.view.observe_system_health_tip_load();
        assert_eq!(env.view.system_health_tip_high_samples, 0);

        env.view.metrics.counts.agents = 6;
        for _ in 0..3 {
            env.view.observe_system_health_tip_load();
        }
        assert!(env.view.system_health_tip_earned);
        assert_eq!(
            env.view.pending_tip_pop.map(|tip| tip.id),
            Some("system-health")
        );

        env.view.open_system_health();
        assert!(env.view.pending_tip_pop.is_none());
        let config = crate::session::Config::load().unwrap();
        assert!(config.app_state.system_health_tip_earned);
        assert!(config.app_state.used_system_health);
    }
}

#[test]
#[serial]
fn trash_system_health_releases_reader_keyboard() {
    let mut env = create_test_env_with_sessions(2);
    let id = env.view.instance_at(0).id.clone();
    env.view.mutate_instance(&id, |inst| {
        inst.trashed_at = Some(crate::time::Timestamp::now())
    });
    env.view.trashed_section_collapsed = false;
    env.view.rebuild_flat_items();
    env.view.select_session_by_id(&id);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.retained_reader_focused());
    env.view.diagnostics_area = ratatui::layout::Rect::new(0, 0, 20, 1);
    assert!(env.view.handle_diagnostics_click(5, 0));
    assert!(env.view.system_health_open);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        !env.view.system_health_open,
        "Enter must return from Health without an extra Escape"
    );
    env.view.handle_key(key(KeyCode::Home), None);
    assert_eq!(env.view.selected_session.as_deref(), Some(id.as_str()));
}

/// The footer advertises Pin and Snooze for a selected session, and no Archive.
#[test]
#[serial]
fn footer_advertises_pin_and_snooze_but_not_archive() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let theme = load_theme("empire");

    let render_footer = |env: &mut TestEnv| -> String {
        let backend = TestBackend::new(200, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                env.view.render(f, area, &theme, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    };

    let footer = render_footer(&mut env);
    for hint in ["Pin", "Snooze"] {
        assert!(footer.contains(hint), "{hint}\n{footer}");
    }
    assert!(!footer.contains("Archive"), "{footer}");
}

#[test]
#[serial]
fn pin_without_runtime_cannot_change_local_state() {
    let mut env = create_test_env_with_sessions(1);
    env.view.selected_session = Some(env.view.instance_at(0).id.clone());
    assert!(env.view.toggle_pin_at_cursor().is_err());
    assert!(!env.view.instance_at(0).is_pinned());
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

/// Regression for #2489: trashing a session must not re-expand a Trash
/// section the user has collapsed. Like single-row archive, the section
/// header's count is the feedback; the collapse state is left untouched.
#[tokio::test]
#[serial]
async fn trashing_leaves_collapsed_trash_section_collapsed() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    assert!(
        env.view.trashed_section_collapsed,
        "Trash section defaults to collapsed"
    );
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());

    super::pickers_groups_sort::settle_trash(&state, &mut env.view, &id).await;

    assert!(
        env.view.get_instance(&id).unwrap().is_trashed(),
        "session must be trashed"
    );
    assert!(
        env.view.trashed_section_collapsed,
        "trashing must not re-expand a collapsed Trash section"
    );
}

/// Regression: trashing must offload the blocking teardown (tmux kill, the
/// ~10s `docker stop`, and the worktree relocation) to the `TrashPoller`
/// instead of running it on the input thread, which froze the TUI while the
/// sandbox container stopped. The durable trash marker is still written inline
/// so the row flips to Trashed instantly; the teardown is merely queued.
#[tokio::test]
#[serial]
async fn trash_admission_does_not_locally_write_before_daemon_completion() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.instance_at(0).id.clone();
    let before = payload_bytes("test");
    let mut respond = env.view.session_feed.request_driver_for_test();
    env.view.trash_session_by_id(&id);
    assert_eq!(payload_bytes("test"), before);
    assert!(!env.view.get_instance(&id).unwrap().is_trashed());
    let (status, headers, value) = request_with_headers(
        &state,
        "POST",
        &format!("/api/sessions/{id}/trash"),
        serde_json::json!({"kill_pane":true}),
    )
    .await;
    assert!(status.is_success(), "{status}: {value}");
    let receipt = crate::daemon::MutationReceipt {
        cursor: super::pickers_groups_sort::receipt_cursor(&headers),
        outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
    };
    assert!(respond(Ok(
        crate::tui::session_feed::SessionCommandOutcome::Trashed(receipt)
    ))
    .is_some());
    env.view.apply_session_feed();
    assert!(!env.view.get_instance(&id).unwrap().is_trashed());
    apply_published(&mut env.view, &state).await;
    assert!(env.view.get_instance(&id).unwrap().is_trashed());
    assert!(Storage::new_unwatched("test")
        .unwrap()
        .load()
        .unwrap()
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .is_trashed());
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

/// Trashing reserves a durable lifecycle generation before queueing teardown.
/// The worker may already have completed and released the lease by the time the
/// test reloads, but the monotonic generation proves ownership was acquired.
#[tokio::test]
#[serial]
async fn trash_reserves_durable_lifecycle_generation() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());

    super::pickers_groups_sort::settle_trash(&state, &mut env.view, &id).await;

    let rows = env.view.storages.get("test").unwrap().load().unwrap();
    let row = rows.iter().find(|instance| instance.id == id).unwrap();
    assert!(row.is_trashed());
    assert_eq!(row.lifecycle_generation, 1);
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
            .map(|(_, l)| *l)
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
            .map(|(_, l)| *l)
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

/// Per-row permanent deletion uses the same canonical UUID guard and receipt admission
/// as bulk purges, without changing the view or storage ahead of publication.
#[tokio::test]
#[serial]
async fn selected_trash_purge_submits_exact_native_identity() {
    use crate::daemon::{DeleteSessionBody, MutationReceipt};
    use crate::tui::session_feed::{SessionCommandOutcome, SessionRequest};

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
    let requested = env.view.get_instance(&id).unwrap();
    let body = DeleteSessionBody {
        expected_trash: true,
        expected_trashed_at: requested.trashed_at,
        expected_generation: Some(requested.lifecycle_generation),
        expected_trash_lifecycle_id: requested.trash_lifecycle_id.clone(),
        ..Default::default()
    };
    assert!(body.expected_trash_lifecycle_id.is_some());
    env.view.selected_session = Some(id.clone());
    let mut respond = env.view.session_feed.request_driver_for_test();
    env.view.open_delete_for_selected();
    let before = payload_bytes("test");
    env.view
        .submit_session_delete(&crate::tui::dialogs::DeleteOptions::default())
        .unwrap();
    assert_eq!(payload_bytes("test"), before);
    let (status, headers, value) = request_with_headers(
        &state,
        "DELETE",
        &format!("/api/sessions/{id}"),
        serde_json::to_value(&body).unwrap(),
    )
    .await;
    assert!(status.is_success(), "{status}: {value}");
    let (submitted, request) = respond(Ok(SessionCommandOutcome::Purged(MutationReceipt {
        cursor: super::pickers_groups_sort::receipt_cursor(&headers),
        outcome: serde_json::from_value(value).unwrap(),
    })))
    .unwrap();
    assert_eq!(submitted, id);
    let SessionRequest::Purge(captured) = request else {
        panic!("expected native purge");
    };
    assert_eq!(
        serde_json::to_value(captured).unwrap(),
        serde_json::to_value(body).unwrap()
    );
    env.view.apply_session_feed();
    assert!(env.view.get_instance(&id).unwrap().is_trashed());
    apply_published(&mut env.view, &state).await;
    assert!(env.view.get_instance(&id).is_none());
    assert!(!storage.load().unwrap().iter().any(|row| row.id == id));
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

/// While a trashed row's permanent delete is running (`Status::Deleting`),
/// the preview placeholder must say so instead of advertising restore/delete
/// keys that would race the in-flight purge.
#[test]
#[serial]
fn trashed_preview_shows_deleting_status() {
    use crate::session::Status;
    let mut env = create_test_env_with_sessions(2);
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::fixture_trash(&mut env.view, &id);
    env.view.select_session_by_id(&id);
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Deleting;
    });

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        screen.contains("Deleting"),
        "an in-flight delete must be visible in the trashed preview.\n{screen}"
    );
}

/// An archived row can also be deleted; a failed delete must surface in the
/// archived preview the same way.
#[test]
#[serial]
fn archived_preview_surfaces_delete_failure() {
    use crate::session::Status;
    let mut env = create_test_env_with_sessions(2);
    env.view.archived_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    env.view.select_session_by_id(&id);
    with_canonical_archive(&mut env, |env| {
        env.view.toggle_archive_at_cursor().unwrap();
    });
    env.view.select_session_by_id(&id);
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Error;
        inst.last_error.set("container teardown failed".to_string());
    });

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(
        screen.contains("container teardown failed"),
        "a failed delete's error must show in the archived preview.\n{screen}"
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

/// The preview's title names the selected session with its status icon at every width,
/// plus the view outside Agent view. A trashed row masks a stale persisted Running status
/// there (no spinner above the "Trash" placeholder body), matching the archived treatment.
#[test]
#[serial]
fn preview_title_names_the_session_and_masks_a_stale_spinner_on_a_trashed_row() {
    use crate::session::Status;
    let mut env = create_test_env_with_sessions(2);
    env.view.trashed_section_collapsed = false;
    let id = env.view.instance_at(0).id.clone();
    super::pickers_groups_sort::fixture_trash(&mut env.view, &id);
    env.view.select_session_by_id(&id);
    // Stale persisted live status; the pane was killed on trash.
    env.view.mutate_instance(&id, |inst| {
        inst.status = Status::Running;
    });

    // The title starts at the block's top-left corner and carries ICON_STOPPED with the
    // mask; unmasked, Running would paint a time-varying `dots()` frame there, and that
    // frame set never includes ICON_STOPPED, so this cannot pass by accident.
    let masked_title = format!("\u{256d} {} session0", crate::tui::home::ICON_STOPPED);
    for (view, width, suffix) in [
        (ViewMode::Structured, 70, " "),
        (ViewMode::Structured, 160, " "),
        (ViewMode::Terminal, 160, " \u{00b7} terminal "),
    ] {
        env.view.view_mode = view;
        let screen = render_home_to_string(&mut env.view, width, 40);
        assert!(screen.contains("Trash"), "width={width}\n{screen}");
        assert!(
            screen.contains(&format!("{masked_title}{suffix}")),
            "width={width} suffix={suffix:?}\n{screen}"
        );
        assert!(!screen.contains("Preview"), "width={width}\n{screen}");
    }

    // A title long enough to meet the info hint keeps its text; the hint gives way.
    let long = "a-session-title-long-enough-to-reach-the-info-hint-on-the-right";
    env.view
        .mutate_instance(&id, |inst| inst.title = long.to_owned());
    for (width, hint) in [(200, true), (120, false)] {
        let screen = render_home_to_string(&mut env.view, width, 40);
        let top = screen.lines().next().unwrap_or_default();
        assert!(top.contains(&format!("{long} \u{00b7} terminal ")), "{top}");
        assert_eq!(top.contains("info with"), hint, "width={width}: {top}");
    }
}

/// Regression for #2489: `w` (jump to next needing-attention) must skip
/// trashed rows even when a stale unread flag survived the trash. A trashed
/// session is stopped and only lives under the Trash section, so it never
/// "needs attention".
#[test]
#[serial]
fn w_skips_unread_trashed_session() {
    use crate::session::Status;
    crate::session::set_unread_enabled(true);
    let mut env = create_test_env_with_sessions(2);
    // Non-strict so bare `w` routes to the jump handler, not the typing guard.
    env.view.strict_hotkeys = false;
    // Keep the Trash section expanded so the trashed row lands in `flat_items`;
    // that is the only way `w`'s walk could reach it.
    env.view.trashed_section_collapsed = false;

    let trashed = env.view.instance_at(0).id.clone();
    let active = env.view.instance_at(1).id.clone();
    // The surviving active row is a plain idle session (the pass-2 fallback); the trashed
    // row carries an unread flag, as it would after being trashed while unread.
    env.view
        .mutate_instance(&active, |inst| inst.status = Status::Idle);
    env.view
        .mutate_instance(&trashed, |inst| inst.mark_unread());
    super::pickers_groups_sort::fixture_trash(&mut env.view, &trashed);
    assert!(env.view.get_instance(&trashed).unwrap().is_trashed());
    assert!(
        env.view.get_instance(&trashed).unwrap().is_unread(),
        "the trashed row must still carry the unread flag for this regression"
    );

    env.view.select_session_by_id(&active);
    env.view.handle_key(key(KeyCode::Char('w')), None);

    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => Some(id.clone()),
        _ => None,
    };
    assert_ne!(
        landed.as_deref(),
        Some(trashed.as_str()),
        "`w` must not land on a trashed session even when it is unread"
    );
}

/// Snooze is the same "don't bother me" sink state as trash/archive for
/// every other subsystem (see `Instance::is_snoozed`); `w`'s forward walk
/// (pass 1) must skip a snoozed session even though it is otherwise
/// `Status::Waiting`, exactly the state `w` is looking for. A third,
/// eligible `Status::Waiting` control session proves the walk actually
/// found and landed on a real target rather than merely failing to land
/// on the snoozed one (with only two sessions "landed != snoozed" would
/// hold trivially even if `w` did nothing at all).
#[test]
#[serial]
fn w_skips_snoozed_waiting_session() {
    use crate::session::Status;

    let mut env = create_test_env_with_sessions(3);
    env.view.strict_hotkeys = false;

    let snoozed = env.view.instances[0].id.clone();
    let active = env.view.instances[1].id.clone();
    let control = env.view.instances[2].id.clone();
    // The active row is a plain idle session the cursor starts on; the
    // control row is a legitimate, non-dismissed Waiting session `w` should
    // land on; the snoozed row is otherwise Waiting too, as it would be if
    // it started waiting on input before being snoozed.
    env.view
        .mutate_instance(&active, |inst| inst.status = Status::Idle);
    env.view
        .mutate_instance(&control, |inst| inst.status = Status::Waiting);
    env.view.mutate_instance(&snoozed, |inst| {
        inst.status = Status::Waiting;
        inst.snooze(30);
    });
    assert!(env.view.get_instance(&snoozed).unwrap().is_snoozed());

    env.view.select_session_by_id(&active);
    env.view.handle_key(key(KeyCode::Char('w')), None);

    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => Some(id.clone()),
        _ => None,
    };
    assert_ne!(
        landed.as_deref(),
        Some(snoozed.as_str()),
        "`w` must not land on a snoozed session even though it is Waiting"
    );
    assert_eq!(
        landed.as_deref(),
        Some(control.as_str()),
        "`w` must land on the eligible Waiting session, proving the forward walk actually ran"
    );
}

/// Same contract as `w_skips_snoozed_waiting_session`, but for the pass-2
/// idle fallback: with the only Idle candidate snoozed, `w` must not treat
/// it as the "most-recently-accessed Idle session" fallback target.
#[test]
#[serial]
fn w_skips_snoozed_idle_session_in_fallback() {
    let (mut env, running, idle) = env_running_then_idle();
    let running_id = match env.view.flat_items.get(running) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected the running row to be a session item"),
    };
    let idle_id = match env.view.flat_items.get(idle) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected the idle row to be a session item"),
    };
    env.view.mutate_instance(&idle_id, |inst| inst.snooze(30));
    assert!(env.view.get_instance(&idle_id).unwrap().is_snoozed());

    env.view.cursor = running;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('w')), None);

    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => Some(id.clone()),
        _ => None,
    };
    assert_ne!(
        landed.as_deref(),
        Some(idle_id.as_str()),
        "`w` must not fall back to a snoozed session even when it is the only Idle candidate"
    );
    assert_eq!(
        landed.as_deref(),
        Some(running_id.as_str()),
        "with no eligible target, `w` must leave the cursor on the Running session"
    );
}

/// Archive is the same "don't bother me" sink state as trash/snooze (see
/// `Instance::archive`'s mutual-exclusion doc comment: archive is "the
/// strongest dismiss"); `w`'s forward walk (pass 1) must skip an archived
/// session even though it is otherwise `Status::Waiting`, exactly the state
/// `w` is looking for. A third, eligible `Status::Waiting` control session
/// proves the walk actually found and landed on a real target rather than
/// merely failing to land on the archived one (with only two sessions
/// "landed != archived" would hold trivially even if `w` did nothing at
/// all).
#[test]
#[serial]
fn w_skips_archived_waiting_session() {
    use crate::session::Status;

    let mut env = create_test_env_with_sessions(3);
    env.view.strict_hotkeys = false;
    // Keep the Archived section expanded so the archived row lands in
    // `flat_items`; that is the only way `w`'s walk could reach it.
    env.view.archived_section_collapsed = false;

    let archived = env.view.instances[0].id.clone();
    let active = env.view.instances[1].id.clone();
    let control = env.view.instances[2].id.clone();
    // The active row is a plain idle session the cursor starts on; the
    // control row is a legitimate, non-dismissed Waiting session `w` should
    // land on; the archived row is otherwise Waiting too, as it would be if
    // it started waiting on input before being archived.
    env.view
        .mutate_instance(&active, |inst| inst.status = Status::Idle);
    env.view
        .mutate_instance(&control, |inst| inst.status = Status::Waiting);
    env.view.mutate_instance(&archived, |inst| {
        inst.status = Status::Waiting;
        inst.archive();
    });
    assert!(env.view.get_instance(&archived).unwrap().is_archived());

    env.view.select_session_by_id(&active);
    env.view.handle_key(key(KeyCode::Char('w')), None);

    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => Some(id.clone()),
        _ => None,
    };
    assert_ne!(
        landed.as_deref(),
        Some(archived.as_str()),
        "`w` must not land on an archived session even though it is Waiting"
    );
    assert_eq!(
        landed.as_deref(),
        Some(control.as_str()),
        "`w` must land on the eligible Waiting session, proving the forward walk actually ran"
    );
}

/// Same contract as `w_skips_archived_waiting_session`, but for the pass-2
/// idle fallback: with the only Idle candidate archived, `w` must not treat
/// it as the "most-recently-accessed Idle session" fallback target.
#[test]
#[serial]
fn w_skips_archived_idle_session_in_fallback() {
    let (mut env, running, idle) = env_running_then_idle();
    let running_id = match env.view.flat_items.get(running) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected the running row to be a session item"),
    };
    let idle_id = match env.view.flat_items.get(idle) {
        Some(Item::Session { id, .. }) => id.clone(),
        _ => panic!("expected the idle row to be a session item"),
    };
    // `mutate_instance` updates the instance in place without rebuilding
    // `flat_items`, so the now-archived row stays at its original index
    // (pass 2 re-derives its dismissed state from the live instance, not
    // from `flat_items`, so this still exercises the real code path).
    env.view.mutate_instance(&idle_id, |inst| inst.archive());
    assert!(env.view.get_instance(&idle_id).unwrap().is_archived());

    env.view.cursor = running;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('w')), None);

    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => Some(id.clone()),
        _ => None,
    };
    assert_ne!(
        landed.as_deref(),
        Some(idle_id.as_str()),
        "`w` must not fall back to an archived session even when it is the only Idle candidate"
    );
    assert_eq!(
        landed.as_deref(),
        Some(running_id.as_str()),
        "with no eligible target, `w` must leave the cursor on the Running session"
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

/// Turning `session.confirm_delete` off restores the historical
/// one-keystroke trash. See #3364.
#[tokio::test]
#[serial]
async fn d_with_confirm_delete_off_trashes_on_the_keystroke() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    disable_confirm_delete();
    let id = env.view.selected_session.clone().unwrap();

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
        "confirm_delete off must not open a dialog"
    );
    assert!(
        env.view.get_instance(&id).unwrap().is_trashed(),
        "confirm_delete off must trash on the keystroke"
    );
}

/// Ticking the dialog's "don't warn me again" checkbox trashes the session
/// and persists `confirm_delete = false`, so the next `d` goes back to the
/// one-keystroke trash without a trip through the settings pane. See #3364.
#[tokio::test]
#[serial]
async fn confirm_delete_dont_ask_again_persists_the_opt_out() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.selected_session.clone().unwrap();

    env.view.handle_key(key(KeyCode::Char('d')), None);
    // Down focuses the checkbox, Space ticks it, the second `d` accepts.
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Char(' ')), None);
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
        env.view.get_instance(&id).unwrap().is_trashed(),
        "accepting with the checkbox ticked must still trash the session"
    );
    assert!(
        !crate::session::config::Config::load()
            .unwrap()
            .session
            .confirm_delete,
        "the opt-out must be persisted to config"
    );
}

/// With `session.confirm_delete` on (the default), `d` opens a confirmation
/// dialog and does not trash until the dialog is accepted; accepting then runs
/// the same trash path as the instant flow. See #2583.
#[tokio::test]
#[serial]
async fn d_with_confirm_delete_prompts_before_trashing() {
    let mut env = create_test_env_with_sessions(2);
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let id = env.view.selected_session.clone().unwrap();

    env.view.handle_key(key(KeyCode::Char('d')), None);

    assert!(
        !env.view.get_instance(&id).unwrap().is_trashed(),
        "confirm_delete on must not trash the session on the keystroke"
    );
    let dialog = env
        .view
        .confirm_dialog
        .as_ref()
        .expect("confirm_delete on must open a confirmation dialog");
    assert_eq!(dialog.action(), "trash_session");
    assert_eq!(
        env.view
            .pending_trash_session
            .as_ref()
            .map(|target| target.session_id.as_str()),
        Some(id.as_str()),
        "the pending trash target must be the selected session"
    );

    let screen = render_home_to_string(&mut env.view, 120, 40);
    assert!(screen.contains("Press d again to confirm"), "{screen}");

    // A second `d` accepts, trashing via the same trash_session_by_id path.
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
        env.view.get_instance(&id).unwrap().is_trashed(),
        "accepting the confirm dialog must trash the session"
    );
    assert!(
        env.view.pending_trash_session.is_none(),
        "the pending trash target must be cleared once consumed"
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

#[test]
#[serial]
fn serve_status_renders_from_the_probe_worker() {
    let what = if cfg!(feature = "web") { "Web" } else { "API" };
    let mut env = create_test_env_with_sessions(1);
    // A healthy runtime, so the R entry carries the Web dashboard rather than a Daemon limit.
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    let idle = render_home_to_string(&mut env.view, 160, 40);
    assert!(idle.contains(&format!("R {what}")), "{idle}");

    env.view.serve_probe = crate::tui::worker::Worker::seeded_for_test(
        "serve-probe-test",
        ServeProbe {
            running: true,
            url: Some("http://127.0.0.1:8080/?token=t".into()),
        },
    );
    env.view.request_serve_probe();
    assert!(
        env.view.tick_serve_probe(false),
        "a running daemon requests a redraw"
    );
    assert!(!env.view.serve_probe_in_flight);
    let screen = render_home_to_string(&mut env.view, 160, 40);
    assert!(screen.contains(&format!("R \u{25CF} {what}")), "{screen}");
    assert_eq!(
        env.view.serve_url.as_deref(),
        Some("http://127.0.0.1:8080/?token=t")
    );
}

#[test]
#[serial]
fn due_serve_probe_is_requested_after_a_queued_result_is_applied() {
    let mut env = create_test_env_with_sessions(1);
    env.view.serve_probe = crate::tui::worker::Worker::seeded_for_test(
        "serve-probe-test",
        ServeProbe {
            running: true,
            url: None,
        },
    );
    env.view.serve_probe_in_flight = true;

    assert!(env.view.tick_serve_probe(true));
    assert!(
        env.view.serve_probe_in_flight,
        "the due probe must be requested in the same tick"
    );
}

/// The live sandbox line has nothing to dismiss, so the bar must not advertise Ctrl+X there.
#[test]
#[serial]
fn update_bar_live_line_shows_no_dismiss_hint() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_empty();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let theme = load_theme("empire");
    terminal
        .draw(|f| {
            let area = f.area();
            env.view.render(
                f,
                area,
                &theme,
                Some(UpdateBar::Live("moving the sandbox store")),
            );
        })
        .unwrap();

    let buf = terminal.backend().buffer();
    let out: String = (0..buf.area.height)
        .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol().to_string())
        .collect();
    assert!(out.contains("moving the sandbox store"), "{out}");
    assert!(!out.contains("dismiss"), "{out}");
}

/// A hidden running pull keeps its progress on the key line: with the shortcut bar shown, even
/// when other must-show hints fill it, in Live send (beside its exit hint), and with the bar
/// hidden, where the row is kept for it.
#[test]
#[serial]
fn a_hidden_pull_shows_its_progress_on_every_key_line() {
    use crate::containers::pull_progress::ProgressSnapshot;
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let theme = load_theme("empire");
    // (case, width, shortcut bar shown, in Live send, Live send title)
    for (case, width, bar, live, title) in [
        ("shortcut bar", 100, true, false, ""),
        // Other priority-0 hints wider than the row still leave the badge its room.
        ("paste, search and other TUIs", 40, true, false, ""),
        ("Live send", 100, true, true, "live send"),
        // Too narrow for the leader hint, which gives way to the badge and exit chord.
        ("Live send, narrow", 54, true, true, "live send"),
        // A title wide enough to fill the row still leaves the badge its room.
        (
            "Live send, long title",
            100,
            true,
            true,
            &*"long ".repeat(30),
        ),
        ("bar hidden", 100, false, false, ""),
    ] {
        let mut env = create_test_env_empty();
        env.view.show_shortcut_bar = bar;
        if width < 100 {
            env.view.active_tui_count = 3;
            env.view.pending_paste = Some("a buffered paste".into());
            env.view.search_matches = vec![0];
        }
        if live {
            env.view.enter_live_send_for_test();
            let state = env.view.live_send.as_mut().unwrap();
            state.title = title.into();
            state.leader =
                super::super::live_send::parse_chord(super::super::live_send::DEFAULT_LEADER);
        }
        env.view.hidden_pull = Some(ProgressSnapshot {
            layers_done: Some(3),
            layers_known: Some(7),
            ..ProgressSnapshot::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                env.view.render(f, area, &theme, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let last = (0..buf.area.width)
            .map(|x| buf[(x, buf.area.height - 1)].symbol())
            .collect::<String>();
        assert!(last.contains("Image 3/7"), "{case}: {last:?}");
        if live {
            assert!(
                last.contains("to exit"),
                "{case} lost its exit hint: {last:?}"
            );
            assert_eq!(
                last.contains("menu"),
                width == 100,
                "{case}: the leader hint: {last:?}"
            );
        }
    }
}

/// Live send's optional hints give way in order where even an empty title can't fit: the leader
/// hint first, then the scroll indicator, so the exit chord and pull badge stay.
#[test]
fn live_send_drops_its_leader_hint_then_its_scroll_indicator() {
    use super::super::render::live_hints_fit;
    // (case, width, kept, scroll, leader, (scroll kept, leader kept))
    for (case, width, kept, scroll, leader, want) in [
        ("all fit", 70, 40, 8, 12, (true, true)),
        ("all fit exactly", 60, 40, 8, 12, (true, true)),
        ("no room for the leader hint", 59, 40, 8, 12, (true, false)),
        (
            "no room for the scroll indicator",
            47,
            40,
            8,
            12,
            (false, false),
        ),
        (
            "no scroll indicator: the leader hint fits",
            52,
            40,
            0,
            12,
            (true, true),
        ),
    ] {
        assert_eq!(live_hints_fit(width, kept, scroll, leader), want, "{case}");
    }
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

    // With no dashboard served the palette offers no such entry.
    env.view.serve_running = false;
    open_palette(&mut env);
    let screen = render_home_to_string(&mut env.view, 160, 30);
    assert!(!screen.contains("Open web dashboard"), "{screen}");
}

/// At rest the link wears the collapse button's foreground on the border's own background,
/// never reversed or filled; under the pointer it takes the shared hover background, legibly,
/// except while search blocks its click, and again as soon as search closes.
#[test]
#[serial]
fn web_link_is_a_quiet_hint_that_highlights_only_on_hover() {
    use crate::tui::session_feed::SidebarSource;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let _runtime = env.view.session_feed.terminal_driver_for_test();
    env.view.set_sidebar_source(SidebarSource::Daemon, None);
    env.view.serve_running = true;
    env.view.serve_url = Some("http://127.0.0.1:8080/".to_owned());
    for name in ["zinc", "empire", "light", "dracula"] {
        let theme = crate::tui::styles::load_theme(name);
        let draw = |view: &mut HomeView| -> Buffer {
            let mut terminal = Terminal::new(TestBackend::new(160, 12)).unwrap();
            terminal
                .draw(|f| view.render(f, f.area(), &theme, None))
                .unwrap();
            terminal.backend().buffer().clone()
        };

        let buf = draw(&mut env.view);
        let link = env.view.web_link_rect.expect("link drawn");
        let collapse = env.view.collapse_button_area;
        let border = &buf[(link.x - 2, link.y)];
        for x in link.left()..link.right() {
            let cell = &buf[(x, link.y)];
            assert!(
                !cell.modifier.contains(Modifier::REVERSED),
                "{name}: reversed"
            );
            assert_eq!(cell.bg, border.bg, "{name}: filled at rest");
            assert_eq!(cell.fg, buf[(collapse.x + 1, collapse.y)].fg, "{name}");
        }

        assert!(env.view.handle_hover(link.x, link.y));
        let highlighted = |buf: &Buffer| {
            (link.left()..link.right()).all(|x| buf[(x, link.y)].bg == theme.selection)
        };
        let buf = draw(&mut env.view);
        assert!(highlighted(&buf), "{name}: hover");
        let cell = &buf[(link.x, link.y)];
        assert!(
            crate::tui::styles::has_min_contrast(cell.fg, cell.bg, 4.5),
            "{name}: hover legible"
        );

        env.view.search_active = true;
        assert!(!highlighted(&draw(&mut env.view)), "{name}: search");
        env.view.search_active = false;
        assert!(highlighted(&draw(&mut env.view)), "{name}: search closed");
        assert!(env.view.handle_hover(link.x - 2, link.y));
    }
}
