//! Pickers, settings entry, group management, layout, and sort.

use super::*;
pub(in crate::tui::home) fn receipt_cursor(
    headers: &axum::http::HeaderMap,
) -> crate::daemon::RuntimeCursor {
    crate::daemon::RuntimeCursor {
        epoch: headers[crate::daemon::RUNTIME_EPOCH_HEADER]
            .to_str()
            .unwrap()
            .into(),
        revision: headers[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap(),
    }
}

pub(super) async fn settle_namespace(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    expected: crate::daemon::NamespaceMutation,
    action: impl FnOnce(&mut HomeView) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use crate::daemon::{MutationReceipt, NamespaceMutation, NamespaceOutcome};
    fn group_snapshot(view: &HomeView) -> serde_json::Value {
        let groups: std::collections::BTreeMap<_, _> = view
            .group_trees
            .iter()
            .map(|(profile, tree)| (profile, tree.get_all_groups()))
            .collect();
        serde_json::to_value(groups).unwrap()
    }
    fn wire(request: &NamespaceMutation) -> (&'static str, &'static str, serde_json::Value) {
        match request {
            NamespaceMutation::CreateGroup(body) => {
                ("POST", "/api/groups", serde_json::to_value(body).unwrap())
            }
            NamespaceMutation::CollapseGroup(body) => (
                "PATCH",
                "/api/groups/collapse",
                serde_json::to_value(body).unwrap(),
            ),
            NamespaceMutation::MoveGroup(body) => {
                ("PATCH", "/api/groups", serde_json::to_value(body).unwrap())
            }
            NamespaceMutation::DeleteGroup(body) => {
                ("DELETE", "/api/groups", serde_json::to_value(body).unwrap())
            }
            NamespaceMutation::Reorder(body) => {
                ("POST", "/api/reorder", serde_json::to_value(body).unwrap())
            }
            _ => panic!("group/reorder fixture received an unsupported namespace command"),
        }
    }
    let before_rows = serde_json::to_value(view.cloned_instances()).unwrap();
    let before_groups = group_snapshot(view);
    let mut respond = view.session_feed.namespace_driver_for_test();
    action(view)?;
    assert_eq!(
        serde_json::to_value(view.cloned_instances()).unwrap(),
        before_rows
    );
    assert_eq!(group_snapshot(view), before_groups);
    let (method, path, body) = wire(&expected);
    let (status, headers, value) = request_with_headers(state, method, path, body.clone()).await;
    if !status.is_success() {
        assert!(
            status.is_client_error(),
            "fixture must not convert an unknown commit into rejection: {status} {value}"
        );
        let error = value.to_string();
        let captured = respond(Err(error.clone())).expect("namespace command admitted");
        assert_eq!(wire(&captured), (method, path, body));
        view.apply_session_feed();
        anyhow::bail!("{error}");
    }
    let outcome = match &expected {
        NamespaceMutation::DeleteGroup(_) => {
            NamespaceOutcome::DeletedGroup(serde_json::from_value(value).unwrap())
        }
        NamespaceMutation::Reorder(_) => {
            NamespaceOutcome::Reordered(serde_json::from_value(value).unwrap())
        }
        _ => NamespaceOutcome::Committed,
    };
    let receipt = MutationReceipt {
        cursor: receipt_cursor(&headers),
        outcome,
    };
    let captured = respond(Ok(receipt)).expect("namespace command admitted");
    assert_eq!(wire(&captured), (method, path, body));
    // The successful reply alone must never splice daemon data into HomeView.
    view.apply_session_feed();
    assert_eq!(
        serde_json::to_value(view.cloned_instances()).unwrap(),
        before_rows
    );
    assert_eq!(group_snapshot(view), before_groups);
    apply_published(view, state).await;
    Ok(())
}

/// Run `action`, carry each shared-order or sidebar-view write it submits to the Daemon, then
/// apply the snapshot they publish, until no write follows. Returns the writes in the order
/// they were sent.
pub(super) async fn settle_view_writes(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    action: impl FnOnce(&mut HomeView),
) -> Vec<crate::tui::session_feed::ViewWrite> {
    let mut capture = view.session_feed.view_write_driver_for_test();
    action(view);
    let mut writes = Vec::new();
    loop {
        let sent = writes.len();
        carry_view_writes(state, &mut capture, &mut writes).await;
        view.apply_session_feed();
        apply_published(view, state).await;
        if writes.len() == sent {
            return writes;
        }
    }
}

async fn carry_view_writes(
    state: &std::sync::Arc<crate::server::AppState>,
    capture: &mut impl FnMut() -> Option<crate::tui::session_feed::CapturedViewWrite>,
    writes: &mut Vec<crate::tui::session_feed::ViewWrite>,
) {
    use crate::tui::session_feed::ViewWrite;
    while let Some(captured) = capture() {
        let (method, path, body) = match &captured.write {
            ViewWrite::Ordering(patch) => (
                "PUT",
                "/api/workspace-ordering",
                serde_json::to_value(patch).unwrap(),
            ),
            ViewWrite::SidebarView(patch) => (
                "PATCH",
                "/api/sidebar-view",
                serde_json::to_value(patch).unwrap(),
            ),
        };
        let (status, headers, value) = request_with_headers(state, method, path, body).await;
        assert!(status.is_success(), "{status}: {value}");
        writes.push(captured.finish(Ok(receipt_cursor(&headers))));
    }
}

pub(super) async fn settle_row_command(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    id: &str,
    expected: crate::tui::session_feed::SessionRequest,
    action: impl FnOnce(&mut HomeView) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use crate::daemon::MutationReceipt;
    use crate::tui::session_feed::{SessionCommandOutcome, SessionRequest};
    fn wire(id: &str, request: &SessionRequest) -> (&'static str, String, serde_json::Value) {
        let base = format!("/api/sessions/{id}");
        match request {
            SessionRequest::Rename(body) => ("PATCH", base, serde_json::to_value(body).unwrap()),
            SessionRequest::Trash { body, .. } => (
                "POST",
                format!("{base}/trash"),
                serde_json::to_value(body).unwrap(),
            ),
            SessionRequest::Purge(body) => ("DELETE", base, serde_json::to_value(body).unwrap()),
            SessionRequest::Restore => ("POST", format!("{base}/restore"), serde_json::json!({})),
            SessionRequest::SetWorktreeName(body) => (
                "PATCH",
                format!("{base}/worktree-name"),
                serde_json::to_value(body).unwrap(),
            ),
            SessionRequest::AttachProject(body) => (
                "POST",
                format!("{base}/projects"),
                serde_json::to_value(body).unwrap(),
            ),
            _ => panic!("typed edit fixture received a non-edit command"),
        }
    }
    let before_rows = serde_json::to_value(view.cloned_instances()).unwrap();
    let mut capture = view.session_feed.capture_request_driver_for_test();
    let opened_epoch = view.session_feed.applied_epoch().unwrap().to_owned();
    action(view)?;
    assert_eq!(
        serde_json::to_value(view.cloned_instances()).unwrap(),
        before_rows
    );
    let captured = capture().expect("typed request admitted");
    assert_eq!(captured.id, id);
    assert_eq!(
        std::mem::discriminant(&captured.request),
        std::mem::discriminant(&expected)
    );
    let epoch = match &captured.request {
        SessionRequest::Trash { expected_epoch, .. } => expected_epoch.as_str(),
        _ => &opened_epoch,
    };
    let (method, path, body) = wire(&captured.id, &captured.request);
    let (status, headers, value) =
        request_at_epoch_with_headers(state, method, &path, body, epoch).await;
    if !status.is_success() {
        assert!(
            status.is_client_error(),
            "unknown commit is not rejection: {status} {value}"
        );
        let error = value.to_string();
        captured.finish(Err(error.clone()));
        view.apply_session_feed();
        apply_published(view, state).await;
        assert!(
            view.session_feed.can_submit(id),
            "canonical rejection releases row admission while the fixture driver is live"
        );
        anyhow::bail!("{error}");
    }
    let cursor = receipt_cursor(&headers);
    let outcome = match &captured.request {
        SessionRequest::Rename(_) => SessionCommandOutcome::Renamed(MutationReceipt {
            cursor,
            outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
        }),
        SessionRequest::Trash { .. } => SessionCommandOutcome::Trashed(MutationReceipt {
            cursor,
            outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
        }),
        SessionRequest::Purge(_) => SessionCommandOutcome::Purged(MutationReceipt {
            cursor,
            outcome: serde_json::from_value(value).unwrap(),
        }),
        SessionRequest::Restore => SessionCommandOutcome::Restored(MutationReceipt {
            cursor,
            outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
        }),
        SessionRequest::SetWorktreeName(_) => {
            SessionCommandOutcome::WorktreeEdited(MutationReceipt {
                cursor,
                outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
            })
        }
        SessionRequest::AttachProject(_) => {
            SessionCommandOutcome::ProjectAttached(MutationReceipt {
                cursor,
                outcome: serde_json::from_value(value["outcome"].clone()).unwrap(),
            })
        }
        _ => unreachable!("wire rejected non-edit command"),
    };
    captured.finish(Ok(outcome));
    view.apply_session_feed();
    assert_eq!(
        serde_json::to_value(view.cloned_instances()).unwrap(),
        before_rows
    );
    apply_published(view, state).await;
    assert!(
        view.session_feed.can_submit(id),
        "canonical completion releases row admission while the fixture driver is live"
    );
    Ok(())
}

pub(super) async fn settle_rename(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    title: &str,
    group: Option<&str>,
    profile: Option<&str>,
    branch: bool,
) -> anyhow::Result<()> {
    let id = view.selected_session.clone().expect("selected rename row");
    let expected =
        crate::tui::session_feed::SessionRequest::Rename(crate::daemon::RenameSessionBody {
            title: (!title.is_empty()).then(|| title.to_owned()),
            group: group.map(str::to_owned),
            profile: profile.map(str::to_owned),
            rename_branch: branch,
        });
    settle_row_command(state, view, &id, expected, |view| {
        view.rename_selected(title, group, profile, branch)
    })
    .await
}

pub(super) async fn settle_delete_group(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
) -> anyhow::Result<()> {
    settle_delete_group_with_options(
        state,
        view,
        &crate::tui::dialogs::GroupDeleteOptions::default(),
    )
    .await
}

async fn settle_delete_group_with_options(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    options: &crate::tui::dialogs::GroupDeleteOptions,
) -> anyhow::Result<()> {
    let path = view.selected_group.clone().expect("selected group");
    let profile = view
        .profile_for_cursor(view.cursor)
        .expect("selected group profile");
    let has_members = view.instances().any(|row| {
        row.source_profile == profile
            && (row.group_path == path || row.group_path.starts_with(&format!("{path}/")))
    });
    let expected = crate::daemon::NamespaceMutation::DeleteGroup(crate::daemon::DeleteGroupBody {
        group: crate::daemon::GroupLocation { profile, path },
        mode: if has_members {
            if options.action == crate::tui::dialogs::GroupDeleteAction::MoveToParent {
                crate::daemon::DeleteGroupMode::MoveToParent
            } else {
                crate::daemon::DeleteGroupMode::KeepSessions
            }
        } else {
            crate::daemon::DeleteGroupMode::EmptyOnly
        },
        cleanup: Default::default(),
    });
    settle_namespace(state, view, expected, |view| {
        view.delete_selected_group(options)
    })
    .await
}

pub(super) async fn settle_rename_group(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    name: Option<&str>,
    profile: Option<&str>,
) -> anyhow::Result<()> {
    let context = view
        .group_rename_context
        .as_ref()
        .expect("group rename context");
    let new_path = name.unwrap_or(&context.old_path).to_owned();
    let new_profile = profile.unwrap_or(&context.old_profile).to_owned();
    if new_path == context.old_path && new_profile == context.old_profile {
        return view.rename_selected_group(name, profile);
    }
    let mutation = crate::daemon::NamespaceMutation::MoveGroup(crate::daemon::MoveGroupBody {
        source: crate::daemon::GroupLocation {
            profile: context.old_profile.clone(),
            path: context.old_path.clone(),
        },
        target: crate::daemon::GroupLocation {
            profile: new_profile,
            path: new_path,
        },
    });
    settle_namespace(state, view, mutation, |view| {
        view.rename_selected_group(name, profile)
    })
    .await
}

pub(super) async fn cross_then_peer_collapse(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    id: &str,
    destination: &str,
) {
    let row = view.get_instance(id).unwrap();
    let profile = row.source_profile.clone();
    let body = serde_json::json!({ "target": "session", "id": id, "profile": profile,
        "source_group": row.group_path, "destination": destination, "direction": "down" });
    view.selected_session = Some(id.into());
    view.selected_group = None;
    let mut respond = view.session_feed.namespace_driver_for_test();
    view.move_row_at_cursor(1).unwrap();
    let (status, headers, outcome) =
        request_with_headers(state, "POST", "/api/reorder", body.clone()).await;
    assert!(status.is_success());
    let receipt = crate::daemon::MutationReceipt {
        cursor: receipt_cursor(&headers),
        outcome: crate::daemon::NamespaceOutcome::Reordered(
            serde_json::from_value(outcome).unwrap(),
        ),
    };
    let (status, _, _) = request_with_headers(
        state,
        "PATCH",
        "/api/groups/collapse",
        serde_json::json!({
            "group": { "profile": profile, "path": destination }, "collapsed": true,
        }),
    )
    .await;
    assert!(status.is_success());
    match respond(Ok(receipt)) {
        Some(crate::daemon::NamespaceMutation::Reorder(sent)) => {
            assert_eq!(
                serde_json::to_value(sent).unwrap(),
                body,
                "the TUI sent this carry"
            );
        }
        _ => panic!("expected the carry"),
    }
    view.apply_session_feed();
    apply_published(view, state).await;
}

/// Press Ctrl+Up or Ctrl+Down on the cursor's row and settle the namespace reorder it sends: a
/// group header among its siblings, or a session carried across its group's edge.
pub(in crate::tui::home) async fn settle_reorder(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    delta: isize,
) -> anyhow::Result<()> {
    use crate::daemon::{GroupLocation, MoveDirection, NamespaceMutation, ReorderBody};
    let direction = if delta < 0 {
        MoveDirection::Up
    } else {
        MoveDirection::Down
    };
    let request = if let Some(path) = view.selected_group.clone() {
        let profile = view.canonical_group_location(&path)?.profile;
        // Under Name the move starts from the headers on screen.
        let parent = |p: &str| p.rsplit_once('/').map(|(head, _)| head.to_owned());
        let siblings = (view.sort_order != crate::session::config::SortOrder::Custom).then(|| {
            view.flat_items
                .iter()
                .filter_map(|item| match item {
                    Item::Group {
                        path: p,
                        profile: row_profile,
                        ..
                    } if parent(p) == parent(&path)
                        && row_profile.as_deref().is_none_or(|r| r == profile) =>
                    {
                        Some(p.clone())
                    }
                    _ => None,
                })
                .collect()
        });
        ReorderBody::Group {
            group: GroupLocation { profile, path },
            direction,
            siblings,
            freeze: None,
            base: None,
            base_sort: None,
        }
    } else {
        let id = view.selected_session.clone().expect("selected session");
        let row = view.get_instance(&id).unwrap();
        let mut paths = Vec::<String>::new();
        for item in &view.flat_items {
            let path = match item {
                Item::Group { path, profile, .. }
                    if profile.as_deref().is_none_or(|p| p == row.source_profile) =>
                {
                    Some(path.clone())
                }
                Item::Session { id, .. } => view
                    .get_instance(id)
                    .filter(|peer| {
                        peer.source_profile == row.source_profile
                            && !peer.is_archived()
                            && !peer.is_trashed()
                    })
                    .map(|peer| peer.group_path.clone()),
                _ => None,
            };
            if let Some(path) = path {
                if !crate::session::is_within_archived_section(&path)
                    && !crate::session::is_within_trash_section(&path)
                    && !paths.contains(&path)
                {
                    paths.push(path);
                }
            }
        }
        let at = paths
            .iter()
            .position(|path| path == &row.group_path)
            .unwrap();
        let destination = at
            .checked_add_signed(delta)
            .and_then(|at| paths.get(at))
            .cloned()
            .expect("a neighbouring group to carry the session into");
        let headers = (view.sort_order != crate::session::config::SortOrder::Custom)
            .then(|| paths.iter().filter(|p| !p.is_empty()).cloned().collect());
        ReorderBody::Session {
            id,
            profile: row.source_profile.clone(),
            source_group: row.group_path.clone(),
            destination: Some(destination),
            direction,
            headers,
            freeze: None,
        }
    };
    settle_namespace(state, view, NamespaceMutation::Reorder(request), |view| {
        view.handle_key(
            KeyEvent::new(
                if delta < 0 {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                },
                KeyModifiers::CONTROL,
            ),
            None,
        );
        Ok(())
    })
    .await
}
pub(super) async fn refresh_native_fixture(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
) {
    let mut rows = Vec::new();
    for profile in crate::session::list_profiles().unwrap() {
        let mut profile_rows = Storage::open_unwatched(&profile)
            .unwrap()
            .load_complete_with_groups()
            .unwrap()
            .0;
        for row in &mut profile_rows {
            row.source_profile = profile.clone();
        }
        rows.extend(profile_rows);
    }
    *state.instances.write().await = rows;
    crate::server::test_support::refresh_canonical_metadata_for_test(state).await;
    apply_published(view, state).await;
}

pub(super) async fn settle_trash(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    id: &str,
) {
    let generation = view.get_instance(id).unwrap().lifecycle_generation;
    let expected_profile = view.get_instance(id).unwrap().source_profile.clone();
    let expected_epoch = view.session_feed.applied_epoch().unwrap().to_owned();
    settle_row_command(
        state,
        view,
        id,
        crate::tui::session_feed::SessionRequest::Trash {
            body: crate::daemon::TrashSessionBody {
                kill_pane: true,
                expected_generation: Some(generation),
                expected_profile: Some(expected_profile),
            },
            expected_epoch,
        },
        |view| {
            view.trash_session_by_id(id);
            Ok(())
        },
    )
    .await
    .unwrap();
}
pub(super) async fn settle_restore(
    state: &std::sync::Arc<crate::server::AppState>,
    view: &mut HomeView,
    id: &str,
) {
    view.select_session_by_id(id);
    settle_row_command(
        state,
        view,
        id,
        crate::tui::session_feed::SessionRequest::Restore,
        HomeView::toggle_archive_at_cursor,
    )
    .await
    .unwrap();
}
pub(super) fn fixture_trash(view: &mut HomeView, id: &str) {
    view.mutate_instance(id, Instance::trash);
    view.flat_items = view.build_flat_items();
    view.update_selected();
}

#[test]
#[serial]
fn test_uppercase_p_picker_switch_profile() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    crate::session::create_profile("first").unwrap();
    crate::session::create_profile("second").unwrap();
    crate::session::create_profile("third").unwrap();

    let _storage = Storage::new_unwatched("first").unwrap();
    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("first".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    view.handle_key(key(KeyCode::Char('P')), None);
    assert!(view.profile_picker_dialog.is_some());
    view.handle_key(key(KeyCode::Esc), None);
    assert!(view.profile_picker_dialog.is_none());

    view.handle_key(key(KeyCode::Char('P')), None);
    // The active profile is selected; a trailing entry prevents end-of-list clamping.
    view.handle_key(key(KeyCode::Down), None);
    let action = view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(action, None);
    assert_eq!(view.active_profile, Some("second".to_string()));
    assert!(view.profile_picker_dialog.is_none());
}

fn new_session_agents(view: &mut HomeView) -> Vec<String> {
    view.open_new_session_dialog();
    let dialog = view.new_dialog.as_mut().expect("new session dialog opens");
    dialog.handle_key(key(KeyCode::Tab));
    let first = dialog.selected_tool().to_string();
    let mut agents = vec![first.clone()];
    for _ in 0..8 {
        dialog.handle_key(key(KeyCode::Right));
        if dialog.selected_tool() == first {
            break;
        }
        agents.push(dialog.selected_tool().to_string());
    }
    view.new_dialog = None;
    agents.sort();
    agents
}

fn project_form_agents(view: &mut HomeView) -> Vec<String> {
    use crate::tui::dialogs::test_render::{draw, text};

    view.open_project_session_picker();
    for code in [
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Right,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Tab,
    ] {
        view.handle_key(key(code), None);
    }
    let mut agents = Vec::new();
    for _ in 0..8 {
        view.handle_key(key(KeyCode::Right), None);
        let dialog = view.projects_dialog.as_mut().expect("add form opens");
        let screen = text(&draw(100, 40, |f, theme| dialog.render(f, f.area(), theme)));
        let row = screen
            .lines()
            .find_map(|line| line.split_once("Default agent: < "))
            .expect("default agent row is drawn");
        let agent = row.1.split(" >").next().unwrap().to_string();
        if agent == "(use profile default)" {
            break;
        }
        agents.push(agent);
    }
    view.projects_dialog = None;
    agents.sort();
    agents
}

#[test]
#[serial]
fn switching_profile_changes_the_agents_new_session_and_the_project_form_offer() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    for (profile, agent) in [("alpha", "alpha-agent"), ("beta", "beta-agent")] {
        crate::session::create_profile(profile).unwrap();
        std::fs::write(
            crate::session::get_profile_dir(profile)
                .unwrap()
                .join("config.toml"),
            format!("[session.custom_agents]\n{agent} = \"{agent}-cmd\"\n"),
        )
        .unwrap();
    }
    let _storage = Storage::new_unwatched("alpha").unwrap();
    let mut view = HomeView::new_for_test(
        Some("alpha".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();

    let offered = |view: &mut HomeView| (new_session_agents(view), project_form_agents(view));
    let expected = |agent: &str| {
        let list = vec!["claude".to_string(), agent.to_string()];
        (list.clone(), list)
    };

    assert_eq!(offered(&mut view), expected("alpha-agent"));
    view.switch_profile(Some("beta".to_string())).unwrap();
    assert_eq!(offered(&mut view), expected("beta-agent"));
}

/// Every overlay that takes the keyboard registers with `has_dialog`, which the mouse,
/// scroll and shortcut gates all read.
#[test]
#[serial]
fn test_has_dialog_includes_overlays() {
    let env = create_test_env_empty();
    let mut view = env.view;
    assert!(!view.has_dialog());

    view.info_dialog = Some(InfoDialog::new("Test", "Test message"));
    assert!(view.has_dialog(), "info dialog");
    view.info_dialog = None;

    view.handle_key(key(KeyCode::Char('s')), None);
    assert!(view.settings_view.is_some(), "`s` opens settings");
    assert!(view.has_dialog(), "settings view");
}

/// `t` toggles Structured/Terminal view. Shift+T attaches the paired terminal from either
/// view without changing the view mode, so it stays the one-key path to the shell; in
/// Terminal view Enter attaches the terminal and `d` explains instead of deleting.
#[test]
#[serial]
fn test_terminal_view_keys() {
    {
        let mut empty = create_test_env_empty();
        assert!(
            empty
                .view
                .handle_key(key(KeyCode::Char('T')), None)
                .is_none(),
            "Shift+T with no sessions is a no-op"
        );
    }

    let env = create_test_env_with_sessions(1);
    pin_tmux_attach();
    let mut view = env.view;
    assert_eq!(view.view_mode, ViewMode::Structured);
    let action = view.handle_key(key(KeyCode::Enter), None);
    assert!(matches!(action, Some(Action::AttachSession(_))));
    let action = view.handle_key(key(KeyCode::Char('T')), None);
    assert!(matches!(action, Some(Action::AttachTerminal(_, _))));
    assert_eq!(view.view_mode, ViewMode::Structured);

    view.handle_key(key(KeyCode::Char('t')), None);
    assert_eq!(view.view_mode, ViewMode::Terminal);
    let action = view.handle_key(key(KeyCode::Char('T')), None);
    assert!(matches!(action, Some(Action::AttachTerminal(_, _))));
    assert_eq!(view.view_mode, ViewMode::Terminal);
    let action = view.handle_key(key(KeyCode::Enter), None);
    assert!(matches!(action, Some(Action::AttachTerminal(_, _))));

    assert!(view.info_dialog.is_none());
    view.handle_key(key(KeyCode::Char('d')), None);
    assert!(view.info_dialog.is_some());
    assert!(view.unified_delete_dialog.is_none());
    view.info_dialog = None;

    view.handle_key(key(KeyCode::Char('t')), None);
    assert_eq!(view.view_mode, ViewMode::Structured);
}

#[test]
#[serial]
fn switching_view_retargets_capture_worker_pane() {
    // The capture worker follows the displayed pane, so switching agent to terminal must
    // resolve to different tmux sessions and make `sync_preview_capture_worker` respawn
    // against the new pane. Guards the fix that moved `capture-pane` off the render
    // thread.
    let env = create_test_env_with_sessions(1);
    let mut view = env.view;

    let agent_pane = view.displayed_pane_tmux_name();
    assert!(
        agent_pane.is_some(),
        "a selected session must resolve a pane"
    );

    view.handle_key(key(KeyCode::Char('t')), None);
    assert_eq!(view.view_mode, ViewMode::Terminal);
    let terminal_pane = view.displayed_pane_tmux_name();
    assert!(terminal_pane.is_some());
    assert_ne!(
        agent_pane, terminal_pane,
        "agent and terminal panes must differ so the worker retargets on switch",
    );

    // The reconcile tracks the active target and is idempotent: a changed
    // pane updates it, the same pane leaves it in place.
    view.sync_preview_capture_worker(terminal_pane.clone());
    assert_eq!(view.preview_capture_target, terminal_pane);
    view.sync_preview_capture_worker(terminal_pane.clone());
    assert_eq!(view.preview_capture_target, terminal_pane);
    view.sync_preview_capture_worker(agent_pane.clone());
    assert_eq!(view.preview_capture_target, agent_pane);
}

#[test]
#[serial]
fn retarget_same_session_tool_clears_previous_pane_content() {
    let env = create_test_env_with_sessions(1);
    let mut view = env.view;
    view.view_mode = ViewMode::Tool("lazygit".to_string());
    view.sync_preview_capture_worker(Some("aoe_test_tool_a".to_string()));
    view.tool_preview_cache.content = "tool A screen".to_string();
    view.tool_preview_cache.capture_target = Some("aoe_test_tool_a".to_string());
    view.tool_preview_cache.session_id = view.selected_session.clone();

    view.sync_preview_capture_worker(Some("aoe_test_tool_b".to_string()));

    assert!(
        view.tool_preview_cache.content.is_empty(),
        "a cold pane must not render another tool's bytes from the same session",
    );
    assert!(view.tool_preview_cache.capture_target.is_none());
}

/// Trashing and restoring through the view's own actions keeps the group header count in
/// step with the rows, since both rebuild from the same predicate.
#[tokio::test]
#[serial]
async fn group_header_count_tracks_trash_and_restore() {
    let mut env = create_test_env_with_group_sessions();
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    env.view.trashed_section_collapsed = false;

    let work_count = |env: &TestEnv| -> usize {
        env.view
            .flat_items
            .iter()
            .find_map(|i| match i {
                Item::Group {
                    path,
                    session_count,
                    ..
                } if path == "work" => Some(*session_count),
                _ => None,
            })
            .expect("work group header present")
    };

    // "work" holds two direct sessions plus one in the nested "work/projects".
    assert_eq!(work_count(&env), 3);

    let target = env
        .view
        .instances
        .values()
        .find(|i| i.group_path == "work")
        .map(|i| i.id.clone())
        .expect("a direct work session");

    super::pickers_groups_sort::settle_trash(&state, &mut env.view, &target).await;
    assert_eq!(
        work_count(&env),
        2,
        "trashed session drops out of the count"
    );

    env.view.select_session_by_id(&target);
    super::pickers_groups_sort::settle_restore(&state, &mut env.view, &target).await;
    assert_eq!(work_count(&env), 3, "restored session returns to the count");
}

#[test]
#[serial]
fn test_group_has_managed_worktrees_and_containers() {
    let mut worktree = Instance::new("work-session", "/tmp/work");
    worktree.group_path = "work".to_string();
    worktree.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature-branch".to_string(),
        main_repo_path: "/tmp/main".to_string(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    let mut sandboxed = Instance::new("box-session", "/tmp/box");
    sandboxed.group_path = "box".to_string();
    sandboxed.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "ubuntu:latest".to_string(),
        container_name: "test-container".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let instances = vec![worktree, sandboxed];
    Storage::new_unwatched("test")
        .unwrap()
        .update(|i, g| {
            *i = instances.to_vec();
            *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
            Ok(())
        })
        .unwrap();

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    assert!(view.group_has_managed_worktrees("work", "work/", None));
    assert!(!view.group_has_managed_worktrees("box", "box/", None));
    assert!(view.group_has_containers("box", "box/", None));
    assert!(!view.group_has_containers("work", "work/", None));
}

#[tokio::test]
#[serial]
async fn moving_a_group_to_its_parent_uses_native_authority_and_preserves_other_profiles() {
    let mut env = create_test_env_with_group_sessions();
    let other = Storage::new_unwatched("other").unwrap();
    let mut other_row = Instance::new("other member", "/tmp/other-group");
    other_row.source_profile = "other".into();
    other_row.group_path = "work/projects".into();
    other
        .update(|rows, groups| {
            rows.push(other_row.clone());
            *groups = GroupTree::new_with_groups(rows, groups).get_all_groups();
            Ok(())
        })
        .unwrap();
    let other_before = payload_bytes("other");
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    let moved: Vec<_> = env
        .view
        .instances()
        .filter(|row| {
            row.source_profile == "test"
                && (row.group_path == "work/projects"
                    || row.group_path.starts_with("work/projects/"))
        })
        .map(|row| row.id.clone())
        .collect();
    assert!(!moved.is_empty());
    env.view.cursor = env.view.flat_items.iter().position(|item| matches!(item, Item::Group { profile, path, .. } if profile.as_deref().is_none_or(|profile| profile == "test") && path == "work/projects")).expect("nested group");
    env.view.update_selected();
    let options = crate::tui::dialogs::GroupDeleteOptions {
        action: crate::tui::dialogs::GroupDeleteAction::MoveToParent,
        ..Default::default()
    };
    settle_delete_group_with_options(&state, &mut env.view, &options)
        .await
        .unwrap();
    let (persisted, groups) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    for id in moved {
        assert_eq!(
            persisted
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .group_path,
            "work"
        );
        assert_eq!(
            env.view
                .instances()
                .find(|row| row.id == id)
                .unwrap()
                .group_path,
            "work"
        );
    }
    assert!(!groups
        .iter()
        .any(|group| group.path == "work/projects" || group.path.starts_with("work/projects/")));
    assert!(groups.iter().any(|group| group.path == "work"));
    assert_eq!(payload_bytes("other"), other_before);
    assert_eq!(other.load().unwrap()[0].group_path, "work/projects");
}

#[tokio::test]
#[serial]
async fn test_delete_selected_group_updates_groups_field() {
    let mut env = create_test_env_with_group_sessions();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;

    // Select the "work" group
    for (i, item) in env.view.flat_items.iter().enumerate() {
        if let Item::Group { path, .. } = item {
            if path == "work" {
                env.view.cursor = i;
                env.view.update_selected();
                break;
            }
        }
    }

    assert!(env.view.selected_group.is_some());
    assert!(env
        .view
        .group_trees
        .get("test")
        .unwrap()
        .group_exists("work"));

    // Delete the group (this moves sessions to default)
    settle_delete_group(&state, &mut env.view).await.unwrap();

    // Verify the group is removed from group_tree
    assert!(!env
        .view
        .group_trees
        .get("test")
        .unwrap()
        .group_exists("work"));

    // Verify self.groups is updated (this is the bug fix)
    let all_groups = env.view.all_group_paths();
    let group_paths: Vec<_> = all_groups.iter().map(String::as_str).collect();
    assert!(!group_paths.contains(&"work"));
    assert!(!group_paths.contains(&"work/projects"));

    // A reload from storage agrees with the in-memory tree.
    env.view.reload();
    let reloaded_groups = env.view.all_group_paths();
    let tree_groups: Vec<_> = env
        .view
        .group_trees
        .get("test")
        .unwrap()
        .get_all_groups()
        .iter()
        .map(|g| g.path.clone())
        .collect();
    assert_eq!(reloaded_groups, tree_groups);
}

#[tokio::test]
#[serial]
async fn deleting_subgroups_moves_members_to_the_selected_destination() {
    for (group_path, choose_default, target) in [
        ("work/projects", false, "work"),
        ("work/projects/topic", false, "work/projects"),
        ("work/projects", true, ""),
    ] {
        let (_temp, _guard) = test_home();
        let parent = group_path.rsplit_once('/').unwrap().0;
        let nested_path = format!("{group_path}/nested");
        let near_prefix = format!("{group_path}-other");
        let mut archived = instance_in("archived", "/tmp/archived", &nested_path);
        archived.archive();
        let mut trashed = instance_in("trashed", "/tmp/trashed", group_path);
        trashed.trash();
        let instances = [
            instance_in("direct", "/tmp/direct", group_path),
            instance_in("nested", "/tmp/nested", &nested_path),
            archived,
            trashed,
            instance_in("near-prefix", "/tmp/near-prefix", &near_prefix),
            instance_in("parent", "/tmp/parent", parent),
        ];
        seed_profile("alpha", &instances);
        seed_profile(
            "beta",
            &[instance_in("other-profile", "/tmp/other", group_path)],
        );
        let other_before = payload_bytes("beta");
        let state = native_state(&["alpha", "beta"]).await;
        let mut view = test_view(None);
        refresh_native_fixture(&state, &mut view).await;
        view.group_by = crate::session::config::GroupByMode::Group;
        view.flat_items = view.build_flat_items();
        view.cursor = view
            .flat_items
            .iter()
            .position(|item| {
                matches!(item, Item::Group { path, profile, .. }
                if path == group_path && profile.as_deref() == Some("alpha"))
            })
            .expect("subgroup in alpha");
        view.update_selected();
        view.open_delete_for_selected();
        assert!(view.group_delete_options_dialog.is_some());
        if choose_default {
            view.handle_key(key(KeyCode::Tab), None);
            view.handle_key(key(KeyCode::Char(' ')), None);
        }
        let expected =
            crate::daemon::NamespaceMutation::DeleteGroup(crate::daemon::DeleteGroupBody {
                group: crate::daemon::GroupLocation {
                    profile: "alpha".into(),
                    path: group_path.into(),
                },
                mode: if choose_default {
                    crate::daemon::DeleteGroupMode::KeepSessions
                } else {
                    crate::daemon::DeleteGroupMode::MoveToParent
                },
                cleanup: Default::default(),
            });
        settle_namespace(&state, &mut view, expected, |view| {
            view.handle_key(key(KeyCode::Enter), None);
            assert!(view.group_delete_options_dialog.is_none());
            Ok(())
        })
        .await
        .unwrap();

        let (persisted, groups) = Storage::open_unwatched("alpha")
            .unwrap()
            .load_with_groups()
            .unwrap();
        assert_eq!(persisted.len(), instances.len());
        for original in &instances {
            let moved = original.group_path == group_path || original.group_path == nested_path;
            let expected = if moved { target } else { &original.group_path };
            let stored = persisted.iter().find(|i| i.id == original.id).unwrap();
            assert_eq!(
                stored.group_path, expected,
                "{}: {group_path}",
                stored.title
            );
            assert_eq!(stored.archived_at, original.archived_at);
            assert_eq!(stored.trashed_at, original.trashed_at);
            assert_eq!(
                view.get_instance(&original.id).unwrap().group_path,
                expected
            );
        }
        assert!(groups.iter().any(|g| g.path == parent));
        assert!(groups.iter().any(|g| g.path == near_prefix));
        assert!(!groups
            .iter()
            .any(|g| g.path == group_path || g.path == nested_path));
        let tree = view.group_trees.get("alpha").unwrap();
        assert!(!tree.group_exists(group_path));
        assert!(!tree.group_exists(&nested_path));

        let (other_instances, other_groups) = Storage::open_unwatched("beta")
            .unwrap()
            .load_with_groups()
            .unwrap();
        assert_eq!(other_instances[0].group_path, group_path);
        assert!(other_groups.iter().any(|g| g.path == group_path));
        assert_eq!(payload_bytes("beta"), other_before);
    }
}

/// A group archive is admitted as one selection; only daemon receipts may
/// change its members, and unrelated sessions are not submitted.
#[test]
#[serial]
fn group_archive_submits_its_members_without_local_mutation() {
    use crate::daemon::{RuntimeCursor, SessionMutation};
    let mut env = create_test_env_with_group_sessions();
    for (index, item) in env.view.flat_items.iter().enumerate() {
        if matches!(item, Item::Group { path, .. } if path == "work") {
            env.view.cursor = index;
            env.view.update_selected();
            break;
        }
    }
    let members: std::collections::HashSet<_> = env
        .view
        .active_sessions_in_selected_group()
        .into_iter()
        .collect();
    assert_eq!(members.len(), 3);
    let mut respond = env.view.session_feed.command_driver_for_test();
    env.view.archive_selected_group().unwrap();
    assert!(env.view.instances().all(|row| !row.is_archived()));
    let submitted: std::collections::HashSet<_> = (0..members.len()).map(|_| {
        let (id, mutation) = respond(Ok(RuntimeCursor { epoch: "test".into(), revision: 2 })).unwrap();
        assert!(matches!(mutation, SessionMutation::Archive(body) if body.archived && body.kill_pane));
        id
    }).collect();
    assert_eq!(submitted, members);
    assert!(respond(Ok(RuntimeCursor {
        epoch: "test".into(),
        revision: 2
    }))
    .is_none());
}

/// In project mode, archiving a project header archives every live session mapping to that
/// repo, even though their stored `group_path` differs from the synthetic project name.
#[test]
#[serial]
fn test_archive_selected_group_project_mode() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();

    // Two sessions sharing one repo, one session in a different repo.
    let a1 = Instance::new("alpha-1", "/tmp/alpha");
    let a2 = Instance::new("alpha-2", "/tmp/alpha");
    let b1 = Instance::new("beta-1", "/tmp/beta");
    let instances = vec![a1, a2, b1];
    storage
        .update(|i, g| {
            *i = instances.to_vec();
            *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
            Ok(())
        })
        .unwrap();

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.group_by = crate::session::config::GroupByMode::Project;
    view.flat_items = view.build_flat_items();

    // Select the "alpha" project header.
    for (i, item) in view.flat_items.iter().enumerate() {
        if let Item::Group { path, .. } = item {
            if path == "alpha" {
                view.cursor = i;
                view.update_selected();
                break;
            }
        }
    }
    assert_eq!(view.selected_group.as_deref(), Some("alpha"));
    assert_eq!(view.active_sessions_in_selected_group().len(), 2);

    let mut respond = view.session_feed.command_driver_for_test();
    view.archive_selected_group().unwrap();
    let submitted: std::collections::HashSet<_> = (0..2)
        .map(|_| {
            let (id, mutation) = respond(Ok(crate::daemon::RuntimeCursor {
                epoch: "test".into(),
                revision: 2,
            }))
            .unwrap();
            assert!(
                matches!(mutation, crate::daemon::SessionMutation::Archive(body) if body.archived)
            );
            id
        })
        .collect();
    let expected: std::collections::HashSet<_> = view
        .instances()
        .filter(|row| row.project_path == "/tmp/alpha")
        .map(|row| row.id.clone())
        .collect();
    assert_eq!(submitted, expected);
}

/// Under Repository, rename and delete refuse every header, naming a nested Group as the
/// user's own rather than as automatic.
#[test]
#[serial]
fn repository_mode_header_refusals_name_what_was_selected() {
    let (_temp, _guard) = test_home();
    let mut view = test_view(Some("test"));
    view.group_by = crate::session::config::GroupByMode::Project;
    let archived = crate::session::archived_project_sub_path("alpha");
    for (path, title) in [
        ("alpha", "Cannot Modify Repository Headers"),
        (archived.as_str(), "Cannot Modify Repository Headers"),
        ("alpha/work", "Switch to Groups to Manage"),
    ] {
        for open in [
            HomeView::open_rename_for_selected,
            HomeView::open_delete_for_selected,
        ] {
            view.info_dialog = None;
            view.selected_group = Some(path.to_string());
            open(&mut view);
            assert_eq!(
                view.info_dialog.as_ref().map(|d| d.title()),
                Some(title),
                "{path}"
            );
        }
    }
}

/// The group-level prompt opens a confirmation carrying the `archive_group` action and
/// counts only active members, and no-ops silently when nothing is left to archive.
#[test]
#[serial]
fn test_prompt_archive_selected_group() {
    let mut env = create_test_env_with_group_sessions();

    for (i, item) in env.view.flat_items.iter().enumerate() {
        if let Item::Group { path, .. } = item {
            if path == "work" {
                env.view.cursor = i;
                env.view.update_selected();
                break;
            }
        }
    }

    env.view.prompt_archive_selected_group();
    assert_eq!(
        env.view.confirm_dialog.as_ref().map(|d| d.action()),
        Some("archive_group")
    );

    // A confirmation submits to the daemon; only the published archive markers
    // make a second prompt a no-op.
    env.view.confirm_dialog = None;
    with_canonical_group_archive(&mut env, |env| {
        env.view.archive_selected_group().unwrap();
    });
    env.view.selected_group = Some("work".to_string());
    assert!(env.view.active_sessions_in_selected_group().is_empty());
    env.view.prompt_archive_selected_group();
    assert!(env.view.confirm_dialog.is_none());
}

#[tokio::test]
#[serial]
async fn test_delete_group_with_sessions_updates_groups_field() {
    use crate::tui::dialogs::GroupDeleteOptions;

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();
    let other_storage = Storage::new_unwatched("other").unwrap();

    let project = temp.path().join("work");
    std::fs::create_dir(&project).unwrap();
    let mut hidden = Instance::new("hidden-trash-member", &project.to_string_lossy());
    hidden.group_path = "work/projects".to_string();
    hidden.trash();
    hidden.lifecycle_generation = 1;
    hidden.lifecycle_reservation = Some(LifecycleReservation {
        op: LifecycleOperation::Launch,
        generation: 1,
        at: crate::time::Timestamp::now(),
    });
    storage
        .update(|instances, groups| {
            instances.push(hidden);
            groups.extend([
                Group::new("work", "work"),
                Group::new("projects", "work/projects"),
                Group::new("workbench", "workbench"),
            ]);
            Ok(())
        })
        .unwrap();
    other_storage
        .update(|_, groups| {
            groups.extend([
                Group::new("work", "work"),
                Group::new("projects", "work/projects"),
            ]);
            Ok(())
        })
        .unwrap();

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    let state = native_state(&["test", "other"]).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    for (i, item) in view.flat_items.iter().enumerate() {
        if let Item::Group {
            path,
            session_count,
            ..
        } = item
        {
            if path == "work" {
                assert_eq!(*session_count, 0, "trashed members stay hidden");
                view.cursor = i;
                view.update_selected();
                break;
            }
        }
    }
    assert_eq!(view.selected_group.as_deref(), Some("work"));
    assert_eq!(view.selected_group_profile.as_deref(), Some("test"));

    let options = GroupDeleteOptions {
        action: crate::tui::dialogs::GroupDeleteAction::DeleteSessions,
        delete_worktrees: false,
        delete_branches: false,
        delete_containers: false,
        force_delete_worktrees: false,
    };
    let mutation = || {
        crate::daemon::NamespaceMutation::DeleteGroup(crate::daemon::DeleteGroupBody {
            group: crate::daemon::GroupLocation {
                profile: "test".into(),
                path: "work".into(),
            },
            mode: crate::daemon::DeleteGroupMode::DeleteSessions,
            cleanup: crate::daemon::DeleteSessionBody {
                keep_scratch: false,
                ..Default::default()
            },
        })
    };
    let before = payload_bytes("test");
    settle_namespace(&state, &mut view, mutation(), |view| {
        view.delete_group_with_sessions(&options)
    })
    .await
    .expect_err("a fresh reservation rejects the entire group transaction");
    assert_eq!(payload_bytes("test"), before);
    assert!(
        view.info_dialog.is_some(),
        "the definitive busy rejection is surfaced"
    );
    let rejected = storage.load().unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].group_path, "work/projects");
    assert!(view.group_trees["test"].group_exists("work"));
    assert!(view.group_trees["test"].group_exists("work/projects"));
    assert_ne!(rejected[0].status, Status::Deleting);
    // A subsequent operator action can run once the real lifecycle claim ended.
    storage
        .update(|instances, _| {
            instances[0].lifecycle_reservation = None;
            Ok(())
        })
        .unwrap();
    refresh_native_fixture(&state, &mut view).await;
    view.info_dialog = None;
    view.selected_group = Some("work".into());
    view.selected_group_profile = Some("test".into());
    settle_namespace(&state, &mut view, mutation(), |view| {
        view.delete_group_with_sessions(&options)
    })
    .await
    .unwrap();
    assert!(
        storage.load().unwrap().is_empty(),
        "unclaimed trashed member is actually purged"
    );

    refresh_native_fixture(&state, &mut view).await;
    let tree = view.group_trees.get("test").unwrap();
    assert!(!tree.group_exists("work"));
    assert!(!tree.group_exists("work/projects"));
    assert!(tree.group_exists("workbench"), "near-prefix group removed");

    let (_, groups) = storage.load_with_groups().unwrap();
    assert!(!groups
        .iter()
        .any(|group| group.path == "work" || group.path.starts_with("work/")));
    assert!(groups.iter().any(|group| group.path == "workbench"));
    let (_, other_groups) = other_storage.load_with_groups().unwrap();
    assert!(other_groups.iter().any(|group| group.path == "work"));
    assert!(other_groups
        .iter()
        .any(|group| group.path == "work/projects"));
    let mut creating = Instance::new("creating-member", "/tmp/creating");
    creating.source_profile = "test".to_string();
    creating.group_path = "creating".to_string();
    creating.status = Status::Creating;
    let creating_id = creating.id.clone();
    view.add_instance(creating);
    view.rebuild_group_trees();
    view.selected_group = Some("creating".to_string());
    view.selected_group_profile = Some("test".to_string());
    view.info_dialog = None;

    let before = payload_bytes("test");
    view.delete_group_with_sessions(&options)
        .expect_err("creating member refuses deletion");
    assert_eq!(payload_bytes("test"), before);
    assert_eq!(view.selected_group.as_deref(), Some("creating"));

    view.mutate_instance(&creating_id, |instance| {
        instance.status = Status::Deleting;
    });
    assert_eq!(payload_bytes("test"), before);
    assert!(!storage
        .load()
        .unwrap()
        .iter()
        .any(|instance| instance.id == creating_id));
}

#[tokio::test]
#[serial]
async fn test_group_collapsed_state_persists_across_reload() {
    let mut env = create_test_env_with_groups();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;

    let (group_idx, group_path) = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .find_map(|(i, item)| match item {
            Item::Group {
                path, collapsed, ..
            } => {
                assert!(!collapsed, "group should start expanded");
                Some((i, path.clone()))
            }
            _ => None,
        })
        .expect("should have a group");

    env.view.cursor = group_idx;
    env.view.update_selected();
    settle_namespace(
        &state,
        &mut env.view,
        crate::daemon::NamespaceMutation::CollapseGroup(crate::daemon::CollapseGroupBody {
            group: crate::daemon::GroupLocation {
                profile: "test".into(),
                path: group_path.clone(),
            },
            collapsed: true,
        }),
        |view| {
            view.handle_key(key(KeyCode::Enter), None);
            Ok(())
        },
    )
    .await
    .unwrap();
    if let Item::Group { collapsed, .. } = &env.view.flat_items[group_idx] {
        assert!(*collapsed, "group should be collapsed after Enter");
    }

    let (_, groups) = env
        .view
        .storages
        .get("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let fresh_tree =
        GroupTree::new_with_groups(&env.view.instances().cloned().collect::<Vec<_>>(), &groups);
    assert!(
        fresh_tree
            .get_all_groups()
            .iter()
            .find(|g| g.path == group_path)
            .expect("group should exist in storage")
            .collapsed,
        "collapsed state should be persisted to storage"
    );

    // Reload (simulates the periodic refresh); the group index may change.
    env.view.reload();
    let still_collapsed = env.view.flat_items.iter().find_map(|item| match item {
        Item::Group {
            path, collapsed, ..
        } if path == &group_path => Some(*collapsed),
        _ => None,
    });
    assert_eq!(
        still_collapsed,
        Some(true),
        "group should remain collapsed after reload"
    );
}

/// Repository header collapse must survive a restart. The headers are derived and have no
/// group record, so their state is written to `app_state` rather than the per-profile
/// GroupTree, and a fresh `HomeView` restores it. A collapse entry for a header that no
/// longer exists is pruned on save, so the persisted set cannot grow without bound.
#[test]
#[serial]
fn test_derived_group_collapsed_state_persists_to_config() {
    use crate::session::config::GroupByMode;

    let mut env = create_test_env_two_projects_mixed_attention();
    env.view.group_by = GroupByMode::Project;
    env.view.flat_items = env.view.build_flat_items();

    let (group_idx, group_path) = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .find_map(|(idx, item)| match item {
            Item::Group {
                path, collapsed, ..
            } => {
                assert!(!collapsed, "folder should start expanded");
                Some((idx, path.clone()))
            }
            _ => None,
        })
        .expect("a derived folder header");

    let saved_paths = || {
        crate::session::config::load_config()
            .unwrap()
            .expect("config should exist after collapse")
            .app_state
            .project_group_collapsed
    };

    // Enter routes through toggle_group_collapsed, which persists.
    env.view.cursor = group_idx;
    env.view.update_selected();
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(
        saved_paths().contains(&group_path),
        "the collapsed folder path should be persisted to app_state"
    );

    let fresh = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    assert_eq!(
        fresh.project_group_collapsed.get(&group_path).copied(),
        Some(true),
        "a relaunched HomeView should restore the collapsed folder"
    );

    env.view
        .project_group_collapsed
        .insert("/repos/deleted-ghost".to_string(), true);
    env.view.save_project_group_collapsed();
    let saved = saved_paths();
    assert!(
        saved.contains(&group_path),
        "a live collapsed folder must stay persisted"
    );
    assert!(
        !saved.iter().any(|p| p == "/repos/deleted-ghost"),
        "a collapse entry for a nonexistent folder must be pruned"
    );
}

/// `<` / `>` move the divider left / right by 5 from its default, so with the sidebar on
/// the right they grow / shrink the list, and the width clamps at the 10 / 80 bounds.
#[test]
#[serial]
fn test_list_width_steps_and_clamps() {
    use crate::session::config::SidebarPosition;
    // (sidebar position, width after `<`, width after `<` then `>` twice)
    for (position, after_left, after_right) in [
        (SidebarPosition::Left, 30, 40),
        (SidebarPosition::Right, 40, 30),
    ] {
        let mut env = create_test_env_empty();
        env.view.sidebar_position = position;
        assert_eq!(env.view.list_width, 35);
        env.view.handle_key(key(KeyCode::Char('<')), None);
        assert_eq!(env.view.list_width, after_left, "{position:?}: `<`");
        env.view.handle_key(key(KeyCode::Char('>')), None);
        env.view.handle_key(key(KeyCode::Char('>')), None);
        assert_eq!(env.view.list_width, after_right, "{position:?}: `>`");
    }

    let mut env = create_test_env_empty();

    env.view.list_width = 12;
    env.view.shrink_list();
    env.view.shrink_list();
    assert_eq!(env.view.list_width, 10, "shrink clamps at the minimum");

    env.view.list_width = 78;
    env.view.grow_list();
    env.view.grow_list();
    assert_eq!(env.view.list_width, 80, "grow clamps at the maximum");
}

/// The picker must not offer a repo the session already has, since the attach would be
/// rejected as a duplicate. With no registry entries there is nothing to offer and the
/// dialog says so rather than rendering an empty list. The picker is a modal, so it must
/// register in the overlay predicates gating scroll, right-click, footer clicks, drag start
/// and paste-burst routing; missing from them, the wheel moved the cursor underneath it and
/// right-click stacked a second menu on top.
#[test]
#[serial]
fn add_project_picker_opens_and_excludes_repos_already_on_the_session() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    assert!(!env.view.has_dialog(), "no dialog open yet");

    env.view.open_add_project_for_selected();
    let dialog = env
        .view
        .attach_project_dialog
        .as_ref()
        .expect("picker should open for a selected session");
    assert_eq!(dialog.session_id(), id);
    // The fixture registers no projects, so every candidate is filtered out or
    // absent; either way the picker reports that rather than showing a list.
    assert!(dialog.is_empty());
    assert!(env.view.has_dialog());
    assert!(env.view.has_non_live_send_overlay());

    // Esc closes without attaching.
    env.view.handle_key(key(KeyCode::Esc), None);
    assert!(env.view.attach_project_dialog.is_none());
    assert!(!env.view.has_dialog());
    assert!(!env.view.has_non_live_send_overlay());
    assert!(
        env.view
            .get_instance(&id)
            .is_some_and(|i| i.all_repos().is_empty()),
        "cancelling must not attach anything"
    );
}

/// Attaching bounces the worker and creates a worktree, so the picker refuses the same
/// lifecycle states every sibling mutator refuses. The context menu offers the row
/// unconditionally, so this gate is the only thing stopping an archived or mid-turn
/// session. A scratch session has no repo of its own, so it is refused too rather than
/// opening a list where every choice would be rejected by `attach_project::plan`.
#[test]
#[serial]
fn add_project_picker_refuses_shelved_and_mid_turn_sessions() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());

    // `Waiting` and `Starting` are turns in flight too, which is why the gate reuses
    // `Status::blocks_worktree_edit()`: SIGTERMing a `Waiting` worker throws away a pending
    // approval.
    for status in [
        crate::session::Status::Creating,
        crate::session::Status::Deleting,
        crate::session::Status::Running,
        crate::session::Status::Waiting,
        crate::session::Status::Starting,
    ] {
        env.view.mutate_instance(&id, |inst| inst.status = status);
        env.view.info_dialog = None;
        env.view.open_add_project_for_selected();
        assert!(
            env.view.attach_project_dialog.is_none(),
            "picker must not open for status {status:?}"
        );
        assert!(
            env.view.info_dialog.is_some(),
            "the refusal must be visible for status {status:?}, not a silent no-op"
        );
    }

    // Archived: agent is deliberately stopped, so a worktree here reads nothing.
    env.view
        .mutate_instance(&id, |inst| inst.status = crate::session::Status::Idle);
    env.view.mutate_instance(&id, |inst| inst.archive());
    env.view.info_dialog = None;
    env.view.open_add_project_for_selected();
    assert!(env.view.attach_project_dialog.is_none());
    assert!(env.view.info_dialog.is_some());

    env.view.mutate_instance(&id, |inst| {
        inst.unarchive();
        inst.scratch = true;
    });
    env.view.info_dialog = None;
    env.view.open_add_project_for_selected();
    assert!(env.view.attach_project_dialog.is_none());
    assert!(env.view.info_dialog.is_some());

    // Idle, unshelved and not scratch: the picker opens.
    env.view.mutate_instance(&id, |inst| inst.scratch = false);
    env.view.info_dialog = None;
    env.view.open_add_project_for_selected();
    assert!(
        env.view.attach_project_dialog.is_some(),
        "an idle, unshelved session must be attachable"
    );
}

/// The attach runs on a background poller, so dispatch must return without touching git:
/// `git worktree add` plus a fetch and submodule init on the render thread froze the UI for
/// the whole attach. A second dispatch for the same session is refused, since it would race
/// the first one's worktree creation and worker bounce.
#[tokio::test]
#[serial]
async fn add_project_admission_refuses_second_attach_until_canonical_completion() {
    for succeeds in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        let (main, _main_repo) = crate::git::test_support::init_repo();
        let (incoming, _incoming_repo) = crate::git::test_support::init_repo();
        let row = Instance::new("feature", main.path().to_str().unwrap());
        let id = row.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("attach", vec![row]);
        let state = native_state(&["attach"]).await;
        let mut view = HomeView::new_for_test(
            Some("attach".into()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        apply_published(&mut view, &state).await;
        let before = payload_bytes("attach");
        let project = if succeeds {
            incoming.path()
        } else {
            main.path()
        };
        let expected = crate::tui::session_feed::SessionRequest::AttachProject(
            crate::daemon::AttachProjectBody {
                project: project.to_string_lossy().into_owned(),
                attach_existing_branch: false,
            },
        );
        let result = super::pickers_groups_sort::settle_row_command(
            &state,
            &mut view,
            &id,
            expected,
            |view| {
                view.add_project_to_session(&id, project)?;
                assert!(view.add_project_to_session(&id, incoming.path()).is_err());
                assert_eq!(payload_bytes("attach"), before);
                assert!(view.get_instance(&id).unwrap().all_repos().is_empty());
                Ok(())
            },
        )
        .await;
        assert_eq!(result.is_ok(), succeeds);
        assert!(
            !view.session_feed.any_pending(),
            "completion consumes attach admission (the live-lane assertion ran inside settle_row_command)"
        );
        let stored = crate::server::test_support::load_instances_from_disk_for_test("attach")
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        if succeeds {
            let incoming_path = incoming.path().canonicalize().unwrap();
            assert!(stored
                .all_repos()
                .iter()
                .any(|repo| std::path::Path::new(&repo.main_repo_path) == incoming_path));
            for repo in stored.all_repos() {
                assert!(std::path::Path::new(&repo.worktree_path)
                    .join(".git")
                    .exists());
            }
            assert_eq!(
                serde_json::to_value(view.get_instance(&id).unwrap().workspace_info.clone())
                    .unwrap(),
                serde_json::to_value(stored.workspace_info).unwrap()
            );
        } else {
            assert_eq!(payload_bytes("attach"), before);
            assert!(stored.all_repos().is_empty());
            assert!(view.info_dialog.is_some());
        }
    }
}

/// The completion path clears the marker and replaces the progress dialog for both
/// outcomes; without the clear, one failed attach would leave the session permanently
/// unattachable.
#[tokio::test]
#[serial]
async fn attach_project_receipts_publish_real_git_and_release_admission() {
    for succeeds in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        let (main, _main_repo) = crate::git::test_support::init_repo();
        let (incoming, _incoming_repo) = crate::git::test_support::init_repo();
        let row = Instance::new("feature", main.path().to_str().unwrap());
        let id = row.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("attach", vec![row]);
        let state = native_state(&["attach"]).await;
        let mut view = HomeView::new_for_test(
            Some("attach".into()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        apply_published(&mut view, &state).await;
        let before = payload_bytes("attach");
        let project = if succeeds {
            incoming.path()
        } else {
            main.path()
        };
        let expected = crate::tui::session_feed::SessionRequest::AttachProject(
            crate::daemon::AttachProjectBody {
                project: project.to_string_lossy().into_owned(),
                attach_existing_branch: false,
            },
        );
        let result = super::pickers_groups_sort::settle_row_command(
            &state,
            &mut view,
            &id,
            expected,
            |view| {
                view.add_project_to_session(&id, project)?;

                assert_eq!(payload_bytes("attach"), before);
                assert!(view.get_instance(&id).unwrap().all_repos().is_empty());
                Ok(())
            },
        )
        .await;
        assert_eq!(result.is_ok(), succeeds);
        assert!(
            !view.session_feed.any_pending(),
            "completion consumes attach admission"
        );
        let stored = crate::server::test_support::load_instances_from_disk_for_test("attach")
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        if succeeds {
            let incoming_path = incoming.path().canonicalize().unwrap();
            assert!(stored
                .all_repos()
                .iter()
                .any(|repo| std::path::Path::new(&repo.main_repo_path) == incoming_path));
            for repo in stored.all_repos() {
                assert!(std::path::Path::new(&repo.worktree_path)
                    .join(".git")
                    .exists());
            }
            assert_eq!(
                serde_json::to_value(view.get_instance(&id).unwrap().workspace_info.clone())
                    .unwrap(),
                serde_json::to_value(stored.workspace_info).unwrap()
            );
        } else {
            assert_eq!(payload_bytes("attach"), before);
            assert!(stored.all_repos().is_empty());
            assert!(view.info_dialog.is_some());
        }
    }
}

#[test]
#[serial]
fn test_shift_o_opens_sort_picker_in_strict_mode() {
    // The SortPicker binding lists Shift+O for strict mode, so it must resolve to the sort
    // picker rather than falling through to the typing-guard.
    use crate::session::config::SortOrder;

    let mut env = create_test_env_with_mixed_sessions();
    env.view.strict_hotkeys = true;
    assert_eq!(env.view.sort_order, SortOrder::Custom);

    // Shift+O: opens the sort picker.
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT), None);
    assert!(env.view.sort_picker_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);

    // Some terminals drop the SHIFT modifier and send bare uppercase. Cover
    // that too.
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('O'), KeyModifiers::NONE), None);
    assert!(env.view.sort_picker_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);

    // Ctrl+o also opens the picker in strict mode.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        None,
    );
    assert!(env.view.sort_picker_dialog.is_some());
    env.view.handle_key(key(KeyCode::Esc), None);

    // Plain lowercase 'o' must not cycle sort in strict mode: it falls through to the
    // typing-guard per the "no destructive lowercase" rule. A single unguarded
    // `Char('o') => cycle` arm silently changed the sort whenever the user typed it as text.
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), None);
    assert!(env.view.sort_picker_dialog.is_none());

    // Sort order is unchanged because no selection was confirmed.
    assert_eq!(env.view.sort_order, SortOrder::Custom);
    // Sanity: message dialog must NOT have been opened as a side effect.
    assert!(env.view.send_message_dialog.is_none());
}

#[tokio::test]
#[serial]
async fn test_strict_mode_h_collapses_group() {
    // The help overlay lists "h/←" for Collapse group in strict mode, so bare `h` must walk
    // through dispatch and collapse the cursor's group, mirroring `l`/Right. Without the
    // explicit `Char('h')` arm it would fall into the typing-guard and open compose.
    let mut env = create_test_env_with_groups();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.strict_hotkeys = true;

    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { .. }))
        .expect("setup should produce a group");

    if let Item::Group { collapsed, .. } = &env.view.flat_items[group_idx] {
        assert!(!collapsed, "group should start expanded");
    }
    env.view.cursor = group_idx;
    env.view.update_selected();

    let group = env
        .view
        .canonical_group_location(env.view.selected_group.as_deref().unwrap())
        .unwrap();
    settle_namespace(
        &state,
        &mut env.view,
        crate::daemon::NamespaceMutation::CollapseGroup(crate::daemon::CollapseGroupBody {
            group,
            collapsed: true,
        }),
        |view| {
            view.handle_key(key(KeyCode::Char('h')), None);
            Ok(())
        },
    )
    .await
    .unwrap();

    if let Item::Group { collapsed, .. } = &env.view.flat_items[group_idx] {
        assert!(
            *collapsed,
            "bare 'h' in strict mode must collapse the group"
        );
    }
    assert!(
        env.view.pending_paste.is_none(),
        "bare 'h' in strict mode must not leak into the typing-guard catch-all"
    );
}

#[tokio::test]
#[serial]
async fn test_non_strict_h_snoozes_a_session_and_collapses_a_group() {
    // On a session `h` opens the snooze duration dialog; on a group header it falls through
    // to the `Left | Char('h')` collapse.
    let mut env = create_test_env_with_groups();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.strict_hotkeys = false;

    let session_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { .. }))
        .expect("setup should produce a session");
    env.view.cursor = session_idx;
    env.view.update_selected();
    env.view.handle_key(key(KeyCode::Char('h')), None);
    assert!(
        env.view.snooze_duration_dialog.is_some(),
        "`h` on a session must open the snooze duration dialog"
    );
    // Tear the dialog back down so the next handle_key doesn't get swallowed by dialog input.
    env.view.snooze_duration_dialog = None;
    env.view.pending_snooze_session = None;

    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { .. }))
        .expect("setup should produce a group");
    env.view.cursor = group_idx;
    env.view.update_selected();
    let group = env
        .view
        .canonical_group_location(env.view.selected_group.as_deref().unwrap())
        .unwrap();
    settle_namespace(
        &state,
        &mut env.view,
        crate::daemon::NamespaceMutation::CollapseGroup(crate::daemon::CollapseGroupBody {
            group,
            collapsed: true,
        }),
        |view| {
            view.handle_key(key(KeyCode::Char('h')), None);
            Ok(())
        },
    )
    .await
    .unwrap();
    if let Item::Group { collapsed, .. } = &env.view.flat_items[group_idx] {
        assert!(
            *collapsed,
            "non-strict 'h' on a group must collapse it, not snooze"
        );
    }
}

#[test]
#[serial]
fn test_non_strict_w_jumps_to_next_waiting() {
    // #1524: in non-strict mode `w` must jump to the next waiting/idle session (#796) rather
    // than snoozing the cursor's session. Snooze lives on `h`/`H`.
    use crate::session::Status;

    let (mut env, running, _waiting) = env_running_then_waiting();
    env.view.cursor = running;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('w')), None);

    assert!(
        env.view.snooze_duration_dialog.is_none(),
        "`w` must jump, not open the snooze dialog"
    );
    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => env.view.get_instance(id).map(|i| i.status),
        _ => None,
    };
    assert_eq!(
        landed,
        Some(Status::Waiting),
        "`w` should land the cursor on the Waiting session"
    );
}

#[test]
#[serial]
fn test_non_strict_w_on_running_jumps_to_idle() {
    use crate::session::Status;

    let (mut env, running, _idle) = env_running_then_idle();
    env.view.cursor = running;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('w')), None);

    assert!(
        env.view.snooze_duration_dialog.is_none(),
        "`w` on a Running session must jump, not open the snooze dialog"
    );
    let landed = match env.view.flat_items.get(env.view.cursor) {
        Some(Item::Session { id, .. }) => env.view.get_instance(id).map(|i| i.status),
        _ => None,
    };
    assert_eq!(
        landed,
        Some(Status::Idle),
        "`w` should fall back to the available Idle session"
    );
}

#[test]
#[serial]
fn test_non_strict_w_cycles_through_all_idle_sessions() {
    use crate::session::config::GroupByMode;
    use crate::session::Status;

    let mut env = create_test_env_empty();
    env.view.strict_hotkeys = false;
    env.view.group_by = GroupByMode::Group;
    env.view.idle_decay_window = std::time::Duration::ZERO;

    for (index, minutes_ago) in [5, 10, 15, 20].into_iter().enumerate() {
        let title = format!("idle-{index}");
        let path = format!("/tmp/idle-{index}");
        let mut inst = Instance::new(&title, &path);
        inst.source_profile = "test".to_string();
        inst.status = Status::Idle;
        inst.last_accessed_at =
            Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(minutes_ago));
        env.view.add_instance(inst);
    }
    env.view.flat_items = env.view.build_flat_items();
    env.view.update_selected();

    let session_ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(session_ids.len(), 4);

    let start = session_ids[0].clone();
    env.view.select_session_by_id(&start);
    let mut expected = session_ids[1..].to_vec();
    expected.push(start);

    let mut visited = Vec::new();
    for _ in 0..expected.len() {
        env.view.handle_key(key(KeyCode::Char('w')), None);
        visited.push(
            env.view
                .selected_session
                .clone()
                .expect("w should select an idle session"),
        );
    }

    assert_eq!(
        visited, expected,
        "repeated w presses must walk idle rows in list order"
    );
}

#[test]
#[serial]
fn test_non_strict_w_on_collapsed_project_group_reveals_idle() {
    use crate::session::config::GroupByMode;
    use crate::session::Status;

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();

    let mut alpha_idle = Instance::new("alpha-idle", "/repos/alpha");
    alpha_idle.status = Status::Idle;
    let alpha_id = alpha_idle.id.clone();
    let mut beta_running = Instance::new("beta-running", "/repos/beta");
    beta_running.status = Status::Running;
    let instances = vec![alpha_idle, beta_running];
    storage
        .update(|i, g| {
            *i = instances.to_vec();
            *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
            Ok(())
        })
        .unwrap();

    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.strict_hotkeys = false;
    view.group_by = GroupByMode::Project;
    view.project_group_collapsed
        .insert("alpha".to_string(), true);
    view.flat_items = view.build_flat_items();

    let alpha_group = view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { name, collapsed, .. } if name == "alpha" && *collapsed))
        .expect("collapsed alpha project group");
    assert!(
        !view
            .flat_items
            .iter()
            .any(|item| matches!(item, Item::Session { id, .. } if id == &alpha_id)),
        "precondition: alpha idle session should be hidden by the collapsed group"
    );
    view.cursor = alpha_group;
    view.update_selected();

    view.handle_key(key(KeyCode::Char('w')), None);

    assert!(
        view.snooze_duration_dialog.is_none(),
        "`w` on a collapsed group must jump, not open the snooze dialog"
    );
    assert_eq!(view.selected_session.as_deref(), Some(alpha_id.as_str()));
    assert!(
        view.flat_items
            .iter()
            .any(|item| matches!(item, Item::Session { id, .. } if id == &alpha_id)),
        "jumping to a hidden idle session should reveal its project group"
    );
}

#[test]
#[serial]
fn test_strict_mode_ctrl_g_opens_group_picker() {
    // The GroupBy binding is Ctrl+G in strict mode and must open the group picker, while
    // bare 'g' still falls into the typing-guard and lands in pending_paste.
    use crate::session::config::GroupByMode;

    let mut env = create_test_env_with_sessions(3);
    env.view.strict_hotkeys = true;
    env.view.group_by = GroupByMode::Group;

    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.group_picker_dialog.is_some(),
        "Ctrl+G in strict mode should open the group picker"
    );
    assert!(
        env.view.pending_paste.is_none(),
        "Ctrl+G must not leak into the typing-guard catch-all"
    );
    // Up + Enter switches to Repository.
    env.view.handle_key(key(KeyCode::Up), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.group_by, GroupByMode::Project);

    env.view.handle_key(key(KeyCode::Char('g')), None);
    assert!(
        env.view.group_picker_dialog.is_none(),
        "bare 'g' in strict mode must NOT open the group picker (typing-guard contract)"
    );
    assert_eq!(
        env.view.group_by,
        GroupByMode::Project,
        "bare 'g' in strict mode must NOT change group-by (typing-guard contract)"
    );
    assert_eq!(
        env.view.pending_paste.as_deref(),
        Some("g"),
        "bare 'g' in strict mode falls through to the typing-guard catch-all"
    );
}

#[test]
#[serial]
fn test_strict_mode_ctrl_t_and_ctrl_n_reach_secondary_actions() {
    // normalize_strict_key used to fold Ctrl+T -> 'T' and Ctrl+N -> 'N', colliding with the
    // Shift+T / Shift+N primary arms and leaving the Ctrl secondary arms (quick-attach
    // terminal, new-from-selection) unreachable. Both chords must keep CTRL.
    let mut env = create_test_env_with_sessions(1);
    env.view.strict_hotkeys = true;
    env.view.cursor = 0;
    env.view.update_selected();

    // Shift+T toggles the view (primary action), no terminal attach.
    assert_eq!(env.view.view_mode, ViewMode::Structured);
    let shift_t = env
        .view
        .handle_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT), None);
    assert_eq!(env.view.view_mode, ViewMode::Terminal);
    assert!(
        !matches!(shift_t, Some(Action::AttachTerminal(_, _))),
        "Shift+T must toggle view, not attach terminal"
    );
    // Reset to Structured view.
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT), None);
    assert_eq!(env.view.view_mode, ViewMode::Structured);

    // Ctrl+T quick-attaches the paired terminal (secondary action) and must
    // NOT toggle the view.
    let ctrl_t = env.view.handle_key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        matches!(ctrl_t, Some(Action::AttachTerminal(_, _))),
        "Ctrl+T in strict mode must quick-attach the paired terminal"
    );
    assert_eq!(
        env.view.view_mode,
        ViewMode::Structured,
        "Ctrl+T must not toggle the view"
    );

    // Shift+N opens the plain new-session dialog (no prefill from selection).
    assert!(env.view.new_dialog.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT), None);
    assert!(
        env.view.new_dialog.is_some(),
        "Shift+N must open the new-session dialog"
    );
    env.view.new_dialog = None;

    // Ctrl+N opens the new-from-selection dialog. It also routes through
    // open_new_session_dialog, so the dialog opening with CTRL intact is what proves the
    // secondary arm fired.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.new_dialog.is_some(),
        "Ctrl+N in strict mode must open the new-from-selection dialog"
    );
}

#[test]
#[serial]
fn test_strict_mode_ctrl_d_r_p_reach_secondary_actions() {
    // normalize_strict_key used to fold Ctrl+D/R/P to bare 'D'/'R'/'P', colliding with the
    // Shift+letter primary arms, so Ctrl+D fired delete instead of diff, Ctrl+R rename
    // instead of serve, and the projects arm was orphaned. All three must keep CTRL.
    let mut env = create_test_env_with_sessions(1);
    disable_delete_to_trash();
    env.view.strict_hotkeys = true;
    env.view.cursor = 0;
    env.view.update_selected();

    // Shift+D opens the delete confirmation (primary uppercase action).
    assert!(env.view.unified_delete_dialog.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT), None);
    assert!(
        env.view.unified_delete_dialog.is_some(),
        "Shift+D must open the delete dialog"
    );
    env.view.unified_delete_dialog = None;

    // Ctrl+D routes to diff, not delete. The test session's path is not a real worktree, so
    // the diff view may fail to open or open empty; either way Ctrl+D must never reach
    // open_delete_for_selected. Clear any takeover it leaves so the next keypress lands.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.unified_delete_dialog.is_none(),
        "Ctrl+D in strict mode must NOT open the delete dialog (it targets diff)"
    );
    env.view.diff_view = None;
    env.view.info_dialog = None;

    // Shift+R opens the rename dialog (primary uppercase action).
    assert!(env.view.rename_dialog.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), None);
    assert!(
        env.view.rename_dialog.is_some(),
        "Shift+R must open the rename dialog"
    );
    env.view.rename_dialog = None;

    // Ctrl+R routes to the serve arm, NOT rename.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.rename_dialog.is_none(),
        "Ctrl+R in strict mode must NOT open the rename dialog (it targets serve)"
    );
    assert!(
        env.view.connections_view.is_some(),
        "Ctrl+R opens Connections"
    );
    env.view.connections_view = None;

    // P follows the same relocation rule as D/R/T/N, so in strict mode Shift+P opens
    // projects and Ctrl+P opens profiles.
    assert!(env.view.projects_dialog.is_none());
    env.view
        .handle_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT), None);
    assert!(
        env.view.projects_dialog.is_some(),
        "Shift+P in strict mode must open the projects dialog"
    );
    assert!(
        env.view.profile_picker_dialog.is_none(),
        "Shift+P must not open the profile picker"
    );
    env.view.projects_dialog = None;

    // Ctrl+P opens the profile picker, NOT projects.
    assert!(env.view.profile_picker_dialog.is_none());
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.profile_picker_dialog.is_some(),
        "Ctrl+P in strict mode must open the profile picker"
    );
    assert!(
        env.view.projects_dialog.is_none(),
        "Ctrl+P must not open the projects dialog"
    );
}

#[test]
#[serial]
fn test_command_palette_diff_invokes_diff_in_strict_mode() {
    // The palette half of the strict-mode bug: the palette used to synthesize a keypress,
    // so picking "Open diff view" routed through Shift+D and fired delete. Entries now carry
    // an ActionId and run the action directly.
    let mut env = create_test_env_with_sessions(1);
    env.view.strict_hotkeys = true;
    env.view.cursor = 0;
    env.view.update_selected();

    // Open the palette and filter to the diff command.
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    assert!(
        env.view.command_palette.is_some(),
        "Ctrl+K opens the palette"
    );
    for ch in "diff view".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);

    // The diff action ran (opened the diff view, or raised an info dialog if the
    // temp path isn't a real git repo). Crucially, it did NOT delete.
    assert!(
        env.view.unified_delete_dialog.is_none(),
        "palette 'diff' in strict mode must not open the delete dialog"
    );
    assert!(
        env.view.diff_view.is_some() || env.view.info_dialog.is_some(),
        "palette 'diff' in strict mode must attempt to open the diff view"
    );
}

#[test]
#[serial]
fn test_command_palette_opens_suggested_sessions() {
    let mut env = create_test_env_with_sessions(1);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "suggested".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view.handle_key(key(KeyCode::Enter), None);
    assert!(env.view.suggestions_view.is_some());
}

#[test]
#[serial]
fn test_f5_and_e_both_open_restart_dialog() {
    // Pin the equivalence: F5 and `e`/`E` all open the restart dialog, which is what makes
    // the help overlay's "Restart session (also F5)" row honest.
    let mut env = create_test_env_with_sessions(1);
    env.view.cursor = 0;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::F(5)), None);
    let f5_opened = env.view.restart_dialog.is_some();
    env.view.restart_dialog = None;

    env.view.strict_hotkeys = false;
    env.view.handle_key(key(KeyCode::Char('e')), None);
    let lower_e_opened = env.view.restart_dialog.is_some();
    env.view.restart_dialog = None;

    env.view.strict_hotkeys = true;
    env.view.handle_key(key(KeyCode::Char('E')), None);
    let upper_e_opened = env.view.restart_dialog.is_some();

    assert!(f5_opened, "F5 should open the restart dialog");
    assert!(
        lower_e_opened,
        "non-strict 'e' should open the restart dialog"
    );
    assert!(upper_e_opened, "strict 'E' should open the restart dialog");
}

/// Titles of the sessions rendered under the "work" group header, in list order.
fn work_group_titles(view: &HomeView) -> Vec<&str> {
    let mut titles = Vec::new();
    let mut in_work_group = false;
    for item in &view.flat_items {
        match item {
            Item::Group { name, .. } => in_work_group = name == "work",
            Item::Session { id, .. } if in_work_group => {
                if let Some(inst) = view.get_instance(id) {
                    titles.push(inst.title.as_str());
                }
            }
            _ => {}
        }
    }
    titles
}

/// Sort order reaches the sessions inside a group: the picker's Name entry reorders the work
/// group, and with the picker open a mnemonic applies its order outright.
#[test]
#[serial]
fn test_o_key_flat_items_follow_sort_order() {
    use crate::session::config::SortOrder;

    let mut env = create_test_env_with_mixed_sessions();
    assert_eq!(env.view.sort_order, SortOrder::Custom);
    env.view.handle_key(key(KeyCode::Char('o')), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Down), None);
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.sort_order, SortOrder::Name);
    assert_eq!(work_group_titles(&env.view), ["Apple", "Mango", "Zebra"]);

    let mut env = create_test_env_with_mixed_sessions();
    for (letter, expected) in [
        ('a', SortOrder::Name),
        ('n', SortOrder::Newest),
        ('c', SortOrder::Custom),
        ('a', SortOrder::Name),
    ] {
        env.view.handle_key(key(KeyCode::Char('o')), None);
        env.view.handle_key(key(KeyCode::Char(letter)), None);
        assert_eq!(env.view.sort_order, expected, "{letter}");
    }
    assert_eq!(work_group_titles(&env.view), ["Apple", "Mango", "Zebra"]);
}

#[test]
#[serial]
fn test_o_key_clamps_cursor_when_list_shrinks() {
    use crate::session::config::SortOrder;
    use tui_input::Input;

    let mut env = create_test_env_with_mixed_sessions();
    let initial_items = env.view.flat_items.len();

    env.view.cursor = initial_items - 1;
    assert_eq!(env.view.cursor, initial_items - 1);

    // Set up a search query but don't activate search mode
    // (simulates having just exited search mode with matches)
    env.view.search_query = Input::new("work".to_string());
    env.view.update_search();
    let filtered_count = env.view.search_matches.len();
    assert!(filtered_count < initial_items);

    // Open the sort picker and pick Name.
    env.view.handle_key(key(KeyCode::Char('o')), None);
    env.view.handle_key(key(KeyCode::Char('a')), None);
    assert_eq!(env.view.sort_order, SortOrder::Name);

    let valid_max = env.view.flat_items.len().saturating_sub(1);
    assert!(env.view.cursor <= valid_max);
}

/// The unified view loads every profile as flat depth-0 rows with no profile headers; a
/// profile-filtered view loads only its own profile.
#[test]
#[serial]
fn test_all_profiles_view_loads_from_multiple_profiles() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    for (profile, instances) in [
        ("alpha", vec![Instance::new("Alpha Session", "/tmp/a")]),
        ("beta", vec![Instance::new("Beta Session", "/tmp/b")]),
    ] {
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|i, g| {
                *i = instances.to_vec();
                *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let mut profiles: Vec<&str> = view
        .instances()
        .map(|i| i.source_profile.as_str())
        .collect();
    profiles.sort_unstable();
    assert_eq!(profiles, ["alpha", "beta"]);
    assert_eq!(view.flat_items.len(), 2, "no profile headers");
    assert!(view
        .flat_items
        .iter()
        .all(|item| matches!(item, Item::Session { depth: 0, .. })));

    let tools = AvailableTools::with_tools(&["claude"]);
    let view = HomeView::new_for_test(
        Some("alpha".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    assert_eq!(view.instances().len(), 1);
    assert_eq!(view.instance_at(0).title, "Alpha Session");
    assert_eq!(view.instance_at(0).source_profile, "alpha");
}

/// Under Custom, Ctrl+Down swaps the session's workspace with the next row's in the shared
/// order, placing only its header's rows, and the list follows the snapshot that write
/// publishes.
#[tokio::test]
#[serial]
async fn test_ctrl_arrows_move_a_session_under_custom_sort() {
    use crate::session::config::SortOrder;
    use crate::tui::session_feed::ViewWrite;

    let mut env = create_test_env_with_mixed_sessions();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    // The Daemon's view, which the snapshot carries, so the list stays grouped by Groups.
    let (status, _, _) = request_with_headers(
        &state,
        "PATCH",
        "/api/sidebar-view",
        serde_json::to_value(crate::daemon::SidebarViewPatch {
            group_by: Some(crate::session::config::GroupByMode::Group),
            sort: Some(SortOrder::Custom),
            ..Default::default()
        })
        .unwrap(),
    )
    .await;
    assert!(status.is_success());
    apply_published(&mut env.view, &state).await;
    assert_eq!(
        (env.view.group_by, env.view.sort_order),
        (
            crate::session::config::GroupByMode::Group,
            SortOrder::Custom
        )
    );
    let original: Vec<String> = work_group_titles(&env.view)
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(original.len(), 3);
    let workspace = |view: &HomeView, title: &str| {
        view.get_instance(&custom_order_id_of(view, title))
            .unwrap()
            .workspace_id()
    };
    let (first, second) = (
        workspace(&env.view, &original[0]),
        workspace(&env.view, &original[1]),
    );
    let in_work: Vec<String> = original.iter().map(|t| workspace(&env.view, t)).collect();
    let mut expected: Vec<String> = env
        .view
        .session_feed
        .applied_snapshot()
        .unwrap()
        .contents
        .workspace_ordering
        .iter()
        .filter(|w| in_work.contains(w))
        .cloned()
        .collect();
    let (i, j) = (
        expected.iter().position(|w| *w == first).unwrap(),
        expected.iter().position(|w| *w == second).unwrap(),
    );
    expected.swap(i, j);
    let id = custom_order_id_of(&env.view, &original[0]);
    env.view.cursor = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id: row, .. } if *row == id))
        .unwrap();
    env.view.update_selected();

    let ctrl = |code| KeyEvent::new(code, KeyModifiers::CONTROL);
    // A second press before the first write shows would be built from the stale order.
    let writes = settle_view_writes(&state, &mut env.view, |view| {
        view.handle_key(ctrl(KeyCode::Down), None);
        view.handle_key(ctrl(KeyCode::Down), None);
    })
    .await;
    match writes.as_slice() {
        [ViewWrite::Ordering(patch)] => {
            assert_eq!(
                patch.order.as_ref(),
                Some(&expected),
                "the two rows swapped"
            );
            assert!(patch.repositories.is_none());
        }
        other => panic!("expected one shared-order write, the repeat deferred, got {other:?}"),
    }
    assert_eq!(
        work_group_titles(&env.view),
        [&original[1], &original[0], &original[2]]
    );
    assert_eq!(
        crate::session::load_workspace_ordering().unwrap().order,
        expected,
        "the swap reached the shared store"
    );

    settle_view_writes(&state, &mut env.view, |view| {
        view.handle_key(ctrl(KeyCode::Up), None);
    })
    .await;
    assert_eq!(work_group_titles(&env.view), original);
}

/// Under the Name sort, Ctrl+Down starts the Custom order from the rows on screen: it commits
/// that order with the two rows swapped and the Groups headers on screen, then switches the
/// shared sort to Custom.
#[tokio::test]
#[serial]
async fn test_ctrl_arrows_under_name_start_custom_from_the_screen_order() {
    use crate::session::config::SortOrder;
    use crate::tui::session_feed::ViewWrite;

    let mut env = create_test_env_with_mixed_sessions();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    let (status, _, _) = request_with_headers(
        &state,
        "PATCH",
        "/api/sidebar-view",
        serde_json::to_value(crate::daemon::SidebarViewPatch {
            group_by: Some(crate::session::config::GroupByMode::Group),
            sort: Some(SortOrder::Name),
            ..Default::default()
        })
        .unwrap(),
    )
    .await;
    assert!(status.is_success());
    apply_published(&mut env.view, &state).await;
    assert_eq!(env.view.sort_order, SortOrder::Name);
    assert_eq!(work_group_titles(&env.view), ["Apple", "Mango", "Zebra"]);
    let on_screen: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Session { id, .. } => env.view.get_instance(id).map(Instance::workspace_id),
            _ => None,
        })
        .collect();
    let workspace = |view: &HomeView, title: &str| {
        view.get_instance(&custom_order_id_of(view, title))
            .unwrap()
            .workspace_id()
    };
    let (apple, mango) = (workspace(&env.view, "Apple"), workspace(&env.view, "Mango"));
    let mut expected = on_screen.clone();
    let (i, j) = (
        expected.iter().position(|w| *w == apple).unwrap(),
        expected.iter().position(|w| *w == mango).unwrap(),
    );
    expected.swap(i, j);
    let id = custom_order_id_of(&env.view, "Apple");
    env.view.cursor = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id: row, .. } if *row == id))
        .unwrap();
    env.view.update_selected();

    let before = env.view.session_feed.applied_snapshot().unwrap();
    let profile = env.view.get_instance(&id).unwrap().source_profile.clone();
    let headers: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|item| match item {
            Item::Group {
                path, profile: p, ..
            } if p.as_deref().is_none_or(|p| p == profile)
                && !crate::session::is_within_archived_section(path)
                && !crate::session::is_within_trash_section(path) =>
            {
                Some(path.clone())
            }
            _ => None,
        })
        .collect();
    let body = serde_json::json!({"target": "session", "id": id, "profile": profile,
        "source_group": "work", "direction": "down", "headers": headers,
        "freeze": {"order": expected, "base": {
            "order": before.contents.placed_workspaces,
            "repositories": before.contents.repository_order},
            "groups": before.contents.profiles.iter().find(|p| p.name == profile).unwrap()
                .groups.iter().map(|g| g.path.clone()).collect::<Vec<_>>()}});

    // A refused move leaves the sort alone.
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    env.view
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL), None);
    let sent = respond(Err("refused".into())).expect("the move");
    let crate::daemon::NamespaceMutation::Reorder(sent) = sent else {
        panic!("expected the move");
    };
    assert_eq!(serde_json::to_value(sent).unwrap(), body);
    let mut capture = env.view.session_feed.view_write_driver_for_test();
    env.view.apply_session_feed();
    assert!(capture().is_none(), "no sort write follows a refused move");
    assert_eq!(env.view.sort_order, SortOrder::Name);
    env.view.info_dialog = None;

    // Undo waits for the move, whose commit alone switches the sort.
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    env.view
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL), None);
    env.view.undo_order_change().unwrap();
    assert_eq!(flash_text(&env.view), Some("The last move is still saving"));
    let (status, reply_headers, value) =
        request_with_headers(&state, "POST", "/api/reorder", body.clone()).await;
    assert!(status.is_success(), "{status}: {value}");
    let receipt = crate::daemon::MutationReceipt {
        cursor: receipt_cursor(&reply_headers),
        outcome: crate::daemon::NamespaceOutcome::Reordered(serde_json::from_value(value).unwrap()),
    };
    let sent = respond(Ok(receipt)).expect("the move");
    let crate::daemon::NamespaceMutation::Reorder(sent) = sent else {
        panic!("expected the move");
    };
    assert_eq!(serde_json::to_value(sent).unwrap(), body);
    let mut capture = env.view.session_feed.view_write_driver_for_test();
    apply_published(&mut env.view, &state).await;
    let switch = capture().expect("the switch to Custom");
    match &switch.write {
        ViewWrite::SidebarView(view) => {
            assert_eq!(view.sort, Some(SortOrder::Custom));
            assert_eq!(view.group_by, None);
        }
        other => panic!("expected the sort write, got {other:?}"),
    }
    let (status, reply_headers, value) = request_with_headers(
        &state,
        "PATCH",
        "/api/sidebar-view",
        serde_json::to_value(match &switch.write {
            ViewWrite::SidebarView(view) => view,
            _ => unreachable!(),
        })
        .unwrap(),
    )
    .await;
    assert!(status.is_success(), "{status}: {value}");
    switch.finish(Ok(receipt_cursor(&reply_headers)));
    apply_published(&mut env.view, &state).await;
    env.view.apply_session_feed();
    assert_eq!(
        crate::session::load_workspace_ordering().unwrap().order,
        expected
    );
    assert_eq!(env.view.sort_order, SortOrder::Custom);
    assert_eq!(work_group_titles(&env.view), ["Mango", "Apple", "Zebra"]);
    assert_eq!(
        flash_text(&env.view),
        Some("Switched to Custom (Undo in Ctrl+K)")
    );

    // Undo puts back the row and group orders the freeze replaced in one move. A refused
    // one leaves the sort alone and stays on offer.
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    env.view.undo_order_change().unwrap();
    let undo = match respond(Err("refused".into())) {
        Some(crate::daemon::NamespaceMutation::Reorder(undo)) => undo,
        _ => panic!("expected the restoring move"),
    };
    match &undo {
        crate::daemon::ReorderBody::Session {
            destination: None,
            headers: Some(groups),
            freeze: Some(freeze),
            ..
        } => {
            // Rows no move placed stay unplaced.
            assert_eq!(freeze.order, before.contents.placed_workspaces);
            assert_eq!(
                &body["freeze"]["groups"],
                &serde_json::to_value(groups).unwrap()
            );
        }
        other => panic!("expected the restoring move, got {other:?}"),
    }
    let mut capture = env.view.session_feed.view_write_driver_for_test();
    env.view.apply_session_feed();
    assert!(capture().is_none(), "no sort write follows a refused Undo");
    assert_eq!(env.view.sort_order, SortOrder::Custom);

    // Undo restores the order and the Name sort from before the move.
    let undo = serde_json::to_value(undo).unwrap();
    let (status, reply_headers, value) =
        request_with_headers(&state, "POST", "/api/reorder", undo.clone()).await;
    assert!(status.is_success(), "{status}: {value}");
    let receipt = crate::daemon::MutationReceipt {
        cursor: receipt_cursor(&reply_headers),
        outcome: crate::daemon::NamespaceOutcome::Reordered(serde_json::from_value(value).unwrap()),
    };
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    env.view.undo_order_change().unwrap();
    let sent = respond(Ok(receipt)).expect("the restoring move");
    let crate::daemon::NamespaceMutation::Reorder(sent) = sent else {
        panic!("expected the restoring move");
    };
    assert_eq!(serde_json::to_value(sent).unwrap(), undo);
    let mut capture = env.view.session_feed.view_write_driver_for_test();
    apply_published(&mut env.view, &state).await;
    let restore = capture().expect("the restored sort");
    let patch = match &restore.write {
        ViewWrite::SidebarView(view) => {
            assert_eq!(view.sort, Some(SortOrder::Name));
            serde_json::to_value(view).unwrap()
        }
        other => panic!("expected the sort write, got {other:?}"),
    };
    let (status, reply_headers, value) =
        request_with_headers(&state, "PATCH", "/api/sidebar-view", patch).await;
    assert!(status.is_success(), "{status}: {value}");
    restore.finish(Ok(receipt_cursor(&reply_headers)));
    apply_published(&mut env.view, &state).await;
    env.view.apply_session_feed();
    assert_eq!(
        crate::session::load_workspace_ordering().unwrap().order,
        before.contents.placed_workspaces
    );
    assert_eq!(env.view.sort_order, SortOrder::Name);
    assert_eq!(work_group_titles(&env.view), ["Apple", "Mango", "Zebra"]);
}

fn flash_text(view: &HomeView) -> Option<&str> {
    view.status_flash.as_ref().map(|flash| flash.text.as_str())
}

/// Alt+Down and Alt+Up walk the sessions the theme paints as attention-worthy: `Running`
/// (green) and the ones that just finished a turn (Idle inside the decay window). A session
/// that went idle long ago is skipped.
#[test]
#[serial]
fn test_alt_arrows_jump_between_just_finished_sessions() {
    use crate::session::Status;
    use crate::time::{Duration as SignedDuration, Timestamp};

    let mut env = create_test_env_with_mixed_sessions();
    env.view.idle_decay_window = std::time::Duration::from_secs(30 * 60);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(ids.len() >= 3);

    // One finished a minute ago and one is working; the one between them went idle yesterday.
    let fresh = Timestamp::now() - SignedDuration::minutes(1);
    let stale = Timestamp::now() - SignedDuration::days(1);
    for (idx, status, entered) in [
        (0, Status::Idle, Some(fresh)),
        (1, Status::Idle, Some(stale)),
        (2, Status::Running, None),
    ] {
        env.view.mutate_instance(&ids[idx], |inst| {
            inst.status = status;
            inst.idle_entered_at = entered;
        });
    }
    env.view.rebuild_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();

    env.view
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT), None);
    assert_eq!(
        env.view.selected_session,
        Some(ids[2].clone()),
        "walked past the stale row onto the working one"
    );

    env.view
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), None);
    assert_ne!(
        env.view.selected_session,
        Some(ids[1].clone()),
        "the session idle since yesterday is skipped"
    );
}

/// Under Groups, a session at the edge of its group is carried into the neighbouring one.
#[tokio::test]
#[serial]
async fn test_ctrl_arrows_carry_a_session_into_the_next_group() {
    use crate::session::config::{GroupByMode, SortOrder};

    let mut env = create_test_env_with_mixed_sessions();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    // The snapshot carries the Daemon's grouping; the carry is a Groups move.
    env.view.group_by = GroupByMode::Group;
    env.view.flat_items = env.view.build_flat_items();
    env.view.update_selected();
    env.view.apply_sort_order(SortOrder::Custom);

    let work_ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .filter(|id| {
            env.view
                .get_instance(id)
                .map(|s| s.group_path == "work")
                .unwrap_or(false)
        })
        .collect();
    assert!(work_ids.len() >= 2, "the fixture groups several sessions");
    let top = work_ids[0].clone();

    let cursor = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id, .. } if id == &top))
        .expect("the work group's first session");
    env.view.cursor = cursor;
    env.view.update_selected();

    // Above "work" sits the ungrouped bucket, so moving up leaves the group.
    assert_eq!(env.view.group_by, GroupByMode::Group);
    settle_reorder(&state, &mut env.view, -1).await.unwrap();
    assert_eq!(
        env.view.get_instance(&top).map(|i| i.group_path.clone()),
        Some(String::new()),
        "the session left its group"
    );
    let shown_in = |view: &HomeView, group: &str| -> Vec<String> {
        view.flat_items
            .iter()
            .filter_map(|i| match i {
                Item::Session { id, .. } => Some(id.clone()),
                _ => None,
            })
            .filter(|id| view.get_instance(id).is_some_and(|s| s.group_path == group))
            .collect()
    };
    let ungrouped = shown_in(&env.view, "");
    assert!(ungrouped.len() >= 2, "the fixture has ungrouped sessions");
    assert_eq!(
        ungrouped.last(),
        Some(&top),
        "moving up enters at the bottom"
    );

    settle_reorder(&state, &mut env.view, 1).await.unwrap();
    assert_eq!(
        shown_in(&env.view, "work").first(),
        Some(&top),
        "moving down enters at the top"
    );
}

/// Ctrl+Down on a group header moves that group past its sibling, and the new order is what
/// the list shows on the next rebuild.
#[tokio::test]
#[serial]
async fn test_ctrl_arrows_move_a_group_among_its_siblings() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "alpha"),
        instance_in("b1", "/tmp/b1", "beta"),
        instance_in("c1", "/tmp/c1", "gamma"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);

    let group_names = |view: &HomeView| -> Vec<String> {
        view.flat_items
            .iter()
            .filter_map(|i| match i {
                Item::Group { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    };
    let before = group_names(&env.view);
    assert_eq!(before, ["alpha", "beta", "gamma"], "fixture order");

    let header = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { name, .. } if name == "alpha"))
        .expect("alpha header");
    env.view.cursor = header;
    env.view.update_selected();
    assert_eq!(env.view.selected_group.as_deref(), Some("alpha"));

    settle_reorder(&state, &mut env.view, 1).await.unwrap();
    assert_eq!(group_names(&env.view), ["beta", "alpha", "gamma"]);

    env.view.rebuild_flat_items();
    assert_eq!(
        group_names(&env.view),
        ["beta", "alpha", "gamma"],
        "persisted"
    );
}

/// The last row of the last group has nowhere to go: Archived and Trash are sinks a session
/// reaches by being archived or trashed, never by being moved into them.
#[tokio::test]
#[serial]
async fn test_ctrl_down_stops_at_the_last_group() {
    use crate::session::config::SortOrder;

    let mut archived = instance_in("gone", "/tmp/gone", "alpha");
    archived.archive();
    let instances = [
        instance_in("a1", "/tmp/a1", "alpha"),
        instance_in("b1", "/tmp/b1", "beta"),
        archived,
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);
    assert!(
        env.view
            .flat_items
            .iter()
            .any(|i| matches!(i, Item::Group { name, .. } if name.contains("Archived"))),
        "the fixture shows an Archived section to move into"
    );

    let last = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .filter_map(|(idx, i)| match i {
            Item::Session { id, .. } => env
                .view
                .get_instance(id)
                .filter(|inst| inst.title == "b1")
                .map(|_| (idx, id.clone())),
            _ => None,
        })
        .next()
        .expect("b1 row");
    env.view.cursor = last.0;
    env.view.update_selected();

    let mut capture = env.view.session_feed.view_write_driver_for_test();
    for _ in 0..3 {
        env.view.move_row_at_cursor(1).unwrap();
    }
    assert!(capture().is_none(), "nothing was sent");
    assert!(
        env.view.pending_namespace_intent.is_none(),
        "no carry was sent"
    );

    assert_eq!(
        env.view.get_instance(&last.1).map(|i| i.group_path.clone()),
        Some("beta".to_string()),
        "stayed in the last real group"
    );
}

/// Inside a session the relay swallows every key until the exit chord, except the jump
/// keys: they mean "take me elsewhere", so they leave live mode and land on the next
/// working or just-finished session.
#[test]
#[serial]
fn test_alt_arrows_leave_live_send_before_jumping() {
    use crate::session::Status;
    use crate::time::{Duration as SignedDuration, Timestamp};

    let mut env = create_test_env_with_mixed_sessions();
    env.view.idle_decay_window = std::time::Duration::from_secs(30 * 60);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(ids.len() >= 3);

    env.view.mutate_instance(&ids[2], |inst| {
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - SignedDuration::minutes(1));
    });
    env.view.rebuild_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();
    env.view.live_send = Some(live_send_state(&ids[0], "relaying", "aoe_test_live_jump"));

    env.view
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT), None);

    assert!(env.view.live_send.is_none(), "left the relay");
    assert_eq!(
        env.view.selected_session,
        Some(ids[2].clone()),
        "and landed on the just-finished session"
    );
}

/// A peer's sidebar view can reshape the rows under an open palette or a live-send target:
/// the palette still jumps to the session it named, and live-send ends once a collapsed
/// header hides its target.
#[test]
#[serial]
fn test_a_peer_sidebar_view_keeps_palette_and_live_send_on_their_session() {
    use crate::session::config::{GroupByMode, SortOrder};

    let mut env = create_test_env_with_mixed_sessions();
    let id_of = |view: &HomeView, title: &str| {
        view.instances()
            .find(|i| i.title == title)
            .map(|i| i.id.clone())
            .unwrap()
    };
    let zebra = id_of(&env.view, "Zebra");
    env.view.mutate_instance(&zebra, |inst| {
        inst.created_at = crate::time::Timestamp::now() + crate::time::Duration::hours(1);
    });
    env.view
        .show_sidebar_view(GroupByMode::Group, SortOrder::Name);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "Zebra".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    let before = env.view.session_row(&zebra);
    env.view
        .show_sidebar_view(GroupByMode::Group, SortOrder::Newest);
    assert_ne!(env.view.session_row(&zebra), before, "the rows moved");
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.selected_session.as_deref(), Some(zebra.as_str()));

    env.view.live_send = Some(live_send_state(&zebra, "Zebra", "aoe_test_live_collapsed"));
    for tree in env.view.group_trees.values_mut() {
        tree.set_collapsed("work", true);
    }
    env.view
        .show_sidebar_view(GroupByMode::Group, SortOrder::Name);
    assert!(env.view.live_send.is_none(), "live-send ended");
}

/// A peer regroup under an open palette or a search with no match keeps rows, cursor and
/// selection consistent: a header pick from the other grouping selects nothing, even when
/// a header of the new grouping has the same path.
#[test]
#[serial]
fn test_a_peer_regroup_keeps_palette_header_picks_and_search_selection_consistent() {
    use crate::session::config::{GroupByMode, SortOrder};

    let instances = [
        instance_in("Alpha", "/tmp/work", ""),
        instance_in("Beta", "/tmp/zeta", "work"),
    ];
    let mut env = seeded_env(test_home(), &instances, false);
    env.view
        .show_sidebar_view(GroupByMode::Project, SortOrder::Name);
    let has_header = |view: &HomeView, path: &str| {
        view.flat_items
            .iter()
            .any(|i| matches!(i, Item::Group { path: p, .. } if p == path))
    };
    assert!(has_header(&env.view, "work"), "a Repository header `work`");
    let beta = env
        .view
        .instances()
        .find(|i| i.title == "Beta")
        .map(|i| i.id.clone())
        .unwrap();
    env.view.jump_to_session_id(&beta);
    env.view.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        None,
    );
    for ch in "Jump to group: work".chars() {
        env.view.handle_key(key(KeyCode::Char(ch)), None);
    }
    env.view
        .show_sidebar_view(GroupByMode::Group, SortOrder::Name);
    assert!(has_header(&env.view, "work"), "a manual Group `work`");
    env.view.handle_key(key(KeyCode::Enter), None);
    assert_eq!(env.view.selected_session.as_deref(), Some(beta.as_str()));
    assert_eq!(env.view.selected_group, None);

    env.view.search_active = true;
    env.view.search_query = Input::new("no such row".to_string());
    let before = env.view.session_row(&beta);
    env.view
        .show_sidebar_view(GroupByMode::Project, SortOrder::Name);
    assert!(env.view.search_matches.is_empty());
    assert_ne!(env.view.session_row(&beta), before, "the rows moved");
    assert_eq!(env.view.session_row(&beta), Some(env.view.cursor));
    assert_eq!(env.view.selected_session.as_deref(), Some(beta.as_str()));
}

/// Repository headers are derived from repo paths, so a row never crosses one: that would
/// persist a manual membership the list is not showing.
#[test]
#[serial]
fn test_row_moves_never_regroup_under_repository_grouping() {
    use crate::session::config::{GroupByMode, SortOrder};

    let instances = [
        instance_in("a1", "/tmp/alpha", "work"),
        instance_in("b1", "/tmp/beta", "work"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    env.view.apply_sort_order(SortOrder::Custom);
    env.view.group_by = GroupByMode::Project;
    env.view.rebuild_flat_items();

    let first = env
        .view
        .flat_items
        .iter()
        .enumerate()
        .find_map(|(idx, i)| match i {
            Item::Session { id, .. } => Some((idx, id.clone())),
            _ => None,
        })
        .expect("a session row");
    let membership = |view: &HomeView| -> Vec<String> {
        let (instances, _) = Storage::open_unwatched("test")
            .unwrap()
            .load_with_groups()
            .unwrap();
        let _ = view;
        instances
            .iter()
            .map(|i| format!("{}={}", i.title, i.group_path))
            .collect()
    };
    let before = membership(&env.view);
    env.view.cursor = first.0;
    env.view.update_selected();

    let mut capture = env.view.session_feed.view_write_driver_for_test();
    env.view
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL), None);

    assert!(
        capture().is_none(),
        "a row alone under its header has nowhere to go"
    );
    assert!(env.view.pending_namespace_intent.is_none());
    assert_eq!(
        membership(&env.view),
        before,
        "manual group membership untouched"
    );
}

/// Under Repository + Custom, nested Group headers follow the Group order and move through it
/// among the shown siblings, past a Group with no shown session; under Name they stay A to Z.
#[test]
#[serial]
fn repository_mode_orders_and_moves_nested_groups_by_the_group_order() {
    use crate::daemon::{MoveDirection, NamespaceMutation, ReorderBody};
    use crate::session::config::{GroupByMode, SortOrder};

    let mut env = seeded_env(
        test_home(),
        &[
            instance_in("z1", "/tmp/alpha", "zeta"),
            instance_in("b1", "/tmp/alpha", "beta/child"),
            instance_in("m1", "/tmp/alpha", "mid"),
        ],
        false,
    );
    let view = &mut env.view;
    view.group_by = GroupByMode::Project;
    let order = ["zeta", "hidden", "beta", "beta/child"]
        .map(|p| Group::new(p.rsplit('/').next().unwrap(), p));
    view.group_trees.insert(
        "test".into(),
        GroupTree::new_with_group_paths(std::iter::empty(), &order),
    );
    for (sort, expected) in [
        (
            SortOrder::Custom,
            [
                "alpha",
                "alpha/zeta",
                "alpha/beta",
                "alpha/beta/child",
                "alpha/mid",
            ],
        ),
        (
            SortOrder::Name,
            [
                "alpha",
                "alpha/beta",
                "alpha/beta/child",
                "alpha/mid",
                "alpha/zeta",
            ],
        ),
    ] {
        view.sort_order = sort;
        let headers: Vec<String> = view
            .build_flat_items()
            .into_iter()
            .filter_map(|item| match item {
                Item::Group { path, .. } => Some(path),
                Item::Session { .. } | Item::Suggested { .. } => None,
            })
            .collect();
        assert_eq!(headers, expected, "{sort:?}");
    }

    let mut respond = view.session_feed.namespace_driver_for_test();
    view.sort_order = SortOrder::Custom;
    view.selected_group = Some("alpha/beta".into());
    view.move_row_at_cursor(-1).unwrap();
    assert!(
        matches!(
            respond(Err("refused".into())),
            Some(NamespaceMutation::Reorder(ReorderBody::Group { group, direction: MoveDirection::Up, siblings: Some(siblings), freeze: None, base: None, base_sort: None }))
                if group.profile == "test" && group.path == "beta" && siblings == ["zeta", "beta", "mid"]
        ),
        "a nested header moves its profile's Group among the shown siblings"
    );
    view.pending_namespace_intent = None;

    let mut shared = instance_in("o1", "/tmp/alpha", "beta");
    shared.source_profile = "other".into();
    view.add_instance(shared);
    view.active_profile = None;
    for (sort, flash) in [
        (
            SortOrder::Name,
            "Pick the Custom sort (o) to arrange groups by hand",
        ),
        (SortOrder::Custom, "Groups move only within one profile"),
    ] {
        view.sort_order = sort;
        view.move_row_at_cursor(1).unwrap();
        assert!(respond(Err("refused".into())).is_none(), "{sort:?}");
        assert_eq!(
            view.status_flash.as_ref().map(|f| f.text.as_str()),
            Some(flash),
            "{sort:?}"
        );
    }
}

/// Under Groups and Name a nested Group header moves, starting from the headers on screen.
#[test]
#[serial]
fn my_groups_moves_a_nested_header_under_name() {
    use crate::daemon::{NamespaceMutation, ReorderBody};
    use crate::session::config::{GroupByMode, SortOrder};

    let mut env = seeded_env(
        test_home(),
        &[
            instance_in("c1", "/tmp/alpha", "beta/child"),
            instance_in("d1", "/tmp/alpha", "beta/delta"),
        ],
        false,
    );
    let view = &mut env.view;
    view.group_by = GroupByMode::Group;
    view.sort_order = SortOrder::Name;
    let order =
        ["beta", "beta/delta", "beta/child"].map(|p| Group::new(p.rsplit('/').next().unwrap(), p));
    view.group_trees.insert(
        "test".into(),
        GroupTree::new_with_group_paths(std::iter::empty(), &order),
    );
    view.rebuild_flat_items();
    let mut respond = view.session_feed.namespace_driver_for_test();
    view.selected_group = Some("beta/delta".into());
    view.move_row_at_cursor(-1).unwrap();
    assert!(matches!(
        respond(Err("refused".into())),
        Some(NamespaceMutation::Reorder(ReorderBody::Group { group, siblings: Some(siblings), .. }))
            if group.path == "beta/delta" && siblings == ["beta/child", "beta/delta"]
    ));
}

/// A group that exists only because a session names it has no `groups.json` row yet. Moving
/// it must still persist the new order, or the next load rebuilds the original one.
#[tokio::test]
#[serial]
async fn test_moving_a_group_without_a_stored_row_persists() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "alpha"),
        instance_in("b1", "/tmp/b1", "beta"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    // The seeder writes a row per group; drop them so the groups exist only through the
    // sessions that name them, which is what the group PATCH endpoint leaves behind.
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_, groups| {
            groups.clear();
            Ok(())
        })
        .unwrap();
    env.view.apply_sort_order(SortOrder::Custom);

    let header = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { name, .. } if name == "alpha"))
        .expect("alpha header");
    env.view.cursor = header;
    env.view.update_selected();
    settle_reorder(&state, &mut env.view, 1).await.unwrap();

    let (_, stored) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let paths: Vec<String> = stored.into_iter().map(|g| g.path).collect();
    assert_eq!(paths, ["beta", "alpha"], "permutation reached the store");
}

/// A peer can delete a group while this view holds a tree that still lists it. The move must
/// be computed from what the store holds, or writing the stale tree back resurrects it.
#[tokio::test]
#[serial]
async fn test_moving_a_group_does_not_resurrect_a_peer_deleted_one() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "alpha"),
        instance_in("b1", "/tmp/b1", "beta"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);

    // A peer removes "gamma" (present on disk and in this view's tree) behind our back.
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_, groups| {
            groups.push(crate::session::Group {
                name: "gamma".to_string(),
                path: "gamma".to_string(),
                collapsed: false,
                archived_at: None,
                children: Vec::new(),
            });
            Ok(())
        })
        .unwrap();
    refresh_native_fixture(&state, &mut env.view).await;
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_, groups| {
            groups.retain(|g| g.path != "gamma");
            Ok(())
        })
        .unwrap();

    let header = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { name, .. } if name == "alpha"))
        .expect("alpha header");
    env.view.cursor = header;
    env.view.update_selected();
    settle_reorder(&state, &mut env.view, 1).await.unwrap();

    let (_, stored) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let paths: Vec<String> = stored.into_iter().map(|g| g.path).collect();
    assert!(
        !paths.iter().any(|p| p == "gamma"),
        "the peer's deletion stands: {paths:?}"
    );
    assert_eq!(paths, ["beta", "alpha"], "and the move still landed");
}

/// Two profiles can hold the same group path. Restoring the cursor by path alone lands it on
/// whichever comes first, leaving `selected_group_profile` naming the other profile, so the
/// next move would reorder a profile the cursor is not on.
#[test]
#[serial]
fn test_cursor_restore_keeps_the_group_profile() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    crate::session::create_profile("first").unwrap();
    crate::session::create_profile("second").unwrap();
    seed_profile("first", &[instance_in("a1", "/tmp/a1", "work")]);
    seed_profile("second", &[instance_in("b1", "/tmp/b1", "work")]);

    let mut view = HomeView::new_for_test(
        None,
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    // Deliberately the header that is not first: a path-only restore would land on the
    // other profile's row, which is what this pins.
    let target = view
        .flat_items
        .iter()
        .position(|i| {
            matches!(i, Item::Group { path, profile, .. }
            if path == "work" && profile.as_deref() == Some("second"))
        })
        .expect("second profile's work header");
    assert!(target > 0, "the other profile's header comes earlier");
    view.cursor = target;
    view.update_selected();
    assert_eq!(view.selected_group_profile.as_deref(), Some("second"));

    view.rebuild_flat_items_keeping_cursor();

    assert!(
        matches!(view.flat_items.get(view.cursor), Some(Item::Group { path, profile, .. })
            if path == "work" && profile.as_deref() == Some("second")),
        "cursor stayed on the second profile's header"
    );
}

/// A single-profile view leaves a header's profile unset. An empty or collapsed neighbour is
/// still a destination: skipping it would carry the session past it into the group beyond.
#[tokio::test]
#[serial]
async fn test_cross_group_move_lands_in_an_empty_neighbour() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "alpha"),
        instance_in("c1", "/tmp/c1", "gamma"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    // "beta" sits between them with no sessions of its own.
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_, groups| {
            groups.insert(
                1,
                crate::session::Group {
                    name: "beta".to_string(),
                    path: "beta".to_string(),
                    collapsed: true,
                    archived_at: None,
                    children: Vec::new(),
                },
            );
            Ok(())
        })
        .unwrap();
    refresh_native_fixture(&state, &mut env.view).await;
    env.view.apply_sort_order(SortOrder::Custom);

    let moving = env
        .view
        .flat_items
        .iter()
        .find_map(|i| match i {
            Item::Session { id, .. } => env
                .view
                .get_instance(id)
                .filter(|inst| inst.title == "a1")
                .map(|_| id.clone()),
            _ => None,
        })
        .expect("a1 row");
    let at = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id, .. } if *id == moving))
        .expect("row index");
    env.view.cursor = at;
    env.view.update_selected();

    settle_reorder(&state, &mut env.view, 1).await.unwrap();

    assert_eq!(
        env.view.get_instance(&moving).map(|i| i.group_path.clone()),
        Some("beta".to_string()),
        "landed in the adjacent group, not past it"
    );
    // The destination was collapsed; the row it received has to stay visible, or the cursor
    // cannot follow it and the next move acts on a hidden session.
    assert!(
        env.view
            .flat_items
            .iter()
            .any(|i| matches!(i, Item::Session { id, .. } if *id == moving)),
        "the moved row is on screen"
    );
    assert_eq!(env.view.selected_session.as_deref(), Some(moving.as_str()));
    assert!(
        matches!(env.view.flat_items.get(env.view.cursor), Some(Item::Session { id, .. }) if *id == moving),
        "and the cursor sits on it"
    );
}

/// Session id of the row titled `title`.
/// A move waits for the Daemon's first snapshot, which carries the order it replaces, and
/// never reorders an archived row, which keeps its archive order.
#[test]
#[serial]
fn test_moves_wait_for_a_snapshot_and_leave_archived_rows() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "work"),
        instance_in("b1", "/tmp/b1", "work"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    env.view.sort_order = SortOrder::Custom;
    env.view.rebuild_flat_items();
    let (a, b) = (
        custom_order_id_of(&env.view, "a1"),
        custom_order_id_of(&env.view, "b1"),
    );
    let delta = if env.view.session_row(&a) < env.view.session_row(&b) {
        1
    } else {
        -1
    };
    env.view.select_session_by_id(&a);
    let mut capture = env.view.session_feed.view_write_driver_for_test();
    env.view.mutate_instance(&a, |inst| {
        inst.archived_at = Some(crate::time::Timestamp::now());
    });
    env.view.move_row_at_cursor(delta).unwrap();
    assert!(capture().is_none());
    assert_eq!(
        flash_text(&env.view),
        Some("Archived and trashed rows keep their own order")
    );
    env.view.mutate_instance(&a, |inst| inst.archived_at = None);
    env.view.session_feed.forget_applied_for_test();
    env.view.move_row_at_cursor(delta).unwrap();
    assert!(capture().is_none());
    assert_eq!(
        flash_text(&env.view),
        Some("The list is still loading from the Daemon")
    );
}

fn custom_order_id_of(view: &HomeView, title: &str) -> String {
    view.flat_items
        .iter()
        .find_map(|i| match i {
            Item::Session { id, .. } => view
                .get_instance(id)
                .filter(|inst| inst.title == title)
                .map(|_| id.clone()),
            _ => None,
        })
        .expect("session by title")
}

/// A peer deletes the group the cursor is about to move into, between this view's read and
/// its write. The destination is checked against the locked rows, so the move is dropped:
/// writing the membership blind would make the next tree rebuild synthesize the group back
/// from its new member and undo the deletion.
#[tokio::test]
#[serial]
async fn test_a_move_does_not_resurrect_a_group_a_peer_deleted() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "aaa"),
        instance_in("b1", "/tmp/b1", "bbb"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_, groups| {
            groups.push(Group::new("ccc", "ccc"));
            Ok(())
        })
        .unwrap();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);
    let a = custom_order_id_of(&env.view, "a1");
    let b = custom_order_id_of(&env.view, "b1");

    // The peer empties bbb and removes the group; this view still draws both.
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, groups| {
            rows.retain(|r| r.id != b);
            groups.retain(|g| g.path != "bbb");
            Ok(())
        })
        .unwrap();
    assert!(
        env.view.get_instance(&b).is_some(),
        "the deleted row is still on this view's screen"
    );

    let at = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id, .. } if *id == a))
        .expect("a1 row");
    env.view.cursor = at;
    env.view.update_selected();
    settle_reorder(&state, &mut env.view, 1).await.unwrap();

    let (rows, groups) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.id == a)
            .map(|r| r.group_path.clone()),
        Some("aaa".to_string()),
        "the row stays where it was"
    );
    assert!(
        !groups.iter().any(|g| g.path == "bbb"),
        "and the deleted group is not written back"
    );
    assert!(
        groups.iter().any(|g| g.path == "ccc"),
        "the surviving neighbour remains untouched"
    );
    assert!(
        env.view.pending_namespace_intent.is_none(),
        "no retargeted continuation is pending"
    );
    assert!(
        env.view.get_instance(&b).is_none(),
        "the list is refreshed instead, dropping the peer's deleted row"
    );
    assert_eq!(env.view.selected_session.as_deref(), Some(a.as_str()));
    assert!(
        matches!(env.view.flat_items.get(env.view.cursor), Some(Item::Session { id, .. }) if id == &a)
    );
}

/// The move is stored before the destination group is expanded, so a failed expansion write
/// still leaves the row in its new group on disk. The list is rebuilt either way: returning
/// early would leave the cursor on a row the store places elsewhere.
#[tokio::test]
#[serial]
async fn test_failed_native_reorder_keeps_source_rows_and_explains_uncertainty() {
    let instances = [
        instance_in("a1", "/tmp/a1", "aaa"),
        instance_in("b1", "/tmp/b1", "bbb"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view
        .apply_sort_order(crate::session::config::SortOrder::Custom);
    let a = custom_order_id_of(&env.view, "a1");
    env.view.cursor = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { id, .. } if id == &a))
        .unwrap();
    env.view.update_selected();
    let mut capture = env.view.session_feed.namespace_capture_for_test();
    env.view.move_row_at_cursor(1).unwrap();
    let Some((crate::daemon::NamespaceMutation::Reorder(sent), reply)) = capture() else {
        panic!("expected the carry");
    };
    let sent = serde_json::to_value(sent).unwrap();
    assert_eq!(
        (&sent["source_group"], &sent["destination"]),
        (&serde_json::json!("aaa"), &serde_json::json!("bbb"))
    );
    let storage = Storage::open_unwatched("test").unwrap();
    let rows_before = std::fs::read(storage.sessions_path()).unwrap();
    std::fs::write(storage.sessions_path().with_file_name("groups.json"), b"{").unwrap();
    let (status, _, _) = request_with_headers(&state, "POST", "/api/reorder", sent).await;
    assert!(status.is_server_error());
    assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), rows_before);
    // A missing response is unknown, never a fabricated definitive rejection.
    reply.lose();
    env.view.apply_session_feed();
    assert_eq!(env.view.get_instance(&a).unwrap().group_path, "aaa");
    assert_eq!(env.view.selected_session.as_deref(), Some(a.as_str()));
    assert!(env.view.namespace_unknown_message.is_some());
    assert!(env.view.confirm_dialog.is_some());
}

/// A peer regroups the row before this view's carry lands: the Daemon checks the anchor against
/// the store, so the peer's change is not overwritten by a membership decided from a stale read.
#[tokio::test]
#[serial]
async fn test_a_boundary_move_rechecks_the_anchor_against_the_store() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "work"),
        instance_in("c1", "/tmp/c1", "zzz"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);
    let a = custom_order_id_of(&env.view, "a1");

    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            if let Some(row) = rows.iter_mut().find(|r| r.id == a) {
                row.group_path = "other".to_string();
            }
            Ok(())
        })
        .unwrap();

    env.view.selected_session = Some(a.clone());
    env.view.selected_group = None;
    settle_reorder(&state, &mut env.view, 1)
        .await
        .expect("the boundary move is dropped, not failed");

    let (rows, _) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.id == a)
            .map(|r| r.group_path.clone()),
        Some("other".to_string()),
        "the peer's grouping stands"
    );
}

fn stored_group_order(profile: &str) -> Vec<String> {
    Storage::open_unwatched(profile)
        .unwrap()
        .load_with_groups()
        .unwrap()
        .1
        .into_iter()
        .map(|group| group.path)
        .collect()
}

/// A unified view over a single profile draws its headers unqualified, and a stored group with
/// no sessions has no member to infer an owner from. Without the sole store resolved
/// explicitly the move had no profile to write to and did nothing at all.
#[tokio::test]
#[serial]
async fn test_an_empty_group_moves_in_a_unified_single_profile_view() {
    use crate::session::config::SortOrder;

    let (temp, guard) = test_home();
    let (_temp, _guard) = (temp, guard);
    seed_profile("test", &[]);
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_rows, groups| {
            *groups = ["alpha", "beta"]
                .into_iter()
                .map(|path| Group {
                    name: path.to_string(),
                    path: path.to_string(),
                    collapsed: false,
                    archived_at: None,
                    children: Vec::new(),
                })
                .collect();
            Ok(())
        })
        .unwrap();

    let mut view = test_view(None);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    assert!(view.active_profile.is_none(), "a unified view");
    view.group_by = crate::session::config::GroupByMode::Group;
    view.apply_sort_order(SortOrder::Custom);
    view.flat_items = view.build_flat_items();
    view.update_selected();

    let at = view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { path, .. } if path == "beta"))
        .expect("the beta header is drawn");
    view.cursor = at;
    view.update_selected();
    assert_eq!(view.selected_group.as_deref(), Some("beta"));
    assert!(
        matches!(&view.flat_items[at], Item::Group { profile: None, .. }),
        "the displayed header is unqualified"
    );

    settle_reorder(&state, &mut view, -1).await.unwrap();

    assert_eq!(
        stored_group_order("test"),
        ["beta", "alpha"],
        "the move reached the only store there is"
    );
}

/// When the destination stays collapsed because its expansion write failed, the moved row is
/// not drawn. Leaving the selection on it would point the cursor at a session the list does
/// not show, so it falls back to the header the row went under.
#[tokio::test]
#[serial]
async fn test_a_hidden_destination_moves_the_selection_to_its_header() {
    use crate::session::config::SortOrder;

    let instances = [
        instance_in("a1", "/tmp/a1", "aaa"),
        instance_in("b1", "/tmp/b1", "bbb"),
    ];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    env.view.apply_sort_order(SortOrder::Custom);
    let a = custom_order_id_of(&env.view, "a1");

    // A later authoritative peer collapse hides a successfully moved row.
    cross_then_peer_collapse(&state, &mut env.view, &a, "bbb").await;

    assert!(
        !env.view
            .flat_items
            .iter()
            .any(|i| matches!(i, Item::Session { id, .. } if *id == a)),
        "the row is inside the folded group, so it is not drawn"
    );
    assert_eq!(
        env.view.selected_group.as_deref(),
        Some("bbb"),
        "the selection follows it as far as the header"
    );
    assert!(
        matches!(env.view.flat_items.get(env.view.cursor), Some(Item::Group { path, .. }) if path == "bbb"),
        "and the cursor sits on that header"
    );
    assert!(env.view.selected_session.is_none());
}

/// Ctrl+Alt+arrow is nobody's chord here, so it must not act as the jump keys do: the jump is
/// Alt alone, and treating Ctrl+Alt as one would move the cursor off a session whose relay was
/// meant to receive the keystroke.
#[test]
#[serial]
fn test_ctrl_alt_arrows_do_not_jump_out_of_live_send() {
    use crate::session::Status;
    use crate::time::{Duration as SignedDuration, Timestamp};

    let mut env = create_test_env_with_mixed_sessions();
    env.view.idle_decay_window = std::time::Duration::from_secs(30 * 60);
    let ids: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Session { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(ids.len() >= 3);

    // The same fixture the Alt+Down jump lands on, so a jump here would be unmistakable.
    env.view.mutate_instance(&ids[2], |inst| {
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - SignedDuration::minutes(1));
    });
    env.view.rebuild_flat_items();
    env.view.cursor = 0;
    env.view.update_selected();
    let before = env.view.selected_session.clone();
    env.view.live_send = Some(live_send_state(&ids[0], "relaying", "aoe_test_ctrl_alt"));

    env.view.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::CONTROL),
        None,
    );

    assert_eq!(
        env.view.selected_session, before,
        "Ctrl+Alt+Down is not the jump chord, so the cursor stays put"
    );
    assert_ne!(
        env.view.selected_session,
        Some(ids[2].clone()),
        "and in particular it did not land on the just-finished session"
    );
}

/// A session alone in `parent/child`, with no stored group rows at all: the tree still draws
/// `parent`, because it draws every ancestor of a member's path, so Ctrl+Up has to be able to
/// land the row there. Counting only exact members took `parent` for a deleted group, refreshed
/// into the same tree, and the row never moved however often the key was pressed.
#[tokio::test]
#[serial]
async fn test_a_session_moves_up_into_an_implicit_parent_group() {
    use crate::session::config::SortOrder;

    let instances = [instance_in("c1", "/tmp/c1", "parent/child")];
    let mut env = seeded_env(test_home(), &instances, true);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut env.view, &state).await;
    Storage::open_unwatched("test")
        .unwrap()
        .update(|_rows, groups| {
            groups.clear();
            Ok(())
        })
        .unwrap();
    refresh_native_fixture(&state, &mut env.view).await;
    env.view.apply_sort_order(SortOrder::Custom);
    let stored_groups = || {
        Storage::open_unwatched("test")
            .unwrap()
            .load_with_groups()
            .unwrap()
            .1
    };
    assert!(
        stored_groups().is_empty(),
        "no stored group rows, which is the case under test"
    );
    let headers: Vec<String> = env
        .view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Group { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        headers,
        ["parent", "parent/child"],
        "both headers are drawn from the one member's path"
    );

    let id = custom_order_id_of(&env.view, "c1");
    env.view.cursor = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Session { id: row, .. } if *row == id))
        .expect("c1 row");
    env.view.update_selected();
    settle_reorder(&state, &mut env.view, -1).await.unwrap();

    let (rows, _) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.id == id)
            .map(|r| r.group_path.clone()),
        Some("parent".to_string()),
        "the row lands in the implicit parent"
    );
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(id.as_str()),
        "the selection follows it"
    );
    assert!(
        matches!(env.view.flat_items.get(env.view.cursor), Some(Item::Session { id: row, .. }) if *row == id),
        "and it is drawn under the cursor"
    );

    refresh_native_fixture(&state, &mut env.view).await;
    assert_eq!(
        env.view
            .get_instance(&id)
            .map(|i| i.group_path.clone())
            .as_deref(),
        Some("parent"),
        "the move survives a reload from disk"
    );
}

/// Two profiles can hold groups with the same path. When the expansion write fails and the
/// selection falls back to the destination's header, that has to be the header in the moving
/// row's own profile: matching the path alone picks whichever profile is drawn first.
#[tokio::test]
#[serial]
async fn test_a_hidden_destination_falls_back_to_the_header_in_its_own_profile() {
    use crate::session::config::SortOrder;

    let (temp, guard) = test_home();
    let (_temp, _guard) = (temp, guard);
    seed_profile("alpha", &[instance_in("a1", "/tmp/a1", "bbb")]);
    seed_profile(
        "beta",
        &[
            instance_in("b1", "/tmp/b1", "aaa"),
            instance_in("b2", "/tmp/b2", "bbb"),
        ],
    );
    let mut view = test_view(None);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.apply_sort_order(SortOrder::Custom);
    view.flat_items = view.build_flat_items();
    view.update_selected();

    let b1 = custom_order_id_of(&view, "b1");
    let first_bbb = view.flat_items.iter().find_map(|i| match i {
        Item::Group { path, profile, .. } if path == "bbb" => Some(profile.clone()),
        _ => None,
    });
    assert_eq!(
        first_bbb,
        Some(Some("alpha".to_string())),
        "alpha's bbb is drawn first, so matching the path alone would land there"
    );

    // A later authoritative peer collapse hides a successfully moved row.
    cross_then_peer_collapse(&state, &mut view, &b1, "bbb").await;

    assert_eq!(view.selected_group.as_deref(), Some("bbb"));
    assert_eq!(
        view.selected_group_profile.as_deref(),
        Some("beta"),
        "the header the selection lands on is in the moving row's own profile"
    );
}

#[test]
#[serial]
fn same_named_groups_across_profiles_are_tagged_and_listed_once() {
    use crate::session::{GroupTree, Item};

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    for (profile, groups) in [("alpha", &["work", "solo"][..]), ("beta", &["work"][..])] {
        let insts: Vec<Instance> = groups
            .iter()
            .map(|g| {
                let mut i = Instance::new(&format!("{profile}-{g}"), "/tmp/x");
                i.group_path = g.to_string();
                i
            })
            .collect();
        let tree = GroupTree::new_with_groups(&insts, &[]);
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|i, g| {
                *i = insts.clone();
                *g = tree.get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();

    assert_eq!(view.all_group_paths(), vec!["solo", "work"]);

    view.open_new_session_dialog();
    let dialog = view.new_dialog.as_mut().expect("new session dialog");
    dialog.focus_group();
    dialog.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(dialog.group_picker_items(), vec!["solo", "work"]);
    view.new_dialog = None;

    let theme = crate::tui::styles::Theme::default();
    let labels: Vec<String> = view
        .flat_items
        .iter()
        .filter(|item| matches!(item, Item::Group { .. }))
        .map(|item| {
            view.render_item_line(item, false, false, &theme, 200, false)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    let tagged = |tag: &str| labels.iter().filter(|l| l.contains(tag)).count();
    assert_eq!(tagged("[alpha] work (1)"), 1, "{labels:?}");
    assert_eq!(tagged("[beta] work (1)"), 1, "{labels:?}");
    assert!(
        labels
            .iter()
            .any(|l| l.contains("solo (1)") && !l.contains('[')),
        "{labels:?}"
    );
}

#[tokio::test]
#[serial]
async fn reveal_expands_only_target_profile_and_keeps_creation_attach_until_all_receipts_apply() {
    use crate::daemon::{MutationReceipt, NamespaceMutation, NamespaceOutcome};
    let mut env = create_test_env_empty();
    env.view.active_profile = None;
    env.view.group_by = crate::session::config::GroupByMode::Group;
    let mut target = Instance::new("created-exact", "/tmp/target");
    target.source_profile = "test".into();
    target.group_path = "parent/child".into();
    let mut peer = Instance::new("peer", "/tmp/peer");
    peer.source_profile = "peer".into();
    peer.group_path = "parent/child".into();
    for row in [&target, &peer] {
        Storage::new_unwatched(&row.source_profile)
            .unwrap()
            .update(|rows, groups| {
                *rows = vec![row.clone()];
                *groups = ["parent", "parent/child"]
                    .into_iter()
                    .map(|path| {
                        let mut group = Group::new(path, path);
                        group.collapsed = true;
                        group
                    })
                    .collect();
                Ok(())
            })
            .unwrap();
    }
    let state = native_state(&["test", "peer"]).await;
    apply_published(&mut env.view, &state).await;
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    assert!(!env.view.reveal_session(&target.id, true).unwrap());
    assert!(env.view.take_created_attach().is_none());
    for path in ["parent", "parent/child"] {
        let (status, headers, body) = request_with_headers(
            &state,
            "PATCH",
            "/api/groups/collapse",
            serde_json::json!({"group":{"profile":"test","path":path},"collapsed":false}),
        )
        .await;
        assert!(status.is_success(), "{status}: {body}");
        let captured = respond(Ok(MutationReceipt {
            cursor: receipt_cursor(&headers),
            outcome: NamespaceOutcome::Committed,
        }))
        .unwrap();
        assert!(
            matches!(captured, NamespaceMutation::CollapseGroup(command) if command.group.profile == "test" && command.group.path == path && !command.collapsed)
        );
        env.view.apply_session_feed();
        assert!(
            env.view.take_created_attach().is_none(),
            "receipt alone does not reveal or attach"
        );
        apply_published(&mut env.view, &state).await;
    }
    assert_eq!(
        env.view.take_created_attach().as_deref(),
        Some(target.id.as_str())
    );
    assert!(env.view.take_created_attach().is_none());
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(target.id.as_str())
    );
    assert!(Storage::new_unwatched("test")
        .unwrap()
        .load_complete_with_groups()
        .unwrap()
        .1
        .iter()
        .all(|group| !group.collapsed));
    assert!(Storage::new_unwatched("peer")
        .unwrap()
        .load_complete_with_groups()
        .unwrap()
        .1
        .iter()
        .all(|group| group.collapsed));
    let (status, _) = request(
        &state,
        "PATCH",
        &format!("/api/sessions/{}", peer.id),
        serde_json::json!({"title":"unrelated-peer-change"}),
    )
    .await;
    assert!(status.is_success());
    apply_published(&mut env.view, &state).await;
    assert!(env
        .view
        .flat_items
        .iter()
        .any(|item| matches!(item, Item::Session { id, .. } if id == &target.id)));
    assert_eq!(
        env.view.selected_session.as_deref(),
        Some(target.id.as_str())
    );
    assert!(respond(Err("must not replay expansion".into())).is_none());
}

#[tokio::test]
#[serial]
async fn creation_reveal_keeps_owed_attach_while_newer_metadata_frame_is_unapplied() {
    use crate::daemon::{MutationReceipt, NamespaceOutcome};
    let mut env = create_test_env_empty();
    env.view.group_by = crate::session::config::GroupByMode::Group;
    let mut target = Instance::new("created-exact", "/tmp/target");
    target.source_profile = "test".into();
    target.group_path = "work".into();
    let mut peer = Instance::new("metadata-peer", "/tmp/peer");
    peer.source_profile = "test".into();
    let storage = Storage::new_unwatched("test").unwrap();
    storage
        .update(|rows, groups| {
            *rows = vec![target.clone(), peer.clone()];
            let mut group = Group::new("work", "work");
            group.collapsed = true;
            *groups = vec![group];
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    assert!(!env.view.reveal_session(&target.id, true).unwrap());
    let (status, headers, body) = request_with_headers(
        &state,
        "PATCH",
        "/api/groups/collapse",
        serde_json::json!({"group":{"profile":"test","path":"work"},"collapsed":false}),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let receipt = receipt_cursor(&headers);
    apply_published(&mut env.view, &state).await;
    assert!(
        env.view.pending_namespace_intent.is_some(),
        "frame N alone cannot settle the expansion request"
    );
    let mut newer = published_snapshot(&state).await;
    newer.cursor.revision += 1;
    let newer_cursor = newer.cursor.clone();
    storage
        .update(|rows, _| {
            rows.retain(|row| row.id != peer.id);
            Ok(())
        })
        .unwrap();
    crate::session::update_workspace_ordering(|ordering| {
        ordering.order = vec!["/tmp/peer::lag".into()];
        Ok(())
    })
    .unwrap();
    env.view
        .session_feed
        .publish_for_test(crate::tui::session_feed::SessionFeedResult::Snapshot(
            Arc::new(newer),
        ));
    env.view.apply_session_feed();
    assert!(!env.view.session_feed.receipt_applied(&newer_cursor));
    assert!(respond(Ok(MutationReceipt {
        cursor: receipt,
        outcome: NamespaceOutcome::Committed
    }))
    .is_some());
    env.view.apply_session_feed();
    assert!(env.view.take_created_attach().is_none());
    assert!(
        env.view.pending_created_attach.is_some(),
        "newer unapplied metadata is not cancellation proof"
    );
    storage
        .update(|rows, _| {
            rows.push(peer.clone());
            Ok(())
        })
        .unwrap();
    env.view.session_feed_reload_retry_at = Some(std::time::Instant::now());
    env.view.apply_session_feed();
    assert!(env.view.session_feed.receipt_applied(&newer_cursor));
    assert_eq!(
        env.view.take_created_attach().as_deref(),
        Some(target.id.as_str())
    );
    assert!(env.view.take_created_attach().is_none());
    assert!(respond(Err("must not replay expansion".into())).is_none());
}

/// "+ New group…" closes the Group By popup and opens the dialog with the selected Session
/// checked; the Group is created holding it in one Daemon commit, never empty.
#[tokio::test]
#[serial]
async fn new_group_from_the_group_by_popup_holds_the_selected_session() {
    use crate::daemon::{CreateGroupBody, GroupLocation, NamespaceMutation};
    let (_temp, _guard) = test_home();
    let rows: Vec<Instance> = ["Aztecs", "Britons"]
        .into_iter()
        .map(|title| {
            let mut row = Instance::new(title, &format!("/tmp/{title}"));
            row.source_profile = "test".into();
            row
        })
        .collect();
    seed_profile("test", &rows);
    let state = native_state(&["test"]).await;
    let mut view = test_view(Some("test"));
    apply_published(&mut view, &state).await;
    view.selected_session = Some(rows[1].id.clone());

    view.show_group_picker();
    view.handle_key(key(KeyCode::End), None);
    view.handle_key(key(KeyCode::Enter), None);
    assert!(view.group_picker_dialog.is_none());
    assert!(view.new_group_dialog.is_some());
    for c in "fresh".chars() {
        view.handle_key(key(KeyCode::Char(c)), None);
    }
    let expected = NamespaceMutation::CreateGroup(CreateGroupBody {
        group: GroupLocation {
            profile: "test".into(),
            path: "fresh".into(),
        },
        sessions: Some(vec![rows[1].id.clone()]),
    });
    settle_namespace(&state, &mut view, expected, |view| {
        view.handle_key(key(KeyCode::Enter), None);
        Ok(())
    })
    .await
    .unwrap();
    assert!(view.new_group_dialog.is_none());
    assert_eq!(view.get_instance(&rows[1].id).unwrap().group_path, "fresh");
    assert_eq!(view.get_instance(&rows[0].id).unwrap().group_path, "");
    assert!(view.group_trees["test"].group_exists("fresh"));
}

/// On a read-only Daemon or under CityHall the Group By and Sort popups still open on the
/// current choice but refuse picks and send nothing. "+ New group…" stays available under
/// CityHall, which allows creating Groups.
#[test]
#[serial]
fn locked_view_popups_open_but_refuse_picks() {
    for (read_only, cityhall, reason) in [
        (true, false, "This Daemon is read-only."),
        (false, true, "Managed by CityHall."),
    ] {
        let mut env = create_test_env_with_mixed_sessions();
        env.view.session_feed.set_read_only_for_test(read_only);
        env.view.session_feed.set_cityhall_for_test(cityhall);
        assert_eq!(env.view.sidebar_view_lock(), Some(reason));
        let before = (env.view.group_by, env.view.sort_order);

        env.view.show_sort_picker();
        for code in [KeyCode::Char('a'), KeyCode::Down, KeyCode::Enter] {
            env.view.handle_key(key(code), None);
        }
        assert!(env.view.sort_picker_dialog.is_some(), "{reason}");
        env.view.handle_key(key(KeyCode::Esc), None);

        env.view.show_group_picker();
        env.view.handle_key(key(KeyCode::Char('g')), None);
        assert_eq!((env.view.group_by, env.view.sort_order), before, "{reason}");
        assert!(!env.view.session_feed.sidebar_view_pending(), "{reason}");
        env.view.handle_key(key(KeyCode::End), None);
        env.view.handle_key(key(KeyCode::Enter), None);
        assert_eq!(env.view.new_group_dialog.is_some(), cityhall, "{reason}");
        assert_eq!(
            env.view.group_picker_dialog.is_some(),
            read_only,
            "{reason}"
        );
    }
}
