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
            NamespaceMutation::ArchiveUnused(body) => (
                "POST",
                "/api/sessions/archive-unused",
                serde_json::to_value(body).unwrap(),
            ),
            _ => panic!("group/reorder fixture received an unsupported namespace command"),
        }
    }
    let before_rows = serde_json::to_value(view.cloned_instances()).unwrap();
    let before_groups = group_snapshot(view);
    let mut respond = view.session_feed.namespace_driver_for_test();
    if view.confirm_dialog.is_some()
        || view.unified_delete_dialog.is_some()
        || view.group_delete_options_dialog.is_some()
    {
        render_geometry(view);
    }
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
        NamespaceMutation::ArchiveUnused(_) => {
            NamespaceOutcome::ArchivedUnused(serde_json::from_value(value).unwrap())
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
    if view.confirm_dialog.is_some()
        || view.unified_delete_dialog.is_some()
        || view.group_delete_options_dialog.is_some()
    {
        render_geometry(view);
    }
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
            cli: None,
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
        expected_session_ids: None,
    });
    settle_namespace(state, view, mutation, |view| {
        view.rename_selected_group(name, profile)
    })
    .await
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
    for _ in 0..2 {
        dialog.handle_key(key(KeyCode::Tab));
    }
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
    agents
}

fn project_form_agents(view: &mut HomeView) -> Vec<String> {
    view.open_project_session_picker();
    let dialog = view.projects_dialog.take().expect("add form opens");
    dialog.default_agents().to_vec()
}

#[test]
#[serial]
fn switching_profile_changes_the_agents_new_session_and_the_project_form_offer() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
    for (profile, agent) in [("alpha", "alpha-agent"), ("beta", "beta-agent")] {
        crate::session::create_profile(profile).unwrap();
        crate::session::test_support::declare_profile_agents(profile, &[agent], None);
    }
    let _storage = Storage::new_unwatched("alpha").unwrap();
    let mut view = HomeView::new_for_test(
        Some("alpha".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();

    let offered = |view: &mut HomeView| (new_session_agents(view), project_form_agents(view));
    let expected = |agents: &[&str]| {
        let list: Vec<String> = agents.iter().map(|agent| agent.to_string()).collect();
        (list.clone(), list)
    };

    for (auto_install, profile, agents) in [
        (true, "alpha", &["claude", "alpha-agent"][..]),
        (true, "beta", &["claude", "beta-agent"]),
        (false, "beta", &["claude", "beta-agent"]),
    ] {
        crate::session::config::update_config(|config| {
            config.acp.auto_install_adapters = auto_install
        })
        .unwrap();
        view.switch_profile(Some(profile.to_string())).unwrap();
        assert_eq!(
            offered(&mut view),
            expected(agents),
            "{profile}, auto-install {auto_install}"
        );
    }
}

/// `t` toggles Structured/Terminal view. Shift+T attaches the paired terminal from either
/// view without changing the view mode, so it stays the one-key path to the shell. In
/// Terminal view `d` explains instead of deleting.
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
    let mut view = env.view;
    assert_eq!(view.view_mode, ViewMode::Structured);
    let action = view.handle_key(key(KeyCode::Char('T')), None);
    assert!(matches!(action, Some(Action::AttachTerminal(_, _))));
    assert_eq!(view.view_mode, ViewMode::Structured);

    view.handle_key(key(KeyCode::Char('t')), None);
    assert_eq!(view.view_mode, ViewMode::Terminal);
    let action = view.handle_key(key(KeyCode::Char('T')), None);
    assert!(matches!(action, Some(Action::AttachTerminal(_, _))));
    assert_eq!(view.view_mode, ViewMode::Terminal);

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

/// A group archive is admitted as one selection; only daemon receipts may change its members.
/// Sessions its header does not list, those under Hidden included, are not submitted.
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
    let hidden = env.view.active_sessions_in_selected_group()[0].clone();
    env.view.mutate_instance(&hidden, |inst| inst.hide());
    for (group_hidden, listed) in [(true, 3), (false, 2)] {
        let tree = env.view.group_trees.get_mut("test").unwrap();
        tree.set_hidden("work", group_hidden);
        let members = env.view.active_sessions_in_selected_group();
        assert_eq!(members.len(), listed, "group hidden: {group_hidden}");
    }
    let members: std::collections::HashSet<_> = env
        .view
        .active_sessions_in_selected_group()
        .into_iter()
        .collect();
    assert!(!members.contains(&hidden));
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
        owner: None,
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
                expected_profile: None,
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
                Item::Session { .. } | Item::Suggested { .. } | Item::PluginPage { .. } => None,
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
                hidden_at: None,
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

/// The Daemon's `hidden` names the rows the Hidden section lists, and no others.
#[tokio::test]
#[serial]
async fn the_daemon_and_the_list_agree_on_hidden_sessions() {
    let mut env = create_test_env_empty();
    let mut rows: Vec<Instance> = [
        ("plain", "work"),
        ("own", "work"),
        ("own snoozed", "work"),
        ("own archived", "work"),
        ("group", "old"),
        ("group archived", "old"),
        ("group trashed", "old/new"),
    ]
    .map(|(title, group)| instance_in(title, &format!("/tmp/{}", title.replace(' ', "-")), group))
    .into();
    for row in &mut rows {
        if row.title.starts_with("own") {
            row.hide();
        }
        match row.title.rsplit(' ').next().unwrap() {
            "snoozed" => row.snooze(30),
            "archived" => row.archive(),
            "trashed" => row.trash(),
            _ => {}
        }
    }
    let mut tree = GroupTree::new_with_groups(&rows, &[]);
    tree.set_hidden("old", true);
    Storage::new_unwatched("test")
        .unwrap()
        .update(|stored, groups| {
            *stored = rows.clone();
            *groups = tree.get_all_groups();
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    apply_published(&mut env.view, &state).await;
    let snapshot = published_snapshot(&state).await;
    for row in &rows {
        let expected = ["own", "own snoozed", "group"].contains(&row.title.as_str());
        let sent = snapshot.contents.sessions.iter().find(|s| s.id == row.id);
        assert_eq!(sent.unwrap().hidden, expected, "Daemon: {}", row.title);
        let listed = env.view.get_instance(&row.id).unwrap();
        let listed = env.view.in_hidden_section(listed);
        assert_eq!(listed, expected, "list: {}", row.title);
    }
}

/// Hidden groups keep their real paths in the open Hidden section, where no move may end.
#[test]
#[serial]
fn moves_do_not_reach_into_the_hidden_section() {
    use crate::daemon::{NamespaceMutation, ReorderBody};
    use crate::session::config::SortOrder;
    let mut loose = instance_in("loose", "/tmp/loose", "aaa");
    loose.hide();
    let last = instance_in("last", "/tmp/last", "bbb");
    let rows = [
        instance_in("first", "/tmp/first", "aaa"),
        instance_in("gone", "/tmp/gone", "old"),
        last.clone(),
        loose.clone(),
    ];
    let mut env = seeded_env(test_home(), &rows, true);
    let view = &mut env.view;
    view.sort_order = SortOrder::Custom;
    view.hidden_section_collapsed = false;
    let tree = view.group_trees.get_mut("test").unwrap();
    tree.set_hidden("old", true);
    view.rebuild_flat_items();
    let mut respond = view.session_feed.namespace_driver_for_test();
    let sent = [&last, &loose].map(|row| {
        view.select_session_by_id(&row.id);
        assert_eq!(view.selected_session.as_deref(), Some(row.id.as_str()));
        view.move_row_at_cursor(1).unwrap();
        view.pending_namespace_intent = None;
        respond(Err("refused".into())).is_some()
    });
    assert_eq!(sent, [false, false], "neither row has a group to enter");

    view.sort_order = SortOrder::Name;
    view.rebuild_flat_items();
    view.selected_session = None;
    view.selected_group = Some("aaa".into());
    view.move_row_at_cursor(1).unwrap();
    let Some(NamespaceMutation::Reorder(ReorderBody::Group { siblings, .. })) =
        respond(Err("refused".into()))
    else {
        panic!("expected the group move");
    };
    assert_eq!(siblings.unwrap(), ["aaa", "bbb"]);
}

/// A pin in the Hidden section lifts its worktree's rows there, not their siblings above.
#[test]
#[serial]
fn a_hidden_pin_does_not_hold_its_visible_sibling() {
    use crate::session::config::SortOrder;
    let sibling = |title: &str, group: &str| {
        let mut row = instance_in(title, "/tmp/shared", group);
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feat".into(),
            main_repo_path: "/tmp/repo".into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        row
    };
    let visible = sibling("a visible", "work");
    let mut pinned = sibling("pinned", "old");
    pinned.pin();
    let rows = [
        visible.clone(),
        instance_in("b plain", "/tmp/plain", "work"),
        pinned,
    ];
    let mut env = seeded_env(test_home(), &rows, true);
    let view = &mut env.view;
    view.sort_order = SortOrder::Name;
    view.group_trees
        .get_mut("test")
        .unwrap()
        .set_hidden("old", true);
    view.rebuild_flat_items();
    view.select_session_by_id(&visible.id);
    let mut respond = view.session_feed.namespace_driver_for_test();
    view.move_row_at_cursor(1).unwrap();
    assert!(
        respond(Err("refused".into())).is_some(),
        "{:?}",
        flash_text(view)
    );
}

/// Needs you holds the Hidden section open, so folding it there must not save a fold that
/// shows only later.
#[test]
#[serial]
fn the_hidden_section_does_not_fold_under_needs_you() {
    let mut row = instance_in("waiting", "/tmp/waiting", "work");
    row.status = crate::session::Status::Waiting;
    row.hide();
    let mut env = seeded_env(test_home(), std::slice::from_ref(&row), true);
    let view = &mut env.view;
    let saved = || {
        let config = crate::session::config::load_config().unwrap();
        config.and_then(|config| config.app_state.hidden_section_collapsed)
    };
    view.hidden_section_collapsed = true;
    view.toggle_hidden_section();
    assert_eq!(saved(), Some(false), "it opens without the filter");

    view.toggle_needs_you_only();
    view.toggle_hidden_section();
    assert_eq!(
        (view.hidden_section_collapsed, saved()),
        (false, Some(false))
    );
    assert!(
        view.session_row(&row.id).is_none(),
        "Needs you lists no hidden row"
    );
}

/// Hidden group headers rank by every member, so the needs-you filter does not move them, not
/// even one it leaves without rows.
#[test]
#[serial]
fn hidden_group_headers_keep_their_order_under_needs_you() {
    use crate::session::config::SortOrder;
    use crate::session::Status::{Error, Running};
    let now = crate::time::Timestamp::now();
    // Hours old; Needs you lists only the rows in Error.
    let rows = [
        ("alone", "match", Error, 3),
        ("mixed", "match", Error, 4),
        ("mixed", "rest", Running, 2),
        ("quiet", "rest", Running, 1),
    ]
    .map(|(group, title, status, hours)| {
        let mut row = instance_in(title, &format!("/tmp/{group}-{title}"), group);
        row.status = status;
        row.created_at = now - crate::time::Duration::hours(hours);
        row.last_accessed_at = Some(row.created_at);
        row
    });
    let mut env = seeded_env(test_home(), &rows, true);
    let view = &mut env.view;
    view.hidden_section_collapsed = false;
    let tree = view.group_trees.get_mut("test").unwrap();
    for group in ["alone", "mixed", "quiet"] {
        tree.set_hidden(group, true);
    }
    let headers = |view: &HomeView| -> Vec<String> {
        let groups = view.flat_items.iter().filter_map(|item| match item {
            Item::Group { path, depth: 1, .. } => Some(path.clone()),
            _ => None,
        });
        groups.collect()
    };
    for sort in [SortOrder::Newest, SortOrder::LastActivity] {
        view.sort_order = sort;
        view.rebuild_flat_items();
        assert_eq!(headers(view), ["quiet", "mixed", "alone"], "{sort:?}");
        view.toggle_needs_you_only();
        assert_eq!(headers(view), ["quiet", "mixed", "alone"], "{sort:?}, on");
        view.toggle_needs_you_only();
    }
}

/// Creating a session in a hidden group reveals it, so the folded section has to open.
#[test]
#[serial]
fn revealing_a_session_in_a_hidden_group_opens_the_hidden_section() {
    use crate::session::config::GroupByMode;
    for group_by in [GroupByMode::Group, GroupByMode::Project] {
        let target = instance_in("made", "/tmp/a", "old");
        let mut env = seeded_env(test_home(), std::slice::from_ref(&target), true);
        env.view.group_by = group_by;
        env.view.hidden_section_collapsed = true;
        let tree = env.view.group_trees.get_mut("test").unwrap();
        tree.set_hidden("old", true);
        env.view.rebuild_flat_items();
        assert!(env.view.session_row(&target.id).is_none(), "folded away");

        assert!(env.view.reveal_session(&target.id, true).unwrap());
        assert_eq!(
            env.view.selected_session.as_deref(),
            Some(target.id.as_str())
        );
        assert!(env.view.pending_created_attach.is_some(), "it can attach");
        let shown = env.view.get_instance(&target.id).unwrap();
        assert!(env.view.in_hidden_section(shown), "it stays hidden");
    }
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
async fn rejected_reveal_waits_for_the_structured_input_owner() {
    use crate::daemon::NamespaceMutation;
    use crate::tui::structured_view::embedded::EmbeddedView;
    let (_temp, _guard) = test_home();
    let mut target = Instance::new("hidden", "/tmp/target");
    target.source_profile = "test".into();
    target.group_path = "collapsed".into();
    let mut owner = Instance::new("visible", "/tmp/owner");
    owner.source_profile = "test".into();
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, groups| {
            *rows = vec![target.clone(), owner.clone()];
            let mut group = Group::new("collapsed", "collapsed");
            group.collapsed = true;
            *groups = vec![group];
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    let mut view = test_view(Some("test"));
    view.group_by = crate::session::config::GroupByMode::Group;
    apply_published(&mut view, &state).await;
    let mut respond = view.session_feed.namespace_driver_for_test();
    assert!(!view.reveal_session(&target.id, true).unwrap());
    view.select_session_by_id(&owner.id);
    view.view_mode = ViewMode::Structured;
    let mut embedded = EmbeddedView::for_test(&owner.id, None);
    embedded.activate();
    embedded
        .handle_event(crossterm::event::Event::Paste("draft".into()))
        .await
        .unwrap();
    view.structured_preview = Some(embedded);
    assert!(matches!(
        respond(Err("group expansion refused".into())),
        Some(NamespaceMutation::CollapseGroup(_))
    ));
    view.apply_session_feed();
    assert!(view.confirm_dialog.is_none());
    assert!(view.retained_reveal_dialog_pending);
    view.structured_preview.as_mut().unwrap().deactivate();
    view.apply_session_feed();
    assert_eq!(
        view.confirm_dialog.as_ref().unwrap().action(),
        "resume_reveal"
    );
    assert_eq!(
        view.structured_preview.as_ref().unwrap().composer_text(),
        "draft"
    );
}

#[tokio::test]
#[serial]
async fn synchronous_reveal_refusal_waits_for_the_input_owner() {
    use crate::daemon::{GroupLocation, NamespaceMutation};
    use crate::tui::home::{live_send::LiveSendTarget, NamespaceIntent};
    use crate::tui::structured_view::embedded::EmbeddedView;
    for input_owner in ["active", "mount", "native_send"] {
        let (_temp, _guard) = test_home();
        let mut target = Instance::new("hidden", "/tmp/target");
        target.source_profile = "test".into();
        target.group_path = "collapsed".into();
        let mut owner = Instance::new("visible", "/tmp/owner");
        owner.source_profile = "test".into();
        if input_owner != "native_send" {
            owner.runtime = crate::session::View::Structured;
        }
        Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, groups| {
                *rows = vec![target.clone(), owner.clone()];
                let mut group = Group::new("collapsed", "collapsed");
                group.collapsed = true;
                *groups = vec![group];
                Ok(())
            })
            .unwrap();
        let state = native_state(&["test"]).await;
        let mut view = test_view(Some("test"));
        view.group_by = crate::session::config::GroupByMode::Group;
        apply_published(&mut view, &state).await;
        view.select_session_by_id(&owner.id);

        if input_owner == "native_send" {
            let mut driver = view.session_feed.capture_request_driver_for_test();
            view.prepare_send_target(
                &owner.id,
                LiveSendTarget::Agent,
                "unsent draft".into(),
                None,
            )
            .unwrap();
            let admitted = driver().unwrap();
            assert_eq!(admitted.id, owner.id);
            assert!(view.pending_native_attachment.is_some());
            // The namespace write refuses synchronously, before any submission.
            assert!(view.reveal_session(&target.id, true).is_err());
            assert!(view.confirm_dialog.is_none());
            assert!(view.retained_reveal_dialog_pending);
            view.apply_session_feed();
            assert!(view.confirm_dialog.is_none());
            view.cancel_native_attachment();
            view.apply_session_feed();
            assert_eq!(
                view.send_drafts
                    .get(&(owner.id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some("unsent draft")
            );
            drop(admitted);
        } else {
            // An admitted namespace operation blocks the next expansion.
            let mut respond = view.session_feed.namespace_driver_for_test();
            view.set_group_collapsed(
                GroupLocation {
                    profile: "test".into(),
                    path: "collapsed".into(),
                },
                true,
                NamespaceIntent::Plain,
            )
            .unwrap();
            view.view_mode = ViewMode::Structured;
            assert_eq!(
                view.selected_structured_session().as_deref(),
                Some(owner.id.as_str())
            );
            if input_owner == "mount" {
                view.structured_preview_pending = true;
                view.structured_mount_activate = Some(owner.id.clone());
            } else {
                let mut embedded = EmbeddedView::for_test(&owner.id, None);
                embedded.activate();
                embedded
                    .handle_event(crossterm::event::Event::Paste("draft".into()))
                    .await
                    .unwrap();
                view.structured_preview = Some(embedded);
            }
            assert!(view.reveal_session(&target.id, true).is_err());
            assert!(view.confirm_dialog.is_none());
            assert!(view.retained_reveal_dialog_pending);
            assert!(matches!(
                respond(Err("unrelated group change refused".into())),
                Some(NamespaceMutation::CollapseGroup(_))
            ));
            view.apply_session_feed();
            assert!(view.confirm_dialog.is_none());
            if input_owner == "mount" {
                let mut embedded = EmbeddedView::for_test(&owner.id, None);
                embedded.activate();
                embedded
                    .handle_event(crossterm::event::Event::Paste("draft".into()))
                    .await
                    .unwrap();
                view.structured_preview_pending = false;
                view.structured_mount_activate = None;
                view.structured_preview = Some(embedded);
                view.apply_session_feed();
                assert!(view.confirm_dialog.is_none());
            }
            view.structured_preview.as_mut().unwrap().deactivate();
            view.apply_session_feed();
            assert_eq!(
                view.structured_preview.as_ref().unwrap().composer_text(),
                "draft"
            );
            assert!(respond(Err("must not replay reveal".into())).is_none());
        }
        assert_eq!(
            view.confirm_dialog.as_ref().unwrap().action(),
            "resume_reveal"
        );
        assert!(!view.retained_reveal_dialog_pending);
        assert!(matches!(
            view.retained_reveal.as_ref(),
            Some(NamespaceIntent::Reveal { id, attach: true, .. }) if id == &target.id
        ));
        assert!(view.pending_created_attach.is_none());
    }
}

/// A namespace write can refuse a real send preparation, then lose its own
/// receipt. Keep Blocked waits for a later acknowledgement; neither choice
/// consumes the unrelated send's reopening record.
#[tokio::test]
#[serial]
async fn refused_send_waits_for_namespace_resolution() {
    use crate::daemon::{GroupLocation, NamespaceMutation};
    use crate::tui::home::{live_send::LiveSendTarget, NamespaceIntent};
    for keep in [false, true] {
        let (_temp, _guard) = test_home();
        let mut owner = Instance::new("visible", "/tmp/owner");
        owner.source_profile = "test".into();
        Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, groups| {
                *rows = vec![owner.clone()];
                let mut group = Group::new("collapsed", "collapsed");
                group.collapsed = true;
                *groups = vec![group];
                Ok(())
            })
            .unwrap();
        let state = native_state(&["test"]).await;
        let mut view = test_view(Some("test"));
        apply_published(&mut view, &state).await;
        view.select_session_by_id(&owner.id);
        let mut capture = view.session_feed.namespace_capture_for_test();
        view.set_group_collapsed(
            GroupLocation {
                profile: "test".into(),
                path: "collapsed".into(),
            },
            false,
            NamespaceIntent::Plain,
        )
        .unwrap();
        let Some((NamespaceMutation::CollapseGroup(command), reply)) = capture() else {
            panic!("expected namespace collapse request");
        };
        let refusal = view
            .prepare_send_target(&owner.id, LiveSendTarget::Agent, "draft".into(), None)
            .unwrap_err();
        assert!(
            refusal.to_string().contains("namespace change pending"),
            "{refusal}"
        );
        assert_eq!(view.info_dialog.as_ref().unwrap().title(), "Send Failed");
        let (status, _, body) = request_with_headers(
            &state,
            "PATCH",
            "/api/groups/collapse",
            serde_json::to_value(command).unwrap(),
        )
        .await;
        assert!(status.is_success(), "{status}: {body}");
        reply.lose();
        view.apply_session_feed_before_input();
        assert!(view.session_feed.namespace_indeterminate());
        assert!(view.confirm_dialog.is_none());
        view.handle_key(key(KeyCode::Enter), None);
        assert!(view.confirm_dialog.is_none());
        view.apply_session_feed();
        assert_eq!(
            view.confirm_dialog.as_ref().unwrap().action(),
            "resolve_namespace_indeterminate"
        );
        assert!(view.refused_send_belongs_to(&owner.id));
        assert!(view.send_message_dialog.is_none());
        apply_published(&mut view, &state).await;
        assert!(view.session_feed.current_snapshot_applied());
        if keep {
            view.handle_key(key(KeyCode::Enter), None);
            view.apply_session_feed();
            assert!(view.session_feed.namespace_indeterminate());
            assert!(view.confirm_dialog.is_none());
            assert!(view.send_message_dialog.is_none());
            assert!(view.refused_send_belongs_to(&owner.id));
            view.handle_key(
                KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
                None,
            );
            for ch in "Resolve unknown runtime change".chars() {
                view.handle_key(key(KeyCode::Char(ch)), None);
            }
            view.handle_key(key(KeyCode::Enter), None);
            assert!(view.confirm_dialog.is_none());
            view.apply_session_feed();
            assert_eq!(
                view.confirm_dialog.as_ref().unwrap().action(),
                "resolve_namespace_indeterminate"
            );
        }
        view.handle_key(key(KeyCode::Left), None);
        view.handle_key(key(KeyCode::Enter), None);
        assert!(!view.session_feed.namespace_indeterminate());
        assert!(view.send_message_dialog.is_none(), "no unseen composer");
        view.apply_session_feed();
        assert!(view.send_message_dialog.is_some());
        assert!(!view.refused_send_belongs_to(&owner.id));
        assert!(
            capture().is_none(),
            "acknowledgement never repeats the write"
        );
        let Some(Action::SendMessage(id, text)) = view.handle_key(key(KeyCode::Enter), None) else {
            panic!("expected the original draft");
        };
        assert_eq!((&id, text.as_str()), (&owner.id, "draft"));
        let target = view.take_send_target();
        let mut capture_send = view.session_feed.capture_request_driver_for_test();
        view.prepare_send_target(&id, target, text, None).unwrap();
        let admitted = capture_send().expect("resumed send is actually admitted");
        assert_eq!(admitted.id, owner.id);
    }
}

/// A plain namespace operation does not choose a new row when it finishes.
/// A user who navigated meanwhile should not get the old row's composer.
#[tokio::test]
#[serial]
async fn refused_send_stays_with_its_owner_after_navigation() {
    use crate::daemon::{GroupLocation, MutationReceipt, NamespaceMutation, NamespaceOutcome};
    use crate::tui::home::{live_send::LiveSendTarget, NamespaceIntent};
    let (_temp, _guard) = test_home();
    let mut owner = Instance::new("visible", "/tmp/owner");
    owner.source_profile = "test".into();
    let mut other = Instance::new("other", "/tmp/other");
    other.source_profile = "test".into();
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, groups| {
            *rows = vec![owner.clone(), other.clone()];
            let mut group = Group::new("collapsed", "collapsed");
            group.collapsed = true;
            *groups = vec![group];
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    let mut view = test_view(Some("test"));
    apply_published(&mut view, &state).await;
    view.select_session_by_id(&owner.id);
    let mut respond = view.session_feed.namespace_driver_for_test();
    view.set_group_collapsed(
        GroupLocation {
            profile: "test".into(),
            path: "collapsed".into(),
        },
        false,
        NamespaceIntent::Plain,
    )
    .unwrap();
    let refusal = view
        .prepare_send_target(&owner.id, LiveSendTarget::Agent, "draft".into(), None)
        .unwrap_err();
    assert!(
        refusal.to_string().contains("namespace change pending"),
        "{refusal}"
    );
    assert_eq!(view.info_dialog.as_ref().unwrap().title(), "Send Failed");
    view.handle_key(key(KeyCode::Enter), None);
    assert!(view.session_feed.namespace_blocked());
    assert!(view.refused_send_belongs_to(&owner.id));
    view.select_session_by_id(&other.id);

    let (status, headers, body) = request_with_headers(
        &state,
        "PATCH",
        "/api/groups/collapse",
        serde_json::json!({"group":{"profile":"test","path":"collapsed"},"collapsed":false}),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(matches!(
        respond(Ok(MutationReceipt {
            cursor: receipt_cursor(&headers),
            outcome: NamespaceOutcome::Committed,
        })),
        Some(NamespaceMutation::CollapseGroup(command))
            if command.group.profile == "test" && command.group.path == "collapsed" && !command.collapsed
    ));
    view.apply_session_feed();
    apply_published(&mut view, &state).await;
    view.apply_session_feed();
    assert!(!view.session_feed.namespace_blocked());
    assert_eq!(view.selected_session.as_deref(), Some(other.id.as_str()));
    assert!(view.send_message_dialog.is_none());
    assert!(!view.refused_send_belongs_to(&owner.id));
    assert!(view
        .status_flash_text()
        .is_some_and(|text| text.contains("kept as a draft")));
    assert!(!view
        .send_drafts
        .contains_key(&(other.id.clone(), LiveSendTarget::Agent)));
    assert!(respond(Err("must not replay the collapse".into())).is_none());

    view.select_session_by_id(&owner.id);
    view.open_send_dialog_for(owner.id.clone(), &owner.title, LiveSendTarget::Agent, None);
    let Some(Action::SendMessage(id, text)) = view.handle_key(key(KeyCode::Enter), None) else {
        panic!("expected the original draft");
    };
    assert_eq!((&id, text.as_str()), (&owner.id, "draft"));
    let target = view.take_send_target();
    let mut capture = view.session_feed.capture_request_driver_for_test();
    view.prepare_send_target(&id, target, text, None).unwrap();
    assert_eq!(capture().expect("owner's send is admitted").id, owner.id);
}

/// The rejection's direct dismissal must also preserve the new selection.
#[tokio::test]
#[serial]
async fn refused_send_stays_with_its_owner_after_namespace_rejection() {
    use crate::daemon::{GroupLocation, NamespaceMutation};
    use crate::tui::home::{live_send::LiveSendTarget, NamespaceIntent};
    let (_temp, _guard) = test_home();
    let mut owner = Instance::new("visible", "/tmp/owner");
    owner.source_profile = "test".into();
    let mut other = Instance::new("other", "/tmp/other");
    other.source_profile = "test".into();
    Storage::new_unwatched("test")
        .unwrap()
        .update(|rows, groups| {
            *rows = vec![owner.clone(), other.clone()];
            let mut group = Group::new("collapsed", "collapsed");
            group.collapsed = true;
            *groups = vec![group];
            Ok(())
        })
        .unwrap();
    let state = native_state(&["test"]).await;
    let mut view = test_view(Some("test"));
    apply_published(&mut view, &state).await;
    view.select_session_by_id(&owner.id);
    let mut respond = view.session_feed.namespace_driver_for_test();
    view.set_group_collapsed(
        GroupLocation {
            profile: "test".into(),
            path: "collapsed".into(),
        },
        false,
        NamespaceIntent::Plain,
    )
    .unwrap();
    let refusal = view
        .prepare_send_target(&owner.id, LiveSendTarget::Agent, "draft".into(), None)
        .unwrap_err();
    assert!(
        refusal.to_string().contains("namespace change pending"),
        "{refusal}"
    );
    assert_eq!(view.info_dialog.as_ref().unwrap().title(), "Send Failed");
    view.handle_key(key(KeyCode::Enter), None);
    assert!(view.session_feed.namespace_blocked());
    assert!(view.refused_send_belongs_to(&owner.id));
    view.select_session_by_id(&other.id);

    assert!(matches!(
        respond(Err("collapse refused".into())),
        Some(NamespaceMutation::CollapseGroup(_))
    ));
    view.apply_session_feed();
    assert_eq!(view.info_dialog.as_ref().unwrap().title(), "Runtime change");
    assert!(view.refused_send_belongs_to(&owner.id));
    view.handle_key(key(KeyCode::Enter), None);
    assert!(!view.session_feed.namespace_blocked());
    assert_eq!(view.selected_session.as_deref(), Some(other.id.as_str()));
    assert!(view.send_message_dialog.is_none());
    assert!(!view.refused_send_belongs_to(&owner.id));
    assert!(view
        .status_flash_text()
        .is_some_and(|text| text.contains("kept as a draft")));
    assert!(!view
        .send_drafts
        .contains_key(&(other.id.clone(), LiveSendTarget::Agent)));
    assert!(respond(Err("must not replay the collapse".into())).is_none());

    view.select_session_by_id(&owner.id);
    view.open_send_dialog_for(owner.id.clone(), &owner.title, LiveSendTarget::Agent, None);
    let Some(Action::SendMessage(id, text)) = view.handle_key(key(KeyCode::Enter), None) else {
        panic!("expected the original draft");
    };
    assert_eq!((&id, text.as_str()), (&owner.id, "draft"));
    let target = view.take_send_target();
    let mut capture = view.session_feed.capture_request_driver_for_test();
    view.prepare_send_target(&id, target, text, None).unwrap();
    assert_eq!(capture().expect("owner's send is admitted").id, owner.id);
}

/// A refused reveal retains its real collapse request. Retry commits it and
/// restores the selected row before the unrelated send composer is reopened.
#[tokio::test]
#[serial]
async fn refused_send_waits_for_retained_reveal() {
    use crate::daemon::{MutationReceipt, NamespaceMutation, NamespaceOutcome};
    use crate::tui::home::live_send::LiveSendTarget;
    for retry in [false, true] {
        let (_temp, _guard) = test_home();
        let mut target = Instance::new("hidden", "/tmp/target");
        target.source_profile = "test".into();
        target.group_path = "collapsed".into();
        let mut owner = Instance::new("visible", "/tmp/owner");
        owner.source_profile = "test".into();
        Storage::new_unwatched("test")
            .unwrap()
            .update(|rows, groups| {
                *rows = vec![target.clone(), owner.clone()];
                let mut group = Group::new("collapsed", "collapsed");
                group.collapsed = true;
                *groups = vec![group];
                Ok(())
            })
            .unwrap();
        let state = native_state(&["test"]).await;
        let mut view = test_view(Some("test"));
        view.group_by = crate::session::config::GroupByMode::Group;
        apply_published(&mut view, &state).await;
        view.select_session_by_id(&owner.id);
        let mut respond = view.session_feed.namespace_driver_for_test();
        assert!(!view.reveal_session(&target.id, false).unwrap());
        let refusal = view
            .prepare_send_target(&owner.id, LiveSendTarget::Agent, "draft".into(), None)
            .unwrap_err();
        assert!(
            refusal.to_string().contains("namespace change pending"),
            "{refusal}"
        );
        assert_eq!(view.info_dialog.as_ref().unwrap().title(), "Send Failed");
        assert!(matches!(
            respond(Err("group expansion refused".into())),
            Some(NamespaceMutation::CollapseGroup(_))
        ));
        view.apply_session_feed_before_input();
        view.handle_key(key(KeyCode::Enter), None);
        assert!(view.confirm_dialog.is_none());
        view.apply_session_feed();
        assert_eq!(
            view.confirm_dialog.as_ref().unwrap().action(),
            "resume_reveal"
        );
        assert!(view.refused_send_belongs_to(&owner.id));
        assert!(view.send_message_dialog.is_none());
        if !retry {
            view.handle_key(key(KeyCode::Esc), None); // explicit Keep Draft
            view.apply_session_feed();
            if view.info_dialog.is_some() {
                view.handle_key(key(KeyCode::Enter), None);
            }
            view.apply_session_feed();
            assert_eq!(view.selected_session.as_deref(), Some(owner.id.as_str()));
            assert!(view.send_message_dialog.is_some());
            assert!(!view.refused_send_belongs_to(&owner.id));
        } else {
            view.handle_key(key(KeyCode::Left), None);
            view.handle_key(key(KeyCode::Enter), None);
            assert!(view.session_feed.namespace_blocked());
            view.apply_session_feed();
            assert!(view.send_message_dialog.is_none());
            assert!(view.refused_send_belongs_to(&owner.id));
            let (status, headers, body) = request_with_headers(
                &state,
                "PATCH",
                "/api/groups/collapse",
                serde_json::json!({"group":{"profile":"test","path":"collapsed"},"collapsed":false}),
            )
            .await;
            assert!(status.is_success(), "{status}: {body}");
            assert!(matches!(
                respond(Ok(MutationReceipt {
                    cursor: receipt_cursor(&headers),
                    outcome: NamespaceOutcome::Committed,
                })),
                Some(NamespaceMutation::CollapseGroup(command))
                    if command.group.profile == "test" && command.group.path == "collapsed" && !command.collapsed
            ));
            view.apply_session_feed();
            assert!(
                view.send_message_dialog.is_none(),
                "receipt alone is insufficient"
            );
            apply_published(&mut view, &state).await;
            assert_eq!(view.selected_session.as_deref(), Some(target.id.as_str()));
            assert!(view
                .status_flash_text()
                .is_some_and(|text| text.contains("kept as a draft")));
            if view.info_dialog.is_some() {
                view.handle_key(key(KeyCode::Enter), None);
            }
            view.apply_session_feed();
            assert!(view.send_message_dialog.is_none());
            assert!(!view.refused_send_belongs_to(&owner.id));
            assert_eq!(
                view.send_drafts
                    .get(&(owner.id.clone(), LiveSendTarget::Agent))
                    .map(String::as_str),
                Some("draft")
            );
            assert_eq!(view.selected_session.as_deref(), Some(target.id.as_str()));
            // Only the person's explicit choice to return to the original row
            // may reopen the draft. Never attempt a send on the reveal target.
            view.select_session_by_id(&owner.id);
            view.open_send_dialog_for(owner.id.clone(), &owner.title, LiveSendTarget::Agent, None);
        }
        assert!(respond(Err("must not replay reveal".into())).is_none());
        let Some(Action::SendMessage(id, text)) = view.handle_key(key(KeyCode::Enter), None) else {
            panic!("expected draft");
        };
        assert_eq!((&id, text.as_str()), (&owner.id, "draft"));
        let target = view.take_send_target();
        let mut capture_send = view.session_feed.capture_request_driver_for_test();
        view.prepare_send_target(&id, target, text, None).unwrap();
        let admitted = capture_send().expect("owner's send is actually admitted");
        assert_eq!(admitted.id, owner.id);
    }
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
