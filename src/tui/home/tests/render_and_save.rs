//! Row tags, refused renames, group delete per Profile, and what `N` prefills.

use super::*;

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

#[test]
#[serial]
fn a_launch_that_changed_after_the_form_was_accepted_creates_nothing() {
    let mut env = create_test_env_empty();
    let project = tempfile::tempdir().unwrap();
    let path = project.path().display().to_string();
    let mut dialog = crate::tui::dialogs::NewSessionDialog::new(
        AvailableTools::with_tools(&["claude"]),
        Vec::new(),
        "test",
        vec!["test".to_string()],
    );
    dialog.set_path(path);
    dialog.focus_title();
    let submitted = dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let crate::tui::dialogs::DialogResult::Submit(data) = submitted else {
        panic!("the form did not submit");
    };
    env.view.new_dialog = Some(dialog);
    // What a follow-up prompt leaves time for.
    crate::session::config::update_config(|config| {
        let args = &mut config.session.agent_extra_args;
        args.insert("claude".into(), "--new".into());
    })
    .unwrap();

    env.view.request_creation(data, None, None, false);

    assert!(env.view.new_dialog.is_some() && env.view.creating_stub_id.is_none());
}
