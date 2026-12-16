//! Row tags, refused renames, group delete per Profile, and what `N` prefills.

use super::*;

fn worktree_instance(title: &str) -> Instance {
    let mut inst = Instance::new(title, "/tmp/a");
    inst.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature/foo".to_string(),
        main_repo_path: "/tmp/a-main".to_string(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    inst
}

fn workspace_instance() -> Instance {
    let repo = |name: &str| crate::session::WorkspaceRepo {
        name: name.to_string(),
        source_path: format!("/src/{name}"),
        branch: "feature/foo".to_string(),
        worktree_path: format!("/tmp/workspace/{name}"),
        main_repo_path: format!("/src/{name}"),
        managed_by_aoe: true,
        branch_preexisting: false,
        base_branch: None,
        base_branch_override: None,
        diff_base_generation: 0,
    };
    let mut inst = Instance::new("workspace-session", "/tmp/workspace");
    inst.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "feature/foo".to_string(),
        workspace_dir: "/tmp/workspace".to_string(),
        repos: vec![repo("api"), repo("web")],
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });
    inst
}

/// Row tags in the all-profiles view. Branch (the default) owns the branch suffix: a compact
/// last-segment tag, never the raw branch, whether or not the title matches it, and
/// `branch+N` for workspaces. None hides every suffix; Auto shows the profile short code.
#[test]
#[serial]
fn test_row_tag_modes_in_all_profiles_view() {
    use crate::session::config::RowTagMode;
    let cases: [(Instance, RowTagMode, &[&str], &[&str]); 7] = [
        (
            worktree_instance("my-session"),
            RowTagMode::default(),
            &["[foo         ]"],
            &[],
        ),
        (
            worktree_instance("my-session"),
            RowTagMode::Branch,
            &["[foo         ]"],
            &["feature/foo"],
        ),
        (
            worktree_instance("feature/foo"),
            RowTagMode::Branch,
            &["feature/foo"],
            &["[foo"],
        ),
        (
            worktree_instance("my-session"),
            RowTagMode::None,
            &[],
            &["feature/foo", "[foo", "["],
        ),
        (
            workspace_instance(),
            RowTagMode::None,
            &[],
            &["feature/foo", "repos", "["],
        ),
        (
            workspace_instance(),
            RowTagMode::Branch,
            &["[foo+2       ]"],
            &[],
        ),
        (
            Instance::new("A1", "/tmp/a"),
            RowTagMode::Auto,
            &["[a] A1"],
            &["[alp ]"],
        ),
    ];
    for (inst, mode, present, absent) in cases {
        let text = rendered_single_session_text(inst, mode);
        for needle in present {
            assert!(
                text.contains(*needle),
                "{mode:?}: missing {needle:?} in {text:?}"
            );
        }
        for needle in absent {
            assert!(
                !text.contains(*needle),
                "{mode:?}: unexpected {needle:?} in {text:?}"
            );
        }
    }
}

/// Group delete is scoped to the selected group's profile when several profiles own a
/// same-named group: an empty one opens the simple confirm rather than the "delete N
/// sessions" dialog driven by a populated twin, and deleting a populated one leaves the
/// other profiles' group and members alone.
#[tokio::test]
#[serial]
async fn test_group_delete_scoped_to_owning_profile() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    for (profile, instance) in [
        ("alpha", Instance::new("A1", "/tmp/a")),
        ("beta", Instance::new("B1", "/tmp/b")),
    ] {
        let mut instance = instance;
        instance.group_path = "work".to_string();
        let instances = vec![instance];
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|i, g| {
                *i = instances.to_vec();
                *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }
    Storage::new_unwatched("gamma")
        .unwrap()
        .update(|_instances, groups| {
            groups.push(Group::new("work", "work"));
            Ok(())
        })
        .unwrap();
    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    let select_work = |view: &mut HomeView, profile: &str| {
        let work_indices: Vec<usize> = view
            .flat_items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                Item::Group { path, .. } if path == "work" => Some(idx),
                _ => None,
            })
            .collect();
        for idx in work_indices {
            view.cursor = idx;
            view.update_selected();
            if view.selected_group_profile.as_deref() == Some(profile) {
                break;
            }
        }
        assert_eq!(view.selected_group.as_deref(), Some("work"));
        assert_eq!(view.selected_group_profile.as_deref(), Some(profile));
    };

    select_work(&mut view, "gamma");
    view.open_delete_for_selected();
    assert!(
        view.group_delete_options_dialog.is_none(),
        "empty group must not trigger the with-sessions options dialog from a same-named group in another profile"
    );
    assert!(
        view.confirm_dialog.is_some(),
        "empty group should open the simple delete-group confirm"
    );
    view.confirm_dialog = None;

    select_work(&mut view, "alpha");
    super::pickers_groups_sort::settle_delete_group(&state, &mut view)
        .await
        .unwrap();
    assert!(
        !view.group_trees.get("alpha").unwrap().group_exists("work"),
        "alpha's 'work' group should be deleted"
    );
    assert!(
        view.group_trees.get("beta").unwrap().group_exists("work"),
        "beta's 'work' group should be untouched"
    );
    let group_of = |profile: &str| {
        view.instances()
            .find(|i| i.source_profile == profile)
            .unwrap()
            .group_path
            .clone()
    };
    assert_eq!(
        group_of("alpha"),
        "",
        "alpha's instance should be ungrouped"
    );
    assert_eq!(
        group_of("beta"),
        "work",
        "beta's instance should stay in 'work'"
    );
}

// Four rename-collision behaviors (untied duplicate-pair reject, group-only change allowed,
// tied derived-destination collision, cross-profile target collision) share one test because
// they need the same `#[serial]`-forcing setup: an isolated home, several HomeView/Storage
// instances, and a process-global `tie_workdir_to_name` flip. Each asserts independently.
#[tokio::test]
#[serial]
async fn test_rename_selected_rejects_all_identity_collisions_and_allows_group_only_change() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("test").unwrap();
    let existing = Instance::new("main branch", "/tmp/repo/");
    let target = Instance::new("throwaway", "/tmp/stale");
    let target_id = target.id.clone();
    storage
        .update(|instances, _groups| {
            *instances = vec![existing, target];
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
    view.selected_session = Some(target_id.clone());
    storage
        .update(|instances, _groups| {
            instances
                .iter_mut()
                .find(|instance| instance.id == target_id)
                .unwrap()
                .project_path = "/tmp/repo".to_string();
            Ok(())
        })
        .unwrap();

    // Model the daemon ingesting the peer's durable edit while Home still displays /tmp/stale.
    let mut canonical_rows = storage.load_complete_with_groups().unwrap().0;
    for row in &mut canonical_rows {
        row.source_profile = "test".to_owned();
    }
    *state.instances.write().await = canonical_rows;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    super::pickers_groups_sort::settle_rename(&state, &mut view, "main branch", None, None, false)
        .await
        .expect_err("durable identity collision");
    assert!(view.info_dialog.is_some());
    assert_eq!(view.get_instance(&target_id).unwrap().title, "throwaway");
    assert_eq!(
        view.get_instance(&target_id).unwrap().project_path,
        "/tmp/repo"
    );

    view.info_dialog = None;
    super::pickers_groups_sort::settle_rename(&state, &mut view, "", Some("work"), None, false)
        .await
        .unwrap();
    assert!(view.info_dialog.is_none());
    assert_eq!(view.get_instance(&target_id).unwrap().group_path, "work");
    let stored = storage.load().unwrap();
    let target = stored
        .iter()
        .find(|instance| instance.id == target_id)
        .unwrap();
    assert_eq!(target.title, "throwaway");
    assert_eq!(target.group_path, "work");

    // Tied routing derives the destination path from the new title. Reject a
    // collision on that final pair before attempting the git worktree move.
    let tie_guard = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let derived_existing = Instance::new("main branch", "/tmp/worktrees/main-branch");
    let mut tied_target = Instance::new("throwaway", "/tmp/worktrees/throwaway");
    tied_target.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "throwaway".to_string(),
        main_repo_path: "/tmp/repo".to_string(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    let tied_id = tied_target.id.clone();
    storage
        .update(|instances, _groups| {
            *instances = vec![derived_existing, tied_target];
            Ok(())
        })
        .unwrap();
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut view).await;
    view.selected_session = Some(tied_id.clone());
    view.info_dialog = None;
    super::pickers_groups_sort::settle_rename(&state, &mut view, "main branch", None, None, false)
        .await
        .expect_err("durable derived-destination collision");
    assert!(view.info_dialog.is_some());
    let tied_stored = storage.load().unwrap();
    let tied_target = tied_stored
        .iter()
        .find(|instance| instance.id == tied_id)
        .unwrap();
    assert_eq!(tied_target.title, "throwaway");
    assert_eq!(tied_target.project_path, "/tmp/worktrees/throwaway");

    drop(tie_guard);

    // Moving between profiles checks the authoritative target storage, not
    // only the source profile or unified-view cache.
    let alpha = Storage::new_unwatched("alpha").unwrap();
    let beta = Storage::new_unwatched("beta").unwrap();
    let source = Instance::new("source", "/tmp/profile-collision");
    let source_id = source.id.clone();
    alpha
        .update(|instances, _groups| {
            *instances = vec![source];
            Ok(())
        })
        .unwrap();
    beta.update(|instances, _groups| {
        *instances = vec![Instance::new("occupied", "/tmp/profile-collision")];
        Ok(())
    })
    .unwrap();
    let mut unified = HomeView::new_for_test(
        None,
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    let unified_state = native_state(&["alpha", "beta"]).await;
    apply_published(&mut unified, &unified_state).await;
    unified.selected_session = Some(source_id.clone());
    let error = super::pickers_groups_sort::settle_rename(
        &unified_state,
        &mut unified,
        "occupied",
        None,
        Some("beta"),
        false,
    )
    .await
    .expect_err("target-profile identity collision must reject the transaction");
    assert!(error.to_string().contains("duplicate"));
    assert_eq!(
        alpha
            .load()
            .unwrap()
            .iter()
            .find(|instance| instance.id == source_id)
            .unwrap()
            .title,
        "source"
    );
    assert_eq!(beta.load().unwrap().len(), 1);
}

/// `N` on a session copies its agent as well as its path and group, but never its yolo; on a
/// group row there is no session to copy from, so the form keeps its defaults.
#[test]
#[serial]
fn test_shift_n_carries_the_selected_sessions_agent_but_not_its_yolo() {
    let mut codex = instance_in("work-project", "/tmp/work", "work");
    codex.tool = "codex".to_string();
    codex.yolo_mode = true;
    let mut env = seeded_env(test_home(), &[codex], true);
    env.view
        .set_available_tools(AvailableTools::with_tools(&["claude", "codex"]));

    let session_row = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { .. }))
        .expect("the session row");
    let group_row = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { path, .. } if path == "work"))
        .expect("the work group row");

    for (row, tool) in [(session_row, "codex"), (group_row, "claude")] {
        env.view.new_dialog = None;
        env.view.cursor = row;
        env.view.update_selected();

        env.view.handle_key(key(KeyCode::Char('N')), None);
        let dialog = env.view.new_dialog.as_ref().expect("N should open dialog");
        assert_eq!(dialog.group_value(), "work");
        assert_eq!(dialog.path_value(), "/tmp/work");
        assert_eq!(dialog.selected_tool(), tool, "row {row}");
        assert!(
            !dialog.yolo_value(),
            "yolo is never carried over: row {row}"
        );
    }
}
