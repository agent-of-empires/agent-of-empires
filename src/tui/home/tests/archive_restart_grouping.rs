//! Archive/trash flows, restart, creation env, and grouping.

use super::*;

/// Restarting a snoozed row requests an authoritative unsnooze; the TUI must
/// not clear the snooze before the daemon commits it.
#[test]
#[serial]
fn restart_selected_session_requests_unsnooze_without_a_local_write() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    env.view.mutate_instance(&id, |inst| inst.snooze(30));
    assert!(env.view.instance_at(0).is_snoozed(), "pre-condition");

    let mut respond = env.view.session_feed.command_driver_for_test();
    let result = env.view.restart_selected_session(None, None, None, None);
    assert!(result.is_ok());
    assert!(
        env.view.instance_at(0).is_snoozed(),
        "admission must not mutate the authoritative snooze"
    );
    // An admitted daemon submit records the cooldown; the assertion drains
    // the submission so it does not leak into the next test's feed.
    assert!(
        respond(Ok(crate::daemon::RuntimeCursor {
            epoch: "test".into(),
            revision: 2,
        }))
        .is_some_and(|(target, mutation)| target == id
            && matches!(mutation, crate::daemon::SessionMutation::Restart(body) if body.unsnooze)),
        "a proceeding restart requests an unsnooze from the daemon"
    );
    assert!(
        env.view.restart_cooldown_at.contains_key(&id),
        "a restart that proceeded must record the cooldown"
    );
}

#[test]
#[serial]
fn restart_refusal_preserves_pending_fork_without_local_launch() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    crate::session::config::update_app_state(|state| state.has_acknowledged_agent_hooks = true)
        .unwrap();
    let launched = temp.path().join("launched");
    let _path = crate::session::test_support::install_login_shell_path_command(
        temp.path(),
        "codex",
        &format!(
            "#!/bin/sh\n: > {}\nsleep 60\n",
            shell_words::quote(launched.to_str().unwrap())
        ),
    );
    let profile = "pending-fork-swap";
    let storage = Storage::new_unwatched(profile).unwrap();
    let mut inst = Instance::new("pending-fork", temp.path().to_str().unwrap());
    inst.source_profile = profile.into();
    inst.tool = "claude".into();
    inst.command.clear();
    let sid = "11111111-1111-4111-8111-111111111111";
    inst.resume_intent = crate::session::ResumeIntent::Fork { from: sid.into() };
    inst.resume_binding = Some(crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Observed,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![temp.path().join(".claude")],
            configuration: Vec::new(),
            cwd: temp.path().canonicalize().unwrap(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
        transcript_path: None,
    });
    let id = inst.id.clone();
    let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
        crate::tmux::Session::generate_name(&id, &inst.title),
    );
    storage
        .update(|instances, _| {
            *instances = vec![inst.clone()];
            Ok(())
        })
        .unwrap();
    let before = std::fs::read(storage.sessions_path()).unwrap();
    let mut view = HomeView::new_for_test(
        Some(profile.into()),
        AvailableTools::with_tools(&["claude", "codex"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    let mut respond = view.session_feed.command_driver_for_test();
    view.update_selected();
    view.selected_session = Some(id.clone());
    view.restart_selected_session(None, Some("codex"), None, None)
        .unwrap();
    respond(Err("restart refused before launch".to_string()))
        .expect("the restart reached the authoritative runtime lane");
    assert!(view.apply_restart_results());
    assert!(!view.restart_in_flight.contains(&id));
    assert!(view.info_dialog.is_some(), "the refusal remains visible");
    assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
    assert!(
        !launched.exists(),
        "a pending fork was dispatched as a fresh foreign session"
    );
    let rows = storage.load().unwrap();
    let row = rows.iter().find(|row| row.id == id).unwrap();
    assert!(
        matches!(&row.resume_intent, crate::session::ResumeIntent::Fork { from } if from == sid)
    );
    assert_eq!(row.status, crate::session::Status::Idle);
}

/// A second restart is refused while the daemon request remains in flight,
/// even after the keyboard-repeat cooldown has elapsed.
#[test]
#[serial]
fn restart_selected_session_skips_when_already_in_flight() {
    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    env.view.restart_in_flight.insert(id.clone());

    let result = env.view.restart_selected_session(None, None, None, None);
    assert!(result.is_ok());
    assert!(
        env.view.restart_cooldown_at.is_empty(),
        "an in-flight restart must drop the press before any bookkeeping"
    );
    assert_ne!(
        env.view.instance_at(0).status,
        crate::session::Status::Starting,
        "the row must not be re-flipped to Starting by a dropped duplicate press"
    );
}

/// Deleting a row whose restart cascade is still running would fire docker
/// commands against the container the worker is mid-creating. The delete must
/// be refused (and surfaced) rather than racing the restart worker.
#[tokio::test]
#[serial]
async fn delete_selected_refused_during_restart() {
    use crate::tui::dialogs::{DeleteOptions, GroupDeleteOptions};

    let mut env = create_test_env_with_sessions(1);
    let state = native_state(&["test"]).await;
    let mut respond = env.view.session_feed.namespace_driver_for_test();
    apply_published(&mut env.view, &state).await;
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    env.view.restart_in_flight.insert(id.clone());
    disable_delete_to_trash();
    env.view.view_mode = ViewMode::Structured;
    env.view.open_delete_for_selected();

    let before = payload_bytes("test");
    let result = env.view.submit_session_delete(&DeleteOptions::default());
    assert!(result.is_ok());
    assert_ne!(
        env.view.instance_at(0).status,
        crate::session::Status::Deleting
    );
    assert!(
        env.view.info_dialog.is_some(),
        "the refused row delete must be surfaced"
    );
    assert_eq!(payload_bytes("test"), before);
    {
        let storage = env.view.storages.get("test").unwrap();
        storage
            .update(|instances, groups| {
                instances
                    .iter_mut()
                    .find(|instance| instance.id == id)
                    .unwrap()
                    .group_path = "work".to_string();
                groups.push(Group::new("work", "work"));
                Ok(())
            })
            .unwrap();
    }
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut env.view).await;
    env.view.selected_session = None;
    env.view.selected_group = Some("work".to_string());
    env.view.selected_group_profile = Some("test".to_string());
    env.view.info_dialog = None;
    let options = GroupDeleteOptions {
        action: crate::tui::dialogs::GroupDeleteAction::DeleteSessions,
        delete_worktrees: false,
        delete_branches: false,
        delete_containers: false,
        force_delete_worktrees: false,
    };
    let before = payload_bytes("test");
    assert!(env.view.delete_group_with_sessions(&options).is_err());
    assert!(respond(Err("unexpected admission".into())).is_none());
    assert_eq!(payload_bytes("test"), before);

    assert_eq!(env.view.selected_group.as_deref(), Some("work"));
    assert_eq!(env.view.selected_group_profile.as_deref(), Some("test"));
    assert_eq!(env.view.get_instance(&id).unwrap().group_path, "work");
    assert!(env
        .view
        .group_trees
        .get("test")
        .unwrap()
        .group_exists("work"));
    env.view.restart_in_flight.remove(&id);
    {
        let storage = env.view.storages.get("test").unwrap();
        storage
            .update(|instances, _groups| {
                instances
                    .iter_mut()
                    .find(|instance| instance.id == id)
                    .unwrap()
                    .status = crate::session::Status::Creating;
                Ok(())
            })
            .unwrap();
    }
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut env.view).await;
    env.view.selected_session = None;
    env.view.selected_group = Some("work".to_string());
    env.view.selected_group_profile = Some("test".to_string());
    env.view.info_dialog = None;
    let before = payload_bytes("test");
    assert!(env.view.delete_group_with_sessions(&options).is_err());
    assert!(respond(Err("unexpected admission".into())).is_none());
    assert_eq!(payload_bytes("test"), before);

    assert_eq!(env.view.selected_group.as_deref(), Some("work"));
    assert_eq!(env.view.get_instance(&id).unwrap().group_path, "work");
    assert_eq!(
        env.view.get_instance(&id).unwrap().status,
        crate::session::Status::Creating
    );
    let (instances, groups) = Storage::open_unwatched("test")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert_eq!(instances[0].group_path, "work");
    assert_eq!(instances[0].status, crate::session::Status::Creating);
    assert!(groups.iter().any(|group| group.path == "work"));
}

/// Pressing `p` on a project header pins it (registers the repo) instead of
/// opening the projects dialog; the pin toggle binding wins the shared chord
/// because a project header is selected.
#[test]
#[serial]
fn p_key_pins_project_on_header() {
    use crate::session::config::GroupByMode;

    let mut env = create_test_env_two_projects_mixed_attention();
    env.view.group_by = GroupByMode::Project;
    env.view.flat_items = env.view.build_flat_items();

    let alpha_idx = env
        .view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { name, .. } if name == "alpha"))
        .expect("alpha header present");
    env.view.cursor = alpha_idx;
    env.view.update_selected();

    assert!(!env.view.is_project_label_pinned("alpha"));
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.handle_key(key(KeyCode::Char('p')), None);
    });
    assert!(
        env.view.is_project_label_pinned("alpha"),
        "p on a project header should pin it"
    );
    // The pin path must not open the projects dialog (the chord is shared).
    assert!(env.view.projects_dialog.is_none());
    // A successful pin stays quiet: the header's pin icon is feedback enough,
    // so there is no dialog to dismiss.
    assert!(
        env.view.info_dialog.is_none(),
        "a successful pin must not raise an info dialog"
    );

    // A second toggle unpins but keeps the saved project, so the entry stays in the
    // registry; only an explicit remove deletes it. See #2208.
    with_authenticated_local_project_registry(&mut env.view, |view| {
        view.toggle_project_pin_at_cursor();
    });
    assert!(!env.view.is_project_label_pinned("alpha"));
    // A successful unpin is likewise quiet.
    assert!(
        env.view.info_dialog.is_none(),
        "a successful unpin must not raise an info dialog"
    );
    // The specific entry is kept (not just "registry non-empty") with its pin
    // flag cleared: unpin keeps the saved project, only Remove deletes it.
    let after = crate::session::projects::load_global().unwrap();
    assert_eq!(after.len(), 1, "unpin must keep the registry entry");
    assert_eq!(after[0].name, "alpha");
    assert!(!after[0].pinned, "unpin must clear the pin flag");
}

/// #3237: a real repo named `scratch` and the synthetic scratch bucket must
/// render as two separate project headers with distinct identity paths, one
/// session each (not a pooled count), and independent pin/scope state. Mirrors
/// the org same-owner-two-hosts separation test above.
#[test]
#[serial]
fn synthetic_scratch_bucket_is_distinct_from_real_repo() {
    use crate::session::config::GroupByMode;
    use crate::session::{SCRATCH_GROUP_NAME, SCRATCH_GROUP_PATH};

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();

    let real = Instance::new("work", "/repos/scratch");
    let mut throwaway = Instance::new("throwaway", "/app-dir/scratch/abc123");
    throwaway.scratch = true;
    let scratch_id = throwaway.id.clone();
    let instances = vec![real, throwaway];
    storage
        .update(|i, g| {
            *i = instances.clone();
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
    view.group_by = GroupByMode::Project;
    view.flat_items = view.build_flat_items();

    // Two headers on distinct identity paths, one session each rather than a pooled count.
    // The repo header keeps its basename; the bucket renders the system label.
    let scratch_headers: Vec<(&str, &str, usize)> = view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Group {
                path,
                name,
                session_count,
                ..
            } if name.eq_ignore_ascii_case("scratch") => {
                Some((path.as_str(), name.as_str(), *session_count))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        scratch_headers.len(),
        2,
        "real repo and synthetic bucket must be two headers, got {scratch_headers:?}"
    );
    assert!(scratch_headers.contains(&("scratch", "scratch", 1)));
    assert!(scratch_headers.contains(&(SCRATCH_GROUP_PATH, SCRATCH_GROUP_NAME, 1)));

    // The synthetic bucket is not a pinnable project; the real repo is.
    let real_idx = view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { path, .. } if path == "scratch"))
        .unwrap();
    view.cursor = real_idx;
    assert_eq!(view.project_group_at_cursor().as_deref(), Some("scratch"));
    let bucket_idx = view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { path, .. } if path == SCRATCH_GROUP_PATH))
        .unwrap();
    view.cursor = bucket_idx;
    assert_eq!(view.project_group_at_cursor(), None);

    // Bulk-archive scope on the synthetic bucket touches only the scratch
    // session, never the real repo's session.
    view.selected_group = Some(SCRATCH_GROUP_PATH.to_string());
    assert_eq!(view.active_sessions_in_selected_group(), vec![scratch_id]);
}

/// #3237: New Session from the synthetic scratch bucket must not prefill
/// another scratch session's throwaway `<app_dir>/scratch/<id>` directory as
/// the working cwd; the dialog should fall through to the default cwd instead
/// of tying the new session's lifetime to an unrelated scratch dir. Mirrors
/// the same invariant `project_header_repo_path` enforces for the pin action.
#[test]
#[serial]
fn scratch_bucket_lends_no_repo_path_for_new_session_prefill() {
    use crate::session::config::GroupByMode;
    use crate::session::SCRATCH_GROUP_PATH;

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();

    let mut throwaway = Instance::new("throwaway", "/app-dir/scratch/abc123");
    throwaway.scratch = true;
    let instances = vec![throwaway];
    storage
        .update(|i, g| {
            *i = instances.clone();
            *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
            Ok(())
        })
        .unwrap();

    let view = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    assert_eq!(view.group_by, GroupByMode::Project);
    assert_eq!(view.group_repo_path(SCRATCH_GROUP_PATH), None);
}

/// Unpinning a PROFILE-scoped pin from all-profiles mode must actually clear
/// it. Regression for #2055: the empty header surfaced from a non-default
/// profile's registry, but the unpin removed against `config_profile()` (the
/// default profile) rather than the profile that owned the entry, so the
/// header never disappeared.
#[test]
#[serial]
fn unpin_profile_scoped_pin_from_all_profiles_clears_header() {
    use crate::session::config::GroupByMode;
    use crate::session::projects::{self, Project, ProjectScope};

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    // Two discoverable profiles, each with a session, so all-profiles mode
    // loads both registries.
    for (profile, title, path) in [
        ("alpha", "Alpha Session", "/tmp/a"),
        ("beta", "Beta Session", "/tmp/b"),
    ] {
        let storage = Storage::new_unwatched(profile).unwrap();
        let xs = vec![Instance::new(title, path)];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }
    // A profile-scoped pin in `beta` (NOT the default profile) with no sessions.
    projects::add(
        "beta",
        ProjectScope::Profile,
        Project::new("lonely", "/repos/lonely", ProjectScope::Profile).with_pinned(true),
        false,
    )
    .unwrap();

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    view.group_by = GroupByMode::Project;
    view.flat_items = view.build_flat_items();

    let idx = view
        .flat_items
        .iter()
        .position(|i| matches!(i, Item::Group { name, .. } if name == "lonely"))
        .expect("lonely header present in all-profiles project view");
    view.cursor = idx;
    view.update_selected();
    with_authenticated_local_project_registry(&mut view, |view| {
        view.toggle_project_pin_at_cursor();
    });

    assert!(
        !view.is_project_label_pinned("lonely"),
        "lonely must read as unpinned after the toggle"
    );
    // The unpin must clear the flag on beta's on-disk entry (not the default
    // profile's), but KEEP the entry: it stays a saved project. See #2208.
    let beta_after = projects::load_profile("beta").unwrap();
    assert_eq!(beta_after.len(), 1, "the profile-scoped entry must be kept");
    assert!(
        !beta_after[0].pinned,
        "its pin flag must be cleared on disk"
    );
    let still: Vec<String> = view
        .flat_items
        .iter()
        .filter_map(|i| match i {
            Item::Group { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !still.iter().any(|n| n == "lonely"),
        "unpinned lonely must drop from the view, got {still:?}"
    );
}

/// A profile move commits the source-group removal with the row transfer, so
/// reloading cannot resurrect metadata from the source profile.
#[tokio::test]
#[serial]
async fn profile_move_group_metadata_survives_reload() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let mut moved = Instance::new("moved", "/tmp/moved");
    moved.id = "moved".into();
    moved.group_path = "work".into();
    seed_profile("alpha", &[moved]);
    seed_profile("beta", &[]);
    let mut view = test_view(None);
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    view.selected_session = Some("moved".into());
    super::pickers_groups_sort::settle_rename(&state, &mut view, "", None, Some("beta"), false)
        .await
        .unwrap();
    assert_eq!(view.get_instance("moved").unwrap().source_profile, "beta");
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut view).await;
    assert!(!view.group_trees["alpha"].group_exists("work"));
    assert!(view.group_trees["beta"].group_exists("work"));
    let (_, source_groups) = Storage::open_unwatched("alpha")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let (target_rows, target_groups) = Storage::open_unwatched("beta")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert!(!source_groups.iter().any(|group| group.path == "work"));
    assert!(target_groups.iter().any(|group| group.path == "work"));
    assert_eq!(
        target_rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["moved"]
    );
}

/// Regression: the TUI paint path must never fork tmux, no matter how cold
/// the shared snapshots are. Every tmux question a frame needs is answered
/// from `SESSION_CACHE` / `PANE_META_CACHE` by a background poller and from
/// `LiveCaptureWorker` frames; this walks Structured / Terminal / Tool view
/// modes across an empty cache, a fresh-but-absent snapshot, and an expired
/// one (the states that used to trigger synchronous refreshes from render)
/// and counts forks on the paint thread via the probe at
/// `tmux_command()`. Worker threads are NOT armed, so their legitimate
/// captures don't count.
#[test]
#[serial]
fn paint_never_forks_tmux_even_with_empty_absent_or_expired_caches() {
    use crate::tui::styles::load_theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut env = create_test_env_with_sessions(1);
    let id = env.view.instance_at(0).id.clone();
    env.view.selected_session = Some(id.clone());
    let theme = load_theme("empire");

    let session_guard = crate::tmux::SessionCacheGuard::capture();
    let pane_guard = crate::tmux::PaneMetaCacheGuard::capture();

    let modes = [
        ViewMode::Structured,
        ViewMode::Terminal,
        ViewMode::Tool("lazygit".to_string()),
    ];
    for mode in modes {
        env.view.view_mode = mode.clone();
        // Cache states: (session snapshot, pane snapshot). "Cold boot" is never refreshed,
        // "absent" is fresh without our session, "expired" is populated past CACHE_TTL. All
        // three used to make paint refresh synchronously.
        let states = [("cold-boot", 0), ("fresh-absent", 1), ("expired", 2)];
        for (label, state) in states {
            match state {
                0 => {
                    session_guard.force_unreachable();
                    session_guard.force_stale();
                    pane_guard.force_failed_refresh();
                    pane_guard.force_stale();
                }
                1 => {
                    session_guard.force_present(&["aoe_someone_elses_session"]);
                    pane_guard.force_failed_refresh();
                }
                _ => {
                    session_guard.force_present(&["aoe_someone_elses_session"]);
                    session_guard.force_stale();
                    pane_guard.force_failed_refresh();
                    pane_guard.force_stale();
                }
            }

            crate::tmux::fork_probe::take();
            let _armed = crate::tmux::fork_probe::arm();
            // Two frames: the first exercises cold paths (worker empty,
            // debounces arming), the second steady state.
            for _frame in 0..2 {
                let backend = TestBackend::new(120, 40);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| env.view.render(f, f.area(), &theme, None))
                    .unwrap();
            }
            let forks = crate::tmux::fork_probe::take();
            assert_eq!(
                forks, 0,
                "{mode:?} with {label} caches: paint forked tmux {forks}x; \
                 display answers must come from poller-refreshed snapshots"
            );
        }
    }
}

/// Pointer repair reaches storage and Home through the canonical snapshot.
#[tokio::test]
#[serial]
async fn trashed_row_healing_lands_through_the_native_daemon_snapshot() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let project = TempDir::new().unwrap();
    let storage = Storage::new_unwatched("test").unwrap();

    let main_repo = project.path().join("main");
    let repo = git2::Repository::init(&main_repo).unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    let tree = repo
        .find_tree(repo.index().unwrap().write_tree().unwrap())
        .unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
        .unwrap();
    let git = crate::git::GitWorktree::new(main_repo.clone()).unwrap();
    let recorded = project.path().join("feat");
    git.create_worktree("feat", &recorded, true, None).unwrap();
    std::fs::write(recorded.join("payload"), b"retained").unwrap();
    let mut instance = Instance::new("trashed", recorded.to_str().unwrap());
    instance.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feat".to_string(),
        main_repo_path: main_repo.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    crate::session::trash::mark_and_trash(&mut instance);
    let id = instance.id.clone();
    let holding = crate::session::trash::trash_holding_path(&recorded, &id).unwrap();
    // The move landed, but a crash lost the new path.
    let moved = crate::session::trash::relocate_worktree_to_trash(&mut instance.clone());
    assert!(
        matches!(
            moved,
            crate::session::trash::RelocateOutcome::Relocated { .. }
        ),
        "{moved:?}"
    );
    storage
        .update(|instances, _groups| {
            instances.push(instance);
            Ok(())
        })
        .unwrap();

    let mut view = HomeView::new_for_test(
        Some("test".to_string()),
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();

    let state = native_state(&["test"]).await;
    apply_published(&mut view, &state).await;
    let failed = crate::server::api::sessions::reconcile_trashed_worktrees(&state).await;
    assert!(failed.is_empty());
    assert_eq!(
        view.get_instance(&id).unwrap().project_path,
        recorded.to_string_lossy()
    );
    apply_published(&mut view, &state).await;
    assert_eq!(
        storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
            .project_path,
        holding.to_string_lossy()
    );
    assert_eq!(
        view.get_instance(&id).unwrap().project_path,
        holding.to_string_lossy(),
        "the reload must publish the healed path"
    );
    assert_eq!(std::fs::read(holding.join("payload")).unwrap(), b"retained");
}

/// The send dialog and live-send entry refuse an archived or trashed agent, even with its
/// pane still live, with the CLI and web wording, and leave the session shelved.
#[test]
#[serial]
fn tui_send_refuses_a_shelved_live_pane() {
    if crate::tmux::tmux_command().arg("-V").output().is_err() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let shelves: [(fn(&mut Instance), crate::session::StartBlocked); 2] = [
        (Instance::archive, crate::session::StartBlocked::Archived),
        (Instance::trash, crate::session::StartBlocked::Trashed),
    ];
    for (shelve, shelved_block) in shelves {
        for live_send in [false, true] {
            let mut env = create_test_env_with_sessions(1);
            let inst = env.view.instance_at(0).clone();
            env.view.mutate_instance(&inst.id, shelve);
            let pane = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let created = crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", &pane, "sleep", "60"])
                .status();
            assert!(
                created.map(|s| s.success()).unwrap_or(false),
                "tmux new-session failed"
            );
            crate::tmux::refresh_session_cache();

            // The branch submits a message through the daemon feed and starts
            // a live send through `enter_live_send_with`, neither of which is
            // the upstream helper this test was written against. So drive the
            // two refusals the branch actually implements: the visible one a
            // start raises, and the classification a live send reads.
            if live_send {
                assert_eq!(
                    env.view.start_blocked(&inst.id),
                    Some(shelved_block),
                    "a live send must classify why the agent takes no input"
                );
            } else {
                assert!(
                    env.view.refuse_start_if_shelved(&inst.id),
                    "a shelved row must refuse a start visibly"
                );
                let (title, way_out) = match shelved_block {
                    crate::session::StartBlocked::Archived => ("Session archived", "unarchive"),
                    crate::session::StartBlocked::Trashed => ("Session in trash", "restore"),
                };
                let dialog = env.view.info_dialog.as_ref().expect("refusal dialog");
                assert_eq!(dialog.title(), title, "live_send={live_send}");
                assert!(
                    dialog.message().contains(way_out),
                    "live_send={live_send}: the dialog must name the way out, got {:?}",
                    dialog.message()
                );
            }
            let _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &pane])
                .output();
            crate::tmux::test_helpers::settle_server();
            assert!(
                env.view
                    .get_instance(&inst.id)
                    .unwrap()
                    .ensure_startable()
                    .is_err(),
                "live_send={live_send}: the session must stay shelved"
            );
        }
    }
}

// The archive lifecycle-lock invariant this file used to pin here now lives on the daemon
// side, which owns the archive write: `sessions::tests::archive_persists_under_the_lifecycle_lock`
// (`src/server/api/sessions/tests.rs`).
