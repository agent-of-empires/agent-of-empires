//! List rendering and persisted view state.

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

/// In a single-profile view Auto omits the profile tag (the list title already names it);
/// Profile renders it anyway.
#[test]
#[serial]
fn test_row_tag_profile_modes_in_filtered_view() {
    use crate::session::config::RowTagMode;
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);
    let storage = Storage::new_unwatched("alpha").unwrap();
    let instances = vec![Instance::new("A1", "/tmp/a")];
    storage
        .update(|i, g| {
            *i = instances.to_vec();
            *g = GroupTree::new_with_groups(&instances, &[]).get_all_groups();
            Ok(())
        })
        .unwrap();
    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view = HomeView::new_for_test(
        Some("alpha".to_string()),
        tools,
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();
    view.group_by = crate::session::config::GroupByMode::Group;
    for (mode, expect_tag) in [(RowTagMode::Auto, false), (RowTagMode::Profile, true)] {
        view.row_tag_mode = mode;
        view.flat_items = view.build_flat_items();
        let row = view
            .flat_items
            .iter()
            .find(|item| matches!(item, Item::Session { .. }))
            .expect("session row");
        let text = rendered_row_text(&view, row);
        assert_eq!(text.contains("[a] A1"), expect_tag, "{mode:?}: {text:?}");
        assert_eq!(text.contains('['), expect_tag, "{mode:?}: {text:?}");
    }
}

fn tagged_view(filter: Option<&str>, mode: crate::session::config::RowTagMode) -> HomeView {
    let mut view = test_view(filter);
    view.group_by = crate::session::config::GroupByMode::Group;
    view.row_tag_mode = mode;
    view.show_activity_age = true;
    view.flat_items = view.build_flat_items();
    view
}

fn row_text_for_title(view: &HomeView, title: &str, width: u16) -> String {
    let row = view
        .flat_items
        .iter()
        .find(|item| {
            matches!(item, Item::Session { id, .. }
                if view.get_instance(id).is_some_and(|inst| inst.title == title))
        })
        .unwrap_or_else(|| panic!("no row titled {title:?}"));
    view.render_item_line(
        row,
        false,
        false,
        &crate::tui::styles::Theme::default(),
        width,
        false,
    )
    .spans
    .iter()
    .map(|s| s.content.as_ref())
    .collect()
}

fn boxed_instance(title: &str) -> Instance {
    let mut inst = Instance::new(title, "/tmp/a");
    inst.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "img".into(),
        container_name: "ctr".into(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    inst
}

#[test]
#[serial_test::serial(hook_base)]
fn profile_tag_leads_the_title_when_every_initial_differs() {
    use crate::session::config::RowTagMode;
    let (_temp, _guard) = test_home();
    let (_hooks, _, _hooks_dir) = crate::hooks::test_support::BaseGuard::ready();
    let mut urgent = Instance::new("urgent", "/tmp/a");
    urgent.status = Status::Running;
    let hook_dir = crate::hooks::ensure_instance_dir_path(&urgent.id).unwrap();
    std::fs::write(hook_dir.join("attention.json"), r#"{"urgent":true}"#).unwrap();
    let mut snoozed = Instance::new("snoozed", "/tmp/a");
    snoozed.snoozed_until =
        Some(crate::time::Timestamp::now() + crate::time::Duration::minutes(15));
    let mut ignored = Instance::new("ignored", "/tmp/a");
    ignored.ignored_at = Some(crate::time::Timestamp::now());
    seed_profile(
        "work",
        &[
            Instance::new("plain", "/tmp/a"),
            urgent,
            snoozed,
            ignored,
            worktree_instance("wt-session"),
            boxed_instance("boxed"),
        ],
    );
    seed_profile("dev", &[Instance::new("other", "/tmp/b")]);
    let mut view = tagged_view(None, RowTagMode::Auto);
    let cases = [
        (RowTagMode::Auto, "plain", "[w] plain"),
        (RowTagMode::Profile, "plain", "[w] plain"),
        (RowTagMode::Auto, "urgent", "[w] ! urgent"),
        (RowTagMode::Auto, "snoozed", "[w] z snoozed"),
        (RowTagMode::Auto, "ignored", "[w] i ignored"),
        (RowTagMode::Profile, "urgent", "[w] ! urgent"),
        (RowTagMode::Profile, "snoozed", "[w] z snoozed"),
        (RowTagMode::Profile, "ignored", "[w] i ignored"),
        (RowTagMode::Auto, "other", "[d] other"),
        (
            RowTagMode::Branch,
            "wt-session",
            "wt-session  [foo         ]",
        ),
        (RowTagMode::Sandbox, "boxed", "boxed  [sb]"),
    ];
    for (mode, title, expected) in cases {
        view.row_tag_mode = mode;
        let text = row_text_for_title(&view, title, 80);
        assert!(text.contains(expected), "{mode:?} {title}: {text:?}");
        assert!(
            !text.contains("[wor ]") && !text.contains("[dev ]"),
            "{mode:?} {title}: {text:?}"
        );
        if matches!(mode, RowTagMode::Branch | RowTagMode::Sandbox) {
            assert!(!text.contains("[w]"), "{mode:?} {title}: {text:?}");
        }
    }
}

#[test]
#[serial]
fn profile_tag_keeps_today_codes_when_initials_collide_or_are_wide() {
    use crate::session::config::RowTagMode;
    let rested = |title: &str, path: &str| {
        let mut inst = Instance::new(title, path);
        inst.status = Status::Idle;
        inst.idle_entered_at =
            Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(5));
        inst
    };
    let cases: [(&str, &str, &str, &str); 3] = [
        ("work", "web", "[wor ] plain-first", "[web ] plain-second"),
        ("work", "界面", "[wor ] plain-first", "[界面] plain-second"),
        ("work", "ｶﾞｻﾞ", "[wor ] plain-first", "[ｶﾞｻﾞ] plain-second"),
    ];
    for (first, second, first_row, second_row) in cases {
        let (_temp, _guard) = test_home();
        seed_profile(first, &[rested("plain-first", "/tmp/a")]);
        seed_profile("staged", &[rested("plain-second", "/tmp/b")]);
        let profiles_dir = crate::session::get_app_dir().unwrap().join("profiles");
        std::fs::rename(profiles_dir.join("staged"), profiles_dir.join(second)).unwrap();
        let view = tagged_view(None, RowTagMode::Auto);
        for (title, expected) in [("plain-first", first_row), ("plain-second", second_row)] {
            let text = row_text_for_title(&view, title, 80);
            assert!(text.contains(expected), "{second}: {text:?}");
            assert!(!text.contains("[ ]"), "{second}: {text:?}");
            for width in [40u16, 24] {
                let text = row_text_for_title(&view, title, width);
                assert!(text.contains("5m"), "{second} {width}: {text:?}");
                assert!(
                    crate::tui::components::rendered_width(&text) <= usize::from(width),
                    "{second} {width}: {text:?}"
                );
            }
        }
    }
}

#[test]
#[serial]
fn halfwidth_kana_branch_tag_leaves_the_age_whole_at_every_width() {
    let (_temp, _guard) = test_home();
    let mut inst = worktree_instance("wt-session");
    inst.worktree_info.as_mut().unwrap().branch = "fix/ﾊﾞｯｸﾞ".into();
    inst.status = Status::Idle;
    inst.idle_entered_at = Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(5));
    seed_profile("work", &[inst]);
    let view = tagged_view(None, crate::session::config::RowTagMode::Branch);
    assert!(row_text_for_title(&view, "wt-session", 80).contains("[ﾊﾞｯｸﾞ"));
    for width in 24u16..=60 {
        let text = row_text_for_title(&view, "wt-session", width);
        assert!(text.contains("5m"), "{width}: {text:?}");
        assert!(
            crate::tui::components::rendered_width(&text) <= usize::from(width),
            "{width}: {text:?}"
        );
    }
}

#[test]
#[serial]
fn profile_tag_follows_every_profile_in_the_snapshot_not_the_filtered_view() {
    use crate::session::config::RowTagMode;
    let (_temp, _guard) = test_home();
    seed_profile("work", &[Instance::new("plain", "/tmp/a")]);
    seed_profile("dev", &[]);
    let mut view = tagged_view(Some("work"), RowTagMode::Profile);
    let text = row_text_for_title(&view, "plain", 80);
    assert!(text.contains("[w] plain"), "{text:?}");

    with_authenticated_local_project_registry(&mut view, |_| seed_profile("web", &[]));
    let text = row_text_for_title(&view, "plain", 80);
    assert!(text.contains("[wor ] plain"), "{text:?}");

    with_authenticated_local_project_registry(&mut view, |_| {
        let profiles_dir = crate::session::get_app_dir().unwrap().join("profiles");
        std::fs::remove_dir_all(profiles_dir.join("web")).unwrap();
    });
    let text = row_text_for_title(&view, "plain", 80);
    assert!(text.contains("[w] plain"), "{text:?}");
}

#[test]
#[serial]
fn profile_tag_stays_while_the_title_is_cut_on_narrow_rows() {
    use crate::session::config::RowTagMode;
    let (_temp, _guard) = test_home();
    let rested = crate::time::Timestamp::now() - crate::time::Duration::minutes(5);
    let mut plain = Instance::new("plain-long-title-for-narrow-rows", "/tmp/a");
    let mut with_status = Instance::new("status-long-title-for-narrow-rows", "/tmp/a");
    let mut structured = Instance::new("structured-long-title-for-narrow-rows", "/tmp/a");
    structured.view = crate::session::View::Structured;
    for inst in [&mut plain, &mut with_status, &mut structured] {
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(rested);
    }
    let status_id = with_status.id.clone();
    seed_profile("work", &[plain, with_status, structured]);
    seed_profile("dev", &[]);
    let mut view = tagged_view(None, RowTagMode::Auto);
    view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [
            {"plugin_id":"gh","slot":"row-badge","id":"a","session_id":status_id,"payload":{"text":"ZQ"}}
        ],
        "notifications": []
    }))
    .unwrap();

    for width in [33u16, 28, 22, 16] {
        for (title, lead) in [
            ("plain-long-title-for-narrow-rows", "[w] p"),
            ("status-long-title-for-narrow-rows", "[w] s"),
        ] {
            let text = row_text_for_title(&view, title, width);
            assert!(text.contains(lead), "{width}: {text:?}");
            assert!(text.contains('\u{2026}'), "{width}: {text:?}");
        }
    }
    let text = row_text_for_title(&view, "status-long-title-for-narrow-rows", 33);
    assert!(text.contains("ZQ"), "{text:?}");

    let text = row_text_for_title(&view, "structured-long-title-for-narrow-rows", 80);
    assert!(text.contains("5m"), "{text:?}");
    let text = row_text_for_title(&view, "structured-long-title-for-narrow-rows", 33);
    let badge_at = text.find(" [structured]").expect("badge follows the title");
    assert!(text.contains("[w] s"), "{text:?}");
    assert!(text.contains('\u{2026}'), "{text:?}");
    assert!(!text.contains("5m"), "{text:?}");
    assert_eq!(
        crate::tui::components::rendered_width(&text[..badge_at]),
        33,
        "{text:?}"
    );
}

#[test]
#[serial]
fn plugin_statuses_align_before_activity_age() {
    let (_temp, _guard) = test_home();
    let mut first = Instance::new("short", "/tmp/a");
    first.status = Status::Idle;
    first.idle_entered_at = Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(5));
    let mut second = Instance::new("a longer title", "/tmp/a");
    second.view = crate::session::View::Structured;
    let ids = [first.id.clone(), second.id.clone()];
    seed_profile("alpha", &[first, second]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.show_activity_age = true;
    view.flat_items = view.build_flat_items();
    view.plugin_ui.snapshot = serde_json::from_value(serde_json::json!({
        "entries": [
            {"plugin_id":"gh","slot":"row-badge","id":"a","session_id":ids[0],"payload":{"text":"LONG"}},
            {"plugin_id":"linear","slot":"row-badge","id":"b","session_id":ids[1],"payload":{"text":"X"}}
        ],
        "notifications": []
    })).unwrap();
    let theme = crate::tui::styles::Theme::default();
    for (id, label) in ids.iter().zip(["LONG", "X"]) {
        let row = view
            .flat_items
            .iter()
            .find(|item| matches!(item, Item::Session { id: row_id, .. } if row_id == id))
            .unwrap();
        let line = view.render_item_line(row, false, false, &theme, 60, false);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            crate::tui::components::rendered_width(&text),
            60,
            "{text:?}"
        );
        let end = text.find(label).unwrap() + label.len();
        assert_eq!(
            crate::tui::components::rendered_width(&text[..end]),
            53,
            "{text:?}"
        );
        if id == &ids[0] {
            assert!(text.ends_with("5m "), "{text:?}");
        } else {
            assert!(text.ends_with("       "), "{text:?}");
        }
    }
    view.plugin_ui.snapshot.entries[0].payload["text"] = serde_json::json!("日本語日本語");
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { id, .. } if id == &ids[0]))
        .unwrap()
        .clone();
    let mut saw_truncated = false;
    for width in 20..60 {
        let line = view.render_item_line(&row, false, false, &theme, width, false);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.contains("日…") && text.ends_with("5m ") {
            saw_truncated = true;
            assert_eq!(
                crate::tui::components::rendered_width(&text),
                width as usize,
                "{text:?}"
            );
        }
    }
    assert!(saw_truncated, "expected a truncated wide glyph");

    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { id, .. } if id == &ids[1]))
        .unwrap()
        .clone();
    let mut saw_fallback = false;
    for width in 20..60 {
        view.show_activity_age = false;
        let without = view.render_item_line(&row, false, false, &theme, width, false);
        view.show_activity_age = true;
        let with = view.render_item_line(&row, false, false, &theme, width, false);
        let without: String = without.spans.iter().map(|s| s.content.as_ref()).collect();
        let with: String = with.spans.iter().map(|s| s.content.as_ref()).collect();
        if without.contains('X') && with.ends_with("X ") {
            saw_fallback = true;
        }
    }
    assert!(
        saw_fallback,
        "expected status to use the empty age slot when necessary"
    );
}

/// `show_activity_age` hides the right-edge age column on an Idle row, and a title too
/// long for a narrow pane is shortened with an ellipsis so the age stays.
#[test]
#[serial]
fn test_show_activity_age_toggles_age_column() {
    let (_temp, _guard) = test_home();
    let mut inst = Instance::new("a-very-long-session-title", "/tmp/a");
    inst.status = Status::Idle;
    inst.idle_entered_at = Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(5));
    seed_profile("alpha", &[inst]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    for (show, expect_age) in [(true, true), (false, false)] {
        view.show_activity_age = show;
        let text = rendered_row_text(&view, &row);
        assert_eq!(
            text.trim_end().ends_with("5m"),
            expect_age,
            "{show}: {text:?}"
        );
    }

    view.show_activity_age = true;
    let text = view
        .render_item_line(
            &row,
            false,
            false,
            &crate::tui::styles::Theme::default(),
            25,
            false,
        )
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<String>();
    assert!(text.contains('\u{2026}'), "{text:?}");
    assert!(text.trim_end().ends_with("5m"), "{text:?}");
    assert_eq!(
        crate::tui::components::rendered_width(&text),
        25,
        "{text:?}"
    );
}

/// An active row has no age, so with a badge it must not reserve the age slot: the full
/// title fits and the badge stays right-aligned at the row edge.
#[test]
#[serial]
fn test_empty_age_slot_does_not_truncate_active_title() {
    let (_temp, _guard) = test_home();
    let title = "nineteen-char-title";
    let mut inst = Instance::new(title, "/tmp/a");
    inst.view = crate::session::View::Structured;
    inst.status = Status::Running;
    seed_profile("alpha", &[inst]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    for show in [true, false] {
        view.show_activity_age = show;
        let text = view
            .render_item_line(
                &row,
                false,
                false,
                &crate::tui::styles::Theme::default(),
                35,
                false,
            )
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert!(text.contains(title), "{show}: {text:?}");
        assert!(!text.contains('\u{2026}'), "{show}: {text:?}");
        assert!(
            text.trim_end().ends_with(" [structured]"),
            "{show}: {text:?}"
        );
        assert_eq!(
            crate::tui::components::rendered_width(&text),
            35,
            "{show}: {text:?}"
        );
    }
}

/// `session.show_structured_badge = false` drops the `[structured]` suffix and hands
/// its cells back to the title.
#[test]
#[serial]
fn test_show_structured_badge_toggle() {
    let (_temp, _guard) = test_home();
    let title = "structured-row";
    let mut inst = Instance::new(title, "/tmp/a");
    inst.view = crate::session::View::Structured;
    inst.status = Status::Running;
    seed_profile("alpha", &[inst]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    let render = |view: &HomeView| -> String {
        view.render_item_line(
            &row,
            false,
            false,
            &crate::tui::styles::Theme::default(),
            26,
            false,
        )
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect()
    };
    view.show_structured_badge = true;
    let with_badge = render(&view);
    assert!(with_badge.contains("[structured]"), "{with_badge:?}");
    assert!(!with_badge.contains(title), "{with_badge:?}");
    view.show_structured_badge = false;
    let without_badge = render(&view);
    assert!(!without_badge.contains("[structured]"), "{without_badge:?}");
    assert!(without_badge.contains(title), "{without_badge:?}");
}

/// Agent view marks a row whose paired terminal survives detach; Terminal view does not,
/// since its icon already carries that state.
#[test]
#[serial]
fn test_agent_row_marks_running_paired_terminal() {
    let (_temp, _guard) = test_home();
    let inst = Instance::new("shell-owner", "/tmp/a");
    let term = crate::tmux::TerminalSession::generate_name(&inst.id, &inst.title);
    seed_profile("alpha", &[inst]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    let Item::Session { id, .. } = &row else {
        unreachable!("session row");
    };
    let line = |view: &HomeView| {
        view.render_item_line(
            &row,
            false,
            false,
            &crate::tui::styles::Theme::default(),
            40,
            false,
        )
        .spans
        .iter()
        .map(|s| s.content.to_string())
        .collect::<String>()
    };

    let cases = [
        ("terminal running", true, ViewMode::Structured, true),
        ("no terminal", false, ViewMode::Structured, false),
        ("terminal view", true, ViewMode::Terminal, false),
    ];
    for (name, running, mode, expect_badge) in cases {
        view.mutate_instance(id, |instance| {
            instance.auxiliary = vec![crate::session::AuxiliaryObservation {
                target: crate::session::AuxiliaryTarget::Host { index: 0 },
                pane: crate::session::PaneObservation {
                    state: if running {
                        crate::session::PanePresence::Alive
                    } else {
                        crate::session::PanePresence::Absent
                    },
                    tmux_session: running.then(|| term.clone()),
                    legacy_tool: None,
                },
            }];
        });
        view.view_mode = mode;
        let text = line(&view);
        assert_eq!(
            text.trim_end()
                .ends_with(crate::tui::home::icons::ICON_TERMINAL),
            expect_badge,
            "{name}: {text:?}"
        );
    }
}

/// On a row too narrow for title and branch tag, the tag gives way and the title stays.
#[test]
#[serial]
fn test_branch_tag_yields_to_title_on_narrow_row() {
    let (_temp, _guard) = test_home();
    seed_profile("alpha", &[worktree_instance("my-session")]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.row_tag_mode = crate::session::config::RowTagMode::Branch;
    view.show_activity_age = false;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    let render = |width| -> String {
        view.render_item_line(
            &row,
            false,
            false,
            &crate::tui::styles::Theme::default(),
            width,
            false,
        )
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect()
    };
    let wide = render(60);
    assert!(
        wide.contains("my-session") && wide.contains("[foo"),
        "{wide:?}"
    );
    let narrow = render(18);
    assert!(narrow.contains("my-session"), "{narrow:?}");
    assert!(!narrow.contains("[foo"), "{narrow:?}");
}

#[tokio::test]
#[serial]
async fn test_create_session_in_all_mode_is_findable() {
    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    // Create a profile so "all" mode has something
    let storage = Storage::new_unwatched("alpha").unwrap();
    {
        let xs = vec![Instance::new("Existing", "/tmp/a")];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    let state = native_state(&["alpha"]).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    // A row created elsewhere (the daemon, the CLI) lands through the reload
    // path, which is the only creator left once creation is daemon-owned.
    let mut created = Instance::new("New Session", "/tmp/new-session");
    created.source_profile = "alpha".to_string();
    let session_id = created.id.clone();
    storage
        .update(|rows, _| {
            rows.push(created.clone());
            Ok(())
        })
        .unwrap();
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut view).await;

    // In unified view, the session IS findable (fixes #419)
    assert!(
        view.get_instance(&session_id).is_some(),
        "session created in all-mode should be findable by get_instance"
    );
    assert_eq!(
        view.get_instance(&session_id).unwrap().source_profile,
        "alpha"
    );
}

#[tokio::test]
#[serial]
async fn test_canonical_refresh_preserves_per_profile_collapsed_state() {
    use crate::session::GroupTree;

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    // Create alpha with group "work" (collapsed)
    let storage_a = Storage::new_unwatched("alpha").unwrap();
    let mut inst_a = Instance::new("A1", "/tmp/a");
    inst_a.group_path = "work".to_string();
    let mut tree_a = GroupTree::new_with_groups(&[inst_a.clone()], &[]);
    tree_a.toggle_collapsed("work");
    storage_a
        .update(|i, g| {
            *i = [inst_a].to_vec();
            *g = tree_a.get_all_groups();
            Ok(())
        })
        .unwrap();

    // Create beta with group "work" (expanded, the default)
    let storage_b = Storage::new_unwatched("beta").unwrap();
    let mut inst_b = Instance::new("B1", "/tmp/b");
    inst_b.group_path = "work".to_string();
    let tree_b = GroupTree::new_with_groups(&[inst_b.clone()], &[]);
    storage_b
        .update(|i, g| {
            *i = [inst_b].to_vec();
            *g = tree_b.get_all_groups();
            Ok(())
        })
        .unwrap();

    // Load unified view
    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.update_selected();

    // Verify per-profile collapsed state is preserved
    let alpha_tree = view.group_trees.get("alpha").unwrap();
    let alpha_work = alpha_tree
        .get_all_groups()
        .into_iter()
        .find(|g| g.path == "work")
        .expect("alpha should have work group");
    assert!(
        alpha_work.collapsed,
        "alpha's 'work' group should be collapsed"
    );

    let beta_tree = view.group_trees.get("beta").unwrap();
    let beta_work = beta_tree
        .get_all_groups()
        .into_iter()
        .find(|g| g.path == "work")
        .expect("beta should have work group");
    assert!(
        !beta_work.collapsed,
        "beta's 'work' group should be expanded"
    );

    // A canonical refresh preserves each profile's persisted collapse state.
    super::pickers_groups_sort::refresh_native_fixture(&state, &mut view).await;

    // Reload from disk and verify alpha's collapsed state survived
    let (_, groups_a) = storage_a.load_with_groups().unwrap();
    let saved_a = groups_a
        .iter()
        .find(|g| g.path == "work")
        .expect("alpha should still have work group on disk");
    assert!(
        saved_a.collapsed,
        "alpha's 'work' collapsed state should persist to disk"
    );

    let (_, groups_b) = storage_b.load_with_groups().unwrap();
    let saved_b = groups_b
        .iter()
        .find(|g| g.path == "work")
        .expect("beta should still have work group on disk");
    assert!(
        !saved_b.collapsed,
        "beta's 'work' expanded state should persist to disk"
    );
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

/// Changing a session's profile via the rename dialog must transfer its group metadata in
/// the same storage transaction, or the source reloads an empty duplicate while the target
/// row renders under a separately created group.
#[tokio::test]
#[serial]
async fn test_rename_profile_change_prunes_source_group() {
    use crate::session::GroupTree;

    let temp = TempDir::new().unwrap();
    let _guard = setup_test_home(&temp);

    // alpha has one session in "work"; beta exists but is empty.
    let storage_a = Storage::new_unwatched("alpha").unwrap();
    let mut inst_a = Instance::new("A1", "/tmp/a");
    inst_a.group_path = "work".to_string();
    let id = inst_a.id.clone();
    let tree_a = GroupTree::new_with_groups(&[inst_a.clone()], &[]);
    storage_a
        .update(|i, g| {
            *i = [inst_a].to_vec();
            *g = tree_a.get_all_groups();
            Ok(())
        })
        .unwrap();
    let _storage_b = Storage::new_unwatched("beta").unwrap();

    let tools = AvailableTools::with_tools(&["claude"]);
    let mut view =
        HomeView::new_for_test(None, tools, crate::file_watch::FileWatchService::noop()).unwrap();
    let profiles = crate::session::list_profiles().unwrap();
    let state = native_state(&profiles.iter().map(String::as_str).collect::<Vec<_>>()).await;
    apply_published(&mut view, &state).await;
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    view.selected_session = Some(id.clone());

    // Move the session alpha -> beta, keeping the same group name.
    super::pickers_groups_sort::settle_rename(&state, &mut view, "", None, Some("beta"), false)
        .await
        .unwrap();

    let moved = view.get_instance(&id).unwrap();
    assert_eq!(moved.source_profile, "beta");
    assert_eq!(moved.group_path, "work");
    assert!(
        view.group_trees.get("beta").unwrap().group_exists("work"),
        "beta should own the 'work' group after the move"
    );
    assert!(
        !view
            .group_trees
            .get("alpha")
            .map(|t| t.group_exists("work"))
            .unwrap_or(false),
        "alpha's now-empty 'work' group should be pruned after the profile move"
    );
    let (_, source_groups) = Storage::new_unwatched("alpha")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let (_, target_groups) = Storage::new_unwatched("beta")
        .unwrap()
        .load_with_groups()
        .unwrap();
    assert!(!source_groups.iter().any(|group| group.path == "work"));
    assert!(target_groups.iter().any(|group| group.path == "work"));
}

#[test]
#[serial]
fn test_shift_n_opens_prefilled_dialog_from_session() {
    let mut env = create_test_env_with_groups();
    assert!(env.view.new_dialog.is_none());

    // Move cursor to the "work-project" session (grouped under "work")
    // flat_items: [Group("personal"), Session("personal-project"), Group("work"), Session("work-project"), Session("ungrouped")]
    let work_session_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { id, .. } if env.view.get_instance(id).map(|i| i.title.as_str()) == Some("work-project")))
        .expect("work-project session should exist in flat_items");
    env.view.cursor = work_session_idx;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('N')), None);
    let dialog = env.view.new_dialog.as_ref().expect("N should open dialog");
    assert_eq!(dialog.path_value(), "/tmp/work");
    assert_eq!(dialog.group_value(), "work");
    assert!(dialog.title_focused(), "N with a known path lands on Title");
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
fn test_shift_n_opens_prefilled_dialog_from_group() {
    let mut env = create_test_env_with_groups();

    // Move cursor to a group row
    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { path, .. } if path == "work"))
        .expect("work group should exist in flat_items");
    env.view.cursor = group_idx;
    env.view.update_selected();

    env.view.handle_key(key(KeyCode::Char('N')), None);
    let dialog = env.view.new_dialog.as_ref().expect("N should open dialog");
    assert_eq!(dialog.group_value(), "work");
    // The group has a member at "/tmp/work", so the path is borrowed from it
    // instead of being left on the default cwd (issue #2023).
    assert_eq!(dialog.path_value(), "/tmp/work");
}

#[test]
#[serial]
fn test_group_context_menu_new_session_prefills_path() {
    use crate::tui::dialogs::ContextMenuAction;

    let mut env = create_test_env_with_groups();

    // Move cursor to the "work" group row, as a right-click would.
    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { path, .. } if path == "work"))
        .expect("work group should exist in flat_items");
    env.view.cursor = group_idx;
    env.view.update_selected();

    // The group right-click menu's "New Session" routes here.
    env.view
        .dispatch_context_menu_action(ContextMenuAction::NewFromSelection);
    let dialog = env
        .view
        .new_dialog
        .as_ref()
        .expect("NewFromSelection should open the new-session dialog");
    assert_eq!(dialog.path_value(), "/tmp/work");
    assert_eq!(dialog.group_value(), "work");
}

/// In project mode the group label is the repo basename, and the group menu's New Session
/// still borrows the member repo path; with no agents installed it points at agent setup
/// instead, like 'n'.
#[test]
#[serial]
fn test_group_context_menu_new_session_project_mode_and_no_agents() {
    use crate::session::config::GroupByMode;
    use crate::tui::dialogs::ContextMenuAction;

    let mut env = create_test_env_with_groups();
    env.view.group_by = GroupByMode::Project;
    env.view.flat_items = env.view.build_flat_items();
    let group_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Group { name, .. } if name == "work"))
        .expect("work project group should exist in flat_items");
    env.view.cursor = group_idx;
    env.view.update_selected();

    env.view
        .dispatch_context_menu_action(ContextMenuAction::NewFromSelection);
    let dialog = env
        .view
        .new_dialog
        .as_ref()
        .expect("NewFromSelection should open the new-session dialog");
    assert_eq!(
        dialog.path_value(),
        "/tmp/work",
        "project-mode prefill should borrow the member repo path"
    );

    env.view.new_dialog = None;
    env.view.available_tools = AvailableTools::with_tools(&[]);
    // Otherwise a Session start would install the bundled agent, which the form offers.
    crate::session::config::update_config(|config| config.acp.auto_install_adapters = false)
        .unwrap();
    env.view
        .dispatch_context_menu_action(ContextMenuAction::NewFromSelection);
    assert!(
        env.view.new_dialog.is_none(),
        "no agents means the new-session form must not open"
    );
    assert!(env.view.no_agents_dialog.is_some());
}

#[test]
#[serial]
fn test_session_context_menu_new_session_prefills_from_session() {
    use crate::tui::dialogs::ContextMenuAction;

    let mut env = create_test_env_with_groups();

    // Move cursor onto the "work-project" session row, as a right-click would.
    let target_id = env
        .view
        .instances
        .values()
        .find(|i| i.repo_path() == "/tmp/work")
        .map(|i| i.id.clone())
        .expect("work-project instance should exist");
    let session_idx = env
        .view
        .flat_items
        .iter()
        .position(|item| matches!(item, Item::Session { id, .. } if *id == target_id))
        .expect("work-project session row should exist in flat_items");
    env.view.cursor = session_idx;
    env.view.update_selected();

    // The session right-click menu's "New Session" routes here, prefilling the
    // dialog from the right-clicked session's repo path and group (issue #2023).
    env.view
        .dispatch_context_menu_action(ContextMenuAction::NewFromSelection);
    let dialog = env
        .view
        .new_dialog
        .as_ref()
        .expect("NewFromSelection should open the new-session dialog");
    assert_eq!(dialog.path_value(), "/tmp/work");
    assert_eq!(dialog.group_value(), "work");
}

/// A session created without its on_create setup says so on its row, and the badge is counted
/// in the row's width, so a long title is truncated rather than pushing it off the edge.
#[test]
#[serial]
fn a_session_created_without_setup_shows_its_badge() {
    let (_temp, _guard) = test_home();
    let mut tagged = Instance::new("a-title-long-enough-to-need-truncating", "/tmp/a");
    tagged.created_without_setup = true;
    tagged.status = Status::Running;
    let mut plain = Instance::new("plain", "/tmp/b");
    plain.status = Status::Running;
    seed_profile("alpha", &[tagged, plain]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row_text = |view: &HomeView, title: &str| {
        let row = view
            .flat_items
            .iter()
            .find(|item| matches!(item, Item::Session { id, .. } if view.get_instance(id).is_some_and(|i| i.title.starts_with(title))))
            .cloned()
            .expect("session row");
        view.render_item_line(
            &row,
            false,
            false,
            &crate::tui::styles::Theme::default(),
            35,
            false,
        )
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<String>()
    };
    let text = row_text(&view, "a-title");
    assert!(text.trim_end().ends_with(" [no setup]"), "{text:?}");
    assert!(
        text.contains('\u{2026}'),
        "the title yields first: {text:?}"
    );
    assert_eq!(
        crate::tui::components::rendered_width(&text),
        35,
        "{text:?}"
    );
    assert!(!row_text(&view, "plain").contains("[no setup]"));
}

/// Pins the shared narrow-row fallback, which `[no setup]` inherits: once the room beside
/// the badges drops under the minimum title width, the title takes the row and every
/// trailing badge falls past its edge, this one included. A wider row keeps both badges.
#[test]
#[serial]
fn a_narrow_row_with_two_badges_gives_the_title_the_row() {
    let (_temp, _guard) = test_home();
    let mut inst = Instance::new("a-title-long-enough-to-need-truncating", "/tmp/a");
    inst.created_without_setup = true;
    inst.view = crate::session::View::Structured;
    inst.status = Status::Running;
    seed_profile("alpha", &[inst]);
    let mut view = test_view(Some("alpha"));
    view.group_by = crate::session::config::GroupByMode::Group;
    view.flat_items = view.build_flat_items();
    let row = view
        .flat_items
        .iter()
        .find(|item| matches!(item, Item::Session { .. }))
        .cloned()
        .expect("session row");
    // (row width, badges visible within it)
    for (width, visible) in [(30usize, false), (60, true)] {
        let text: String = view
            .render_item_line(
                &row,
                false,
                false,
                &crate::tui::styles::Theme::default(),
                width as u16,
                false,
            )
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        let mut used = 0;
        let shown: String = text
            .chars()
            .take_while(|c| {
                used += crate::tui::components::rendered_width(&c.to_string());
                used <= width
            })
            .collect();
        assert!(
            text.contains(" [no setup] [structured]"),
            "{width}: {text:?}"
        );
        for badge in ["[no setup]", "[structured]"] {
            assert_eq!(
                shown.contains(badge),
                visible,
                "{width}: {badge} in {shown:?}"
            );
        }
    }
}
