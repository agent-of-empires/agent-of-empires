use super::*;
use crate::session::test_support::declare_profile_agents;
use crate::session::{Config, Instance, SandboxInfo};
use crate::tui::dialogs::test_keys::{alt_key, ctrl_key, key};
use crate::tui::dialogs::test_render::find;
use std::fs;

const TEST_PATH: &str = ".";

/// Field layout with one tool and one profile: path 0, title 1, more 2, then
/// when unfolded yolo, aoe tools, worktree, group.
fn single_tool_dialog() -> NewSessionDialog {
    NewSessionDialog::new_with_tools(vec!["claude"], TEST_PATH.to_string())
}

/// Field layout with two tools: path 0, tool 1, title 2, more 3, then when
/// unfolded yolo, aoe tools, worktree, sandbox (when a runtime is available), group.
fn multi_tool_dialog() -> NewSessionDialog {
    NewSessionDialog::new_with_tools(vec!["claude", "opencode"], TEST_PATH.to_string())
}

fn sandboxed_dialog() -> NewSessionDialog {
    let mut dialog = multi_tool_dialog();
    dialog.docker_available = true;
    dialog.sandbox_enabled = true;
    dialog.title = Input::new("Test".to_string());
    dialog
}

/// Unfolds More options and focuses the row `field` picks.
fn focus(dialog: &mut NewSessionDialog, field: impl Fn(&FieldIndices) -> usize) {
    dialog.more_options = true;
    dialog.focused_field = field(&dialog.field_indices());
}

fn type_str(dialog: &mut NewSessionDialog, text: &str) {
    for c in text.chars() {
        dialog.handle_key(key(KeyCode::Char(c)));
    }
}

fn submitted(result: DialogResult<NewSessionData>) -> NewSessionData {
    match result {
        DialogResult::Submit(data) => data,
        _ => panic!("expected Submit"),
    }
}

fn screen_of(dialog: &mut NewSessionDialog, width: u16, height: u16) -> String {
    use ratatui::{backend::TestBackend, Terminal};
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let theme = crate::tui::styles::Theme::default();
    terminal
        .draw(|frame| dialog.render(frame, frame.area(), &theme))
        .expect("render");
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

fn draw(dialog: &mut NewSessionDialog) -> ratatui::buffer::Buffer {
    crate::tui::dialogs::test_render::draw(100, 40, |f, theme| dialog.render(f, f.area(), theme))
}

/// A suggestion with an empty prompt and no source text: just the Prompt row.
fn suggested_dialog() -> NewSessionDialog {
    let mut dialog = single_tool_dialog();
    let mut origin = github_origin();
    origin.source_text = None;
    dialog.set_suggestion(String::new(), origin);
    dialog
}

fn github_origin() -> super::PromptOrigin {
    super::PromptOrigin {
        provider: "GitHub".to_string(),
        source_ref: "#4562".to_string(),
        reason: "review requested from you".to_string(),
        source_text: Some("PR body: please review the \u{1b}[1mRFC\u{1b}[0m".to_string()),
        suggestion: None,
    }
}

#[test]
fn a_suggested_prompt_is_one_attributed_line_edited_with_ctrl_o() {
    let mut dialog = single_tool_dialog();
    let prompt = "Review PR 4562. ".repeat(8);
    dialog.set_suggestion(prompt.clone(), github_origin());
    let screen = screen_of(&mut dialog, 100, 40);
    for expected in [
        "From GitHub \u{b7} #4562 \u{b7} review requested from you",
        "Prompt from GitHub, not checked by AoE",
        "Ctrl+O view or edit",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}");
    }
    assert!(screen.contains("Prompt: "), "{screen}");
    assert!(screen.contains("Review PR 4562. Review"), "{screen}");

    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    assert!(dialog.prompt_editor);
    type_str(&mut dialog, "!");
    dialog.handle_key(key(KeyCode::Enter));
    type_str(&mut dialog, "?");
    dialog.handle_key(key(KeyCode::Esc));
    assert!(!dialog.prompt_editor);
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
        Some(format!("{prompt}!\n?"))
    );

    dialog.prompt = Input::default();
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(
        screen.contains("Prompt: none \u{b7} Ctrl+O view source"),
        "{screen}"
    );
}

/// The Agent row warns when the Daemon would not type the prompt into what launches.
#[test]
fn the_agent_row_warns_when_the_prompt_would_go_unsent() {
    // (command, prompt, warns)
    for (command, prompt, warns) in [
        ("", "fix it", false),
        ("claude", "fix it", false),
        ("bash", "fix it", true),
        ("my-wrapper --flag", "fix it", true),
        ("bash", "", false),
    ] {
        let mut dialog = suggested_dialog();
        dialog.command_override = Input::new(command.to_string());
        type_str(&mut dialog, prompt);
        let screen = screen_of(&mut dialog, 120, 40);
        assert_eq!(
            screen.contains("won't receive the prompt"),
            warns,
            "{command:?} {prompt:?}\n{screen}"
        );
    }
    // Issue text on is a prompt too, and an empty field launches the configured override.
    for (issue_on, config_override, warns) in [
        (true, None, true),
        (false, None, false),
        (false, Some("my-claude"), true),
    ] {
        let mut dialog = multi_tool_dialog();
        dialog.set_suggestion(String::new(), github_origin());
        dialog.issue_text_enabled = issue_on;
        if let Some(command) = config_override {
            dialog.prompt = Input::new("fix it".to_string());
            dialog
                .agent_command_override
                .insert("claude".to_string(), command.to_string());
        } else {
            dialog.command_override = Input::new("bash".to_string());
        }
        assert_eq!(
            dialog.prompt_undeliverable(),
            warns,
            "issue={issue_on} override={config_override:?}"
        );
    }
    // The focused Agent row's hints never crowd it out.
    let mut dialog = multi_tool_dialog();
    dialog.set_suggestion("fix it".to_string(), github_origin());
    dialog.command_override = Input::new("bash".to_string());
    focus(&mut dialog, |f| f.tool);
    let screen = screen_of(&mut dialog, 120, 40);
    assert!(screen.contains("won't receive the prompt"), "{screen}");
}

#[test]
fn a_pasted_prompt_keeps_its_newlines_but_other_fields_stay_single_line() {
    for editor in [false, true] {
        let mut dialog = suggested_dialog();
        if editor {
            dialog.handle_key(ctrl_key(KeyCode::Char('o')));
        }
        dialog.handle_paste("line one\nline two\r\nline three\rline four");
        dialog.handle_key(key(KeyCode::Esc));
        assert_eq!(
            submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
            Some("line one\nline two\nline three\nline four".to_string()),
            "editor open: {editor}"
        );
    }

    let mut dialog = single_tool_dialog();
    focus(&mut dialog, |f| f.title);
    dialog.handle_paste("one\ntwo");
    assert_eq!(dialog.title.value(), "onetwo");
}

#[test]
fn hostile_suggestion_text_is_neutralised_and_a_blank_one_is_omitted() {
    let mut dialog = single_tool_dialog();
    dialog.set_suggestion("run \u{1b}[31mnow\nthen stop".to_string(), github_origin());
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(!screen.contains('\u{1b}'));
    assert!(screen.contains("run \u{fffd}[31mnow "), "{screen}");
    assert!(
        screen.contains("│then stop "),
        "the newline breaks the row: {screen}"
    );

    let mut dialog = single_tool_dialog();
    dialog.set_suggestion("   ".to_string(), github_origin());
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
        None,
        "a blank prompt is omitted, which creation would reject"
    );
}

#[test]
fn ctrl_o_shows_the_source_text_above_the_prompt_and_ctrl_p_keeps_its_pickers() {
    let mut dialog = single_tool_dialog();
    dialog.set_suggestion("Review PR 4562".to_string(), github_origin());
    assert!(!screen_of(&mut dialog, 100, 40).contains("PR body"));

    assert!(matches!(
        dialog.handle_key(ctrl_key(KeyCode::Char('o'))),
        DialogResult::Continue
    ));
    assert!(dialog.prompt_editor);
    let screen = screen_of(&mut dialog, 100, 40);
    for expected in [
        "From GitHub, not checked by AoE",
        "PR body: please review the \u{fffd}[1mRFC\u{fffd}[0m",
        "Review PR 4562",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}");
    }
    assert!(!screen.contains('\u{1b}'));

    // Esc closes the editor, not the form, and keeps the text.
    dialog.handle_key(key(KeyCode::Esc));
    assert!(!dialog.prompt_editor);
    assert_eq!(dialog.prompt.value(), "Review PR 4562");

    // Ctrl+P on the group row still opens its picker, never the editor.
    dialog.existing_groups = vec!["work".to_string()];
    focus(&mut dialog, |f| f.group);
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(!dialog.prompt_editor);
    assert!(dialog.group_picker.is_active());

    let mut dialog = single_tool_dialog();
    let mut origin = github_origin();
    origin.source_text = None;
    dialog.set_suggestion("Review PR 4562".to_string(), origin);
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    assert!(screen_of(&mut dialog, 100, 40).contains("No source text."));
}

#[test]
fn enter_submits_the_form_and_esc_cancels() {
    let data = submitted(single_tool_dialog().handle_key(key(KeyCode::Enter)));
    assert_eq!(
        data.title, "",
        "an empty title passes through to the builder"
    );
    assert_eq!(data.path, TEST_PATH);
    assert_eq!(data.group, "");
    assert_eq!(data.tool, "claude");
    assert_eq!(data.profile, "default");

    let mut dialog = single_tool_dialog();
    dialog.title = Input::new("My Custom Title".to_string());
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).title,
        "My Custom Title"
    );

    let mut dialog = single_tool_dialog();
    dialog.error_message = Some("Some error".to_string());
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Esc)),
        DialogResult::Cancel
    ));
    assert_eq!(dialog.error_message, None);

    assert!(matches!(
        single_tool_dialog().handle_key(key(KeyCode::F(1))),
        DialogResult::Continue
    ));
}

/// The name of the focused row, for asserting focus order.
fn focused_row(dialog: &NewSessionDialog) -> &'static str {
    let f = dialog.field_indices();
    [
        ("prompt", f.prompt),
        ("path", f.path),
        ("tool", f.tool),
        ("title", f.title),
        ("issue", f.issue_text),
        ("more", f.more),
        ("profile", f.profile),
        ("structured", f.structured),
        ("yolo", f.yolo),
        ("aoe", f.mcp_access),
        ("worktree", f.worktree),
        ("sandbox", f.sandbox),
        ("group", f.group),
    ]
    .into_iter()
    .find(|(_, index)| *index == dialog.focused_field)
    .map_or("none", |(name, _)| name)
}

#[test]
#[serial_test::serial]
fn the_tool_row_cycles_and_submits_the_picked_tool() {
    let mut dialog = NewSessionDialog::new_with_tools(
        vec!["claude", "opencode", "codex"],
        TEST_PATH.to_string(),
    );
    focus(&mut dialog, |f| f.tool);
    for (code, expected) in [
        (KeyCode::Right, 1),
        (KeyCode::Right, 2),
        (KeyCode::Right, 0),
        (KeyCode::Left, 2),
        (KeyCode::Left, 1),
    ] {
        dialog.handle_key(key(code));
        assert_eq!(dialog.tool_index, expected);
    }

    // Digits jump straight to a tool; out-of-range digits are ignored.
    for (c, expected) in [('3', 2), ('1', 0), ('9', 0), ('2', 1)] {
        dialog.handle_key(key(KeyCode::Char(c)));
        assert_eq!(dialog.tool_index, expected);
    }
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).tool,
        "opencode"
    );

    let mut dialog = multi_tool_dialog();
    focus(&mut dialog, |f| f.tool);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(dialog.tool_index, 1);
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).tool,
        "opencode"
    );

    // Space and digits are ordinary text on a text field, and a lone tool never cycles.
    let mut dialog = multi_tool_dialog();
    focus(&mut dialog, |f| f.title);
    dialog.handle_key(key(KeyCode::Char(' ')));
    dialog.handle_key(key(KeyCode::Char('2')));
    assert_eq!(dialog.title.value(), " 2");
    assert_eq!(dialog.tool_index, 0);

    let mut dialog = single_tool_dialog();
    focus(&mut dialog, |f| f.yolo);
    dialog.handle_key(key(KeyCode::Left));
    assert_eq!(dialog.tool_index, 0);
}

#[test]
#[serial_test::serial]
fn reselecting_the_current_tool_keeps_its_edits() {
    let mut dialog = NewSessionDialog::new_with_tools(
        vec!["claude", "opencode", "codex"],
        TEST_PATH.to_string(),
    );
    focus(&mut dialog, |f| f.tool);
    dialog.handle_key(key(KeyCode::Char('2')));
    dialog.extra_args = Input::new("--model fast".to_string());
    dialog.command_override = Input::new("wrapper".to_string());
    dialog.yolo_mode = !dialog.yolo_mode_default;

    dialog.handle_key(key(KeyCode::Char('2')));
    // Alt+digit is not a pick.
    dialog.handle_key(alt_key(KeyCode::Char('3')));
    assert_eq!(dialog.tool_index, 1);
    assert_eq!(dialog.extra_args.value(), "--model fast");
    assert_eq!(dialog.command_override.value(), "wrapper");
    assert_ne!(dialog.yolo_mode, dialog.yolo_mode_default);

    // The footer and row advertise the digits while the Tool row has focus.
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(screen.contains("[2] OpenCode  →"), "{screen}");
    assert!(screen.contains("1-3 pick"), "{screen}");
}

#[test]
fn the_aoe_tools_row_cycles_both_ways_and_submits_its_level() {
    use aoe_daemon_client::McpAccess::{Full, Inherit, Profile, Tree};
    let mut dialog = single_tool_dialog();
    dialog.title = Input::new("Test".to_string());
    focus(&mut dialog, |f| f.mcp_access);
    assert_eq!(dialog.mcp_access, Inherit);
    for expected in [Tree, Profile, Full, Inherit] {
        dialog.handle_key(key(KeyCode::Right));
        assert_eq!(dialog.mcp_access, expected);
    }
    for expected in [Full, Profile, Tree, Inherit] {
        dialog.handle_key(key(KeyCode::Left));
        assert_eq!(dialog.mcp_access, expected);
    }
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).mcp_access,
        Tree
    );
}

#[test]
fn yolo_toggles_on_its_own_row_independently_of_the_sandbox() {
    let mut dialog = sandboxed_dialog();
    focus(&mut dialog, |f| f.yolo);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.yolo_mode);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.yolo_mode);

    // (sandbox on?, submitted sandbox, submitted yolo)
    for sandbox in [true, false] {
        let mut dialog = sandboxed_dialog();
        dialog.sandbox_enabled = sandbox;
        dialog.sandbox_dirty = true;
        dialog.yolo_mode = true;
        let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
        assert_eq!(data.sandbox, sandbox);
        assert!(data.yolo_mode);
    }

    // Turning the sandbox off leaves yolo alone.
    let mut dialog = sandboxed_dialog();
    dialog.yolo_mode = true;
    focus(&mut dialog, |f| f.sandbox);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.sandbox_enabled);
    assert!(dialog.yolo_mode);
}

#[test]
#[serial_test::serial]
fn the_sandbox_image_always_submits_whatever_the_field_holds() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let project = temp_home.path().join("project");
    fs::create_dir(&project).expect("project directory");
    for (sandbox, image, want) in [
        (true, "custom/image:tag", "custom/image:tag"),
        (true, "  custom/image:tag  ", "custom/image:tag"),
        (true, "", ""),
        (false, "custom/image:tag", "custom/image:tag"),
    ] {
        let mut dialog = NewSessionDialog::new_with_config(
            vec!["claude"],
            project.display().to_string(),
            Config::default(),
        );
        dialog.docker_available = true;
        dialog.sandbox_enabled = sandbox;
        dialog.sandbox_dirty = true;
        dialog.sandbox_image = Input::new(image.to_string());
        let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
        assert_eq!(data.path, project.display().to_string());
        assert_eq!(data.sandbox, sandbox);
        assert_eq!(data.sandbox_image, want);
    }
}

#[test]
fn the_worktree_row_toggles_and_its_overlay_carries_name_and_branch() {
    // Toggling the row alone submits a worktree with no name.
    let mut dialog = single_tool_dialog();
    focus(&mut dialog, |f| f.worktree);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.worktree_enabled);
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.worktree_enabled);
    assert!(data.worktree_branch.is_none());
    assert!(data.extra_repo_paths.is_empty());

    // The overlay's name field becomes the branch override.
    let mut dialog = single_tool_dialog();
    dialog.worktree_enabled = true;
    focus(&mut dialog, |f| f.worktree);
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(dialog.worktree_config_mode);
    assert_eq!(dialog.worktree_config_focused_field, 0);
    type_str(&mut dialog, "feature-name");
    dialog.handle_key(key(KeyCode::Enter));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.worktree_enabled);
    assert_eq!(data.worktree_branch.as_deref(), Some("feature-name"));

    // Its new-branch checkbox is the second row and rides along on submit.
    let mut dialog = single_tool_dialog();
    dialog.worktree_enabled = true;
    dialog.worktree_branch = Input::new("feature-branch".to_string());
    focus(&mut dialog, |f| f.worktree);
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    dialog.handle_key(key(KeyCode::Tab));
    assert_eq!(dialog.worktree_config_focused_field, 1);
    assert!(dialog.create_new_branch);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.create_new_branch);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.create_new_branch);
    dialog.handle_key(key(KeyCode::Char(' ')));
    dialog.handle_key(key(KeyCode::Esc));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(!data.create_new_branch);
    assert!(data.worktree_enabled);
    assert_eq!(data.worktree_branch.as_deref(), Some("feature-branch"));
}

#[test]
fn scratch_sessions_exclude_worktrees_and_skip_the_path_check() {
    let mut dialog = single_tool_dialog();
    dialog.worktree_enabled = true;
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(dialog.scratch);
    assert!(!dialog.worktree_enabled, "scratch clears the worktree row");
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(!dialog.scratch);

    let mut dialog = single_tool_dialog();
    dialog.worktree_enabled = true;
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.scratch);
    assert_eq!(data.path, "", "the server provisions the directory");
    assert!(!data.worktree_enabled);
    assert!(data.worktree_branch.is_none());

    // A path that does not exist would normally open the create-dir confirm.
    let mut dialog = single_tool_dialog();
    dialog.path = Input::new("/does/not/exist/scratch-test".to_string());
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Enter)),
        DialogResult::Submit(_)
    ));
    assert!(dialog.confirm_create_dir.is_none());

    // Re-enabling the worktree row while scratch is on has to explain itself
    // rather than submit a payload the server rejects. Keyboard and mouse
    // must agree.
    let mut by_key = single_tool_dialog();
    by_key.handle_key(ctrl_key(KeyCode::Char('t')));
    focus(&mut by_key, |f| f.worktree);
    by_key.handle_key(key(KeyCode::Char(' ')));

    let mut by_click = single_tool_dialog();
    by_click.handle_key(ctrl_key(KeyCode::Char('t')));
    by_click.more_options = true;
    let worktree = by_click.field_indices().worktree;
    by_click
        .focusable_rects
        .push((worktree, ratatui::layout::Rect::new(0, 7, 30, 1)));
    by_click.error_message = None;
    by_click.handle_click(10, 7);

    for dialog in [by_key, by_click] {
        assert!(!dialog.worktree_enabled);
        assert!(dialog.error_message.is_some());
    }
}

#[test]
fn a_missing_directory_is_confirmed_before_the_session_is_created() {
    let nonexistent = || {
        NewSessionDialog::new_with_tools(vec!["claude"], "/__aoe_nonexistent__/project".to_string())
    };

    let mut dialog = nonexistent();
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Enter)),
        DialogResult::Continue
    ));
    assert_eq!(dialog.confirm_create_dir, Some(false));

    // An existing path never asks.
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut dialog =
        NewSessionDialog::new_with_tools(vec!["claude"], tmp.path().to_string_lossy().to_string());
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Enter)),
        DialogResult::Submit(_)
    ));
    assert!(dialog.confirm_create_dir.is_none());

    // h / l / Tab move between Yes and No.
    for (start, code, want) in [
        (Some(false), KeyCode::Char('h'), Some(true)),
        (Some(true), KeyCode::Char('l'), Some(false)),
        (Some(false), KeyCode::Tab, Some(true)),
        (Some(true), KeyCode::Tab, Some(false)),
    ] {
        let mut dialog = nonexistent();
        dialog.confirm_create_dir = start;
        dialog.handle_key(key(code));
        assert_eq!(dialog.confirm_create_dir, want);
    }

    // Esc, `n` and Enter-on-No all back out to the path field.
    for (start, code) in [
        (Some(false), KeyCode::Esc),
        (Some(true), KeyCode::Char('n')),
        (Some(false), KeyCode::Enter),
    ] {
        let mut dialog = nonexistent();
        dialog.confirm_create_dir = start;
        assert!(matches!(
            dialog.handle_key(key(code)),
            DialogResult::Continue
        ));
        assert!(dialog.confirm_create_dir.is_none());
        assert_eq!(dialog.focused_field, dialog.path_field());
    }

    // `y` and Enter-on-Yes both create the directory and submit.
    let tmp = tempfile::tempdir().expect("temp dir");
    for (dir, start, code) in [
        ("new_project", Some(false), KeyCode::Char('y')),
        ("another_dir", Some(true), KeyCode::Enter),
    ] {
        let path = tmp.path().join(dir);
        let mut dialog =
            NewSessionDialog::new_with_tools(vec!["claude"], path.to_string_lossy().to_string());
        dialog.confirm_create_dir = start;
        assert!(matches!(
            dialog.handle_key(key(code)),
            DialogResult::Submit(_)
        ));
        assert!(path.exists());
    }

    // A create that cannot succeed surfaces inline instead of submitting.
    let mut dialog = NewSessionDialog::new_with_tools(
        vec!["claude"],
        "/proc/aoe_test_cannot_create".to_string(),
    );
    dialog.confirm_create_dir = Some(true);
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Char('y'))),
        DialogResult::Continue
    ));
    assert!(dialog.error_message.is_some());
    assert!(dialog.confirm_create_dir.is_none());
}

fn dialog_on_profile(cached: &[&str], profile: &str, profiles: &[&str]) -> NewSessionDialog {
    NewSessionDialog::new(
        AvailableTools::with_tools(cached),
        Vec::new(),
        profile,
        profiles.iter().map(|p| p.to_string()).collect(),
    )
}

#[test]
#[serial_test::serial]
fn switching_profile_gives_the_same_sandbox_and_worktree_as_opening_on_it() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    crate::session::test_support::install_host_only_agent_plugin();
    declare_profile_agents("alpha", &[], None);
    for (profile, custom_agents) in [
        (
            "custom",
            "[session.custom_agents]\nhostplug = \"my-hostplug\"\n",
        ),
        ("plugin", ""),
    ] {
        std::fs::write(
            crate::session::get_profile_dir(profile)
                .expect("profile dir")
                .join("config.toml"),
            format!(
                "[sandbox]\nenabled_by_default = true\n[worktree]\nenabled = true\n\
                 [session]\ndefault_tool = \"hostplug\"\n{custom_agents}"
            ),
        )
        .expect("profile config");
    }

    for (cached, profile, enabled) in [
        (&["claude"][..], "custom", true),
        (&["claude", "hostplug"][..], "plugin", false),
    ] {
        let opened = dialog_on_profile(cached, profile, &["alpha", profile]);
        assert_eq!(opened.selected_tool(), "hostplug");
        assert_eq!(opened.worktree_enabled, enabled, "opened on {profile}");
        assert_eq!(
            opened.sandbox_enabled,
            enabled && opened.docker_available,
            "opened on {profile}"
        );

        let mut switched = dialog_on_profile(cached, "alpha", &["alpha", profile]);
        switched.docker_available = true;
        focus(&mut switched, |f| f.profile);
        switched.handle_key(key(KeyCode::Right));
        assert_eq!(switched.selected_tool(), "hostplug");
        assert_eq!(switched.worktree_enabled, enabled, "switched to {profile}");
        assert_eq!(switched.sandbox_enabled, enabled, "switched to {profile}");
    }
}

#[test]
#[serial_test::serial]
fn a_profile_with_no_agent_opens_renders_and_refuses_create() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    declare_profile_agents("staffed", &["staffed-agent"], None);
    declare_profile_agents("bare", &[], None);
    let repo = tempfile::tempdir().expect("temp repo");
    let repo_path = repo.path().to_string_lossy().to_string();

    for (opens_on, cycles) in [("bare", 0), ("staffed", 1)] {
        let mut dialog = dialog_on_profile(&[], opens_on, &["staffed", "bare"]);
        focus(&mut dialog, |f| f.profile);
        for _ in 0..cycles {
            dialog.handle_key(key(KeyCode::Right));
        }
        assert_eq!(dialog.selected_profile(), "bare");
        dialog.set_path(repo_path.clone());
        assert!(screen_of(&mut dialog, 100, 40).contains("Agent: (none)"));

        dialog.more_options = false;
        dialog.focused_field = dialog.path_field();
        let result = dialog.handle_key(key(KeyCode::Enter));
        assert!(matches!(result, DialogResult::Continue));
        assert_eq!(
            dialog.error_message.as_deref(),
            Some("No agent is available in profile \"bare\".")
        );
        assert_eq!(focused_row(&dialog), "profile");
        assert!(!dialog.more_options);

        dialog.handle_key(key(KeyCode::Left));
        assert_eq!(dialog.selected_tool(), "staffed-agent");
        assert_eq!(dialog.error_message, None);
    }
}

#[test]
#[serial_test::serial]
fn changing_profile_closes_the_create_directory_prompt() {
    let home = crate::session::test_support::isolate_app_dir();
    declare_profile_agents("staffed", &["staffed-agent"], None);
    declare_profile_agents("bare", &[], None);
    let missing = home.path().join("missing-project");

    let mut dialog = dialog_on_profile(&[], "staffed", &["staffed", "bare"]);
    dialog.set_path(missing.to_string_lossy().to_string());
    dialog.more_options = true;
    dialog.handle_key(key(KeyCode::Enter));
    assert!(dialog.confirm_create_dir.is_some());

    let profile = dialog.field_indices().profile;
    dialog.focusable_rects = vec![(profile, ratatui::layout::Rect::new(0, 7, 30, 1))];
    dialog.handle_click(10, 7);
    assert_eq!(dialog.selected_profile(), "bare");

    let result = dialog.handle_key(key(KeyCode::Char('y')));
    assert!(matches!(result, DialogResult::Continue));
    assert!(!missing.exists());
}

/// Write a global config with `sandbox.environment` under an isolated home,
/// plus an `aoe` profile that overrides it.
fn config_with_sandbox_env(profile_env: Option<&str>) -> std::path::PathBuf {
    let app_dir = crate::session::get_app_dir().expect("app dir");
    let profiles_dir = app_dir.join("profiles");
    fs::create_dir_all(profiles_dir.join("default")).expect("default profile");
    fs::write(
        app_dir.join("config.toml"),
        "default_profile = \"default\"\n\n[sandbox]\nenabled_by_default = true\nenvironment = [\"THING=$OLD_THING\"]\n",
    )
    .expect("global config");
    if let Some(env) = profile_env {
        fs::create_dir_all(profiles_dir.join("aoe")).expect("aoe profile");
        fs::write(
            profiles_dir.join("aoe").join("config.toml"),
            format!("[sandbox]\nenvironment = [\"{env}\"]\n"),
        )
        .expect("profile config");
    }
    app_dir
}

/// A repo whose own config tries to set `sandbox.environment`.
fn repo_with_sandbox_env() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("repo dir");
    fs::create_dir_all(repo.path().join(".agent-of-empires")).expect("repo config dir");
    fs::write(
        repo.path().join(".agent-of-empires/config.toml"),
        "[sandbox]\nenvironment = [\"THING=$REPO_THING\"]\n",
    )
    .expect("repo config");
    repo
}

#[test]
#[serial_test::serial]
fn inherited_sandbox_env_is_shown_but_never_submitted_as_a_session_override() {
    // `isolate_home` holds the shared env lock and restores HOME/XDG on Drop,
    // so nothing leaks into sibling tests.
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let _extra_env =
        crate::session::test_support::EnvGuard::set(&[("OLD_THING", "1"), ("NEW_THING", "2")]);
    config_with_sandbox_env(Some("THING=$NEW_THING"));

    // Switching profile picks up that profile's env.
    let mut dialog = single_tool_dialog();
    dialog.available_profiles = vec!["default".to_string(), "aoe".to_string()];
    dialog.profile_descriptions = vec![None, None];
    dialog.docker_available = true;
    dialog.reload_config_defaults();
    assert_eq!(dialog.extra_env, vec!["THING=$OLD_THING".to_string()]);
    focus(&mut dialog, |f| f.profile);
    dialog.handle_key(key(KeyCode::Right));
    assert_eq!(dialog.selected_profile(), "aoe");
    assert!(dialog.sandbox_enabled);
    assert_eq!(dialog.extra_env, vec!["THING=$NEW_THING".to_string()]);
    assert!(!dialog.extra_env_overridden);
    let data = submitted(dialog.build_submit_result());
    assert_eq!(data.profile, "aoe");
    assert!(data.extra_env.is_empty());

    // A repo cannot set `sandbox.environment`, whether the path arrives
    // through `set_path` or is typed and then read by the sandbox overlay.
    let repo = repo_with_sandbox_env();
    type Arrive = fn(&mut NewSessionDialog, &std::path::Path);
    let arrivals: &[Arrive] = &[
        |d, path| d.set_path(path.to_string_lossy().to_string()),
        |d, path| {
            d.path = Input::new(path.to_string_lossy().to_string());
            focus(d, |f| f.sandbox);
            assert!(matches!(
                d.handle_key(ctrl_key(KeyCode::Char('p'))),
                DialogResult::Continue
            ));
            assert!(d.sandbox_config_mode);
        },
    ];
    for arrive in arrivals {
        let mut dialog = single_tool_dialog();
        dialog.docker_available = true;
        dialog.reload_config_defaults();
        assert_eq!(dialog.extra_env, vec!["THING=$OLD_THING".to_string()]);
        arrive(&mut dialog, repo.path());
        assert_eq!(dialog.extra_env, vec!["THING=$OLD_THING".to_string()]);
        assert!(!dialog.extra_env_overridden);
        assert!(submitted(dialog.build_submit_result()).extra_env.is_empty());
    }
}

#[test]
fn editing_the_env_list_does_submit_a_session_override() {
    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.sandbox_enabled = true;
    dialog.extra_env = vec!["THING=$NEW_THING".to_string()];
    dialog.env_list_expanded = true;
    dialog.sandbox_config_mode = true;
    dialog.sandbox_focused_field = 1;

    dialog.handle_env_list_key(key(KeyCode::Char('a')));
    for ch in "EXTRA=1".chars() {
        dialog.handle_env_list_key(key(KeyCode::Char(ch)));
    }
    dialog.handle_env_list_key(key(KeyCode::Enter));

    assert!(dialog.extra_env_overridden);
    assert_eq!(
        submitted(dialog.build_submit_result()).extra_env,
        vec!["THING=$NEW_THING".to_string(), "EXTRA=1".to_string()]
    );
}

#[test]
fn hook_env_is_submitted_only_with_sandbox_and_stays_out_of_container_env() {
    for (sandbox, expected) in [(true, vec!["TOKEN=abc".to_string()]), (false, Vec::new())] {
        let mut dialog = single_tool_dialog();
        dialog.docker_available = true;
        dialog.sandbox_enabled = sandbox;
        dialog.sandbox_config_mode = true;
        dialog.sandbox_focused_field = SANDBOX_HOOK_ENV_FIELD;
        dialog.hook_env.expanded = true;

        dialog.handle_hook_env_list_key(key(KeyCode::Char('a')));
        for ch in "TOKEN=abc".chars() {
            dialog.handle_hook_env_list_key(key(KeyCode::Char(ch)));
        }
        dialog.handle_hook_env_list_key(key(KeyCode::Enter));

        let data = submitted(dialog.build_submit_result());
        assert_eq!(data.hook_env, expected);
        assert!(data.extra_env.is_empty());
    }
}

#[test]
#[serial_test::serial]
fn hook_env_does_not_survive_a_profile_switch() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let mut dialog = single_tool_dialog();
    dialog.available_profiles = vec!["default".to_string(), "other".to_string()];
    dialog.profile_descriptions = vec![None, None];
    dialog.docker_available = true;
    dialog.sandbox_enabled = true;
    dialog.hook_env.entries = vec!["TOKEN=from-default".to_string()];

    focus(&mut dialog, |f| f.profile);
    dialog.handle_key(key(KeyCode::Right));
    assert_eq!(dialog.selected_profile(), "other");

    dialog.sandbox_enabled = true;
    assert!(dialog.hook_env.entries.is_empty());
    assert!(submitted(dialog.build_submit_result()).hook_env.is_empty());
}

#[test]
fn the_structured_row_appears_only_for_an_acp_capable_tool() {
    // Without the row, the one after More options is YOLO.
    let mut dialog = single_tool_dialog();
    assert!(!dialog.structured_capable);
    focus(&mut dialog, |f| f.more + 1);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.yolo_mode);
    assert!(!dialog.structured_enabled);

    // With it, that row is Structured and it rides along on submit.
    let mut dialog = single_tool_dialog();
    dialog.set_structured_capable(true);
    focus(&mut dialog, |f| f.more + 1);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.structured_enabled);
    assert!(!dialog.yolo_mode);
    assert!(submitted(dialog.build_submit_result()).structured);

    // Losing capability (a tool cycle to a non-ACP agent) clears the toggle,
    // so a stale true can never submit.
    let mut dialog = single_tool_dialog();
    dialog.set_structured_capable(true);
    dialog.structured_enabled = true;
    dialog.set_structured_capable(false);
    assert!(!dialog.structured_enabled);
    assert!(!submitted(dialog.build_submit_result()).structured);
}

#[test]
#[serial_test::serial]
fn declared_always_yolo_does_not_overwrite_the_submitted_preference() {
    let home = tempfile::tempdir().unwrap();
    // Declared first so it drops last: the registry reloads after HOME is
    // restored, never while it still points at the temporary fixture.
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let _home = crate::session::test_support::isolate_home(home.path());
    let manifest = r#"
id = "acme.yolo"
name = "Yolo"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "yolo-helper"
command = "yolo-helper"
[agent_integrations.launch.yolo]
kind = "always"
"#;
    let dir = crate::plugin::plugins_dir().unwrap().join("acme.yolo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
    crate::session::update_config(|config| {
        config.plugins.insert(
            "acme.yolo".into(),
            crate::session::PluginConfig {
                grant: Some(crate::session::CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes()),
                    capabilities: Vec::new(),
                    env_policy: None,
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..Default::default()
            },
        );
    })
    .unwrap();
    crate::plugin::reload_registry();
    let mut dialog = NewSessionDialog::new_with_tools(vec!["yolo-helper"], TEST_PATH.to_string());
    dialog.more_options = true;
    dialog.yolo_mode_default = false;
    dialog.reset_yolo();
    assert_eq!(dialog.field_indices().yolo, FieldIndices::ABSENT);
    assert!(!submitted(dialog.build_submit_result()).yolo_mode);
}

#[test]
#[serial_test::serial]
fn moving_between_repos_that_map_the_agent_differently_refreshes_its_lock_and_view() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let repo_mapping = |base: &str| {
        let repo = tempfile::tempdir().expect("repo dir");
        fs::create_dir_all(repo.path().join(".agent-of-empires")).expect("repo config dir");
        fs::write(
            repo.path().join(".agent-of-empires/config.toml"),
            format!("[session]\nagent_detect_as = {{ wrap = \"{base}\" }}\n"),
        )
        .expect("repo config");
        repo
    };
    let (pi, claude) = (repo_mapping("pi"), repo_mapping("claude"));
    type Arrive = fn(&mut NewSessionDialog, String);
    let arrivals: &[(&str, Arrive)] = &[
        ("typed", |d, path| {
            d.focused_field = d.path_field();
            d.path = Input::new(String::new());
            type_str(d, &path);
            d.handle_key(key(KeyCode::Tab));
        }),
        ("picked", |d, path| {
            d.focused_field = d.path_field();
            d.path = Input::new(path);
            d.handle_key(ctrl_key(KeyCode::Char('p')));
            d.handle_key(key(KeyCode::Enter));
            assert!(!d.dir_picker.is_active());
        }),
        ("clicked away", |d, path| {
            d.focused_field = d.path_field();
            d.path = Input::new(path);
            let worktree = d.field_indices().worktree;
            d.focusable_rects
                .push((worktree, ratatui::layout::Rect::new(0, 9, 30, 1)));
            d.handle_click(10, 9);
            assert!(d.worktree_enabled, "the click must toggle the row it hit");
        }),
        ("sandbox env edited", |d, path| {
            d.extra_env_overridden = true;
            d.set_path(path);
        }),
        ("back-tabbed", |d, path| {
            d.focused_field = d.path_field();
            d.path = Input::new(path);
            d.handle_key(key(KeyCode::BackTab));
            assert_eq!(
                d.focused_field,
                d.field_indices().group,
                "BackTab wraps to Group"
            );
        }),
        ("scratch", |d, _| {
            d.focused_field = d.field_indices().worktree;
            d.handle_key(ctrl_key(KeyCode::Char('t')));
            assert_eq!(
                d.focused_field,
                d.field_indices().worktree,
                "focus stays on Worktree"
            );
        }),
    ];
    let locked = |d: &NewSessionDialog| d.field_indices().yolo == FieldIndices::ABSENT;
    // Leaving the `pi` lock must drop the forced Yolo, not submit it.
    for (from, to, to_locked) in [(&pi, &claude, false), (&claude, &pi, true)] {
        for (name, arrive) in arrivals {
            let mut dialog = NewSessionDialog::new_with_tools(vec!["wrap"], TEST_PATH.to_string());
            dialog.more_options = true;
            dialog.set_path(from.path().to_string_lossy().to_string());
            assert!(dialog.structured_capable, "{name}");
            assert_eq!(locked(&dialog), !to_locked, "{name}");
            arrive(&mut dialog, to.path().to_string_lossy().to_string());
            // Scratch has no repo, so `wrap` is an unknown agent again.
            let (lock, capable) = if *name == "scratch" {
                (false, false)
            } else {
                (to_locked, true)
            };
            assert_eq!(
                dialog.structured_capable, capable,
                "{name} to_locked={to_locked}"
            );
            assert_eq!(locked(&dialog), lock, "{name} to_locked={to_locked}");
            assert_eq!(
                submitted(dialog.build_submit_result()).yolo_mode,
                lock,
                "{name} to_locked={to_locked}"
            );
        }
    }

    // A clicked row the move hides activates nothing in its place.
    let mut dialog = NewSessionDialog::new_with_tools(vec!["wrap"], TEST_PATH.to_string());
    dialog.more_options = true;
    dialog.set_path(claude.path().to_string_lossy().to_string());
    dialog.focused_field = dialog.path_field();
    dialog.path = Input::new(pi.path().to_string_lossy().to_string());
    let (yolo, worktree) = (dialog.field_indices().yolo, dialog.worktree_enabled);
    dialog
        .focusable_rects
        .push((yolo, ratatui::layout::Rect::new(0, 9, 30, 1)));
    dialog.handle_click(10, 9);
    assert!(locked(&dialog));
    assert_eq!(dialog.focused_field, dialog.path_field());
    assert_eq!(dialog.worktree_enabled, worktree);
}

#[test]
fn the_create_directory_prompt_choices_are_clickable() {
    // Each answer acts like its key: `[y]es` creates and submits, `[N]o`
    // backs out to the path field.
    for (choice, creates) in [("[y]es", true), ("[N]o", false)] {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = tmp.path().join("new/project");
        let mut dialog =
            NewSessionDialog::new_with_tools(vec!["claude"], path.to_string_lossy().to_string());
        dialog.focused_field = dialog.field_indices().path;
        dialog.confirm_create_dir = Some(false);
        let (col, row) = find(&draw(&mut dialog), choice);
        let result = dialog.handle_click(col, row);
        assert_eq!(
            matches!(result, Some(DialogResult::Submit(_))),
            creates,
            "{choice}"
        );
        assert_eq!(path.exists(), creates, "{choice}");
        assert!(dialog.confirm_create_dir.is_none());
        if !creates {
            assert_eq!(dialog.focused_field, dialog.path_field());
        }
    }
}

/// Each Agent can carry its own default view, so another Agent's view is not its own.
#[test]
#[serial_test::serial]
fn switching_agent_reseeds_the_view_from_that_agents_default() {
    use crate::session::config::StructuredView;
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    crate::session::config::update_config(|config| {
        config.acp.structured_view = StructuredView::Terminal;
        config.acp.structured_view_agents = vec!["codex".to_string()];
    })
    .expect("config");

    let mut dialog = NewSessionDialog::new_with_config(
        vec!["claude", "codex"],
        TEST_PATH.to_string(),
        Config::default(),
    );
    dialog.set_structured_capable(true);
    dialog.apply_structured_default();
    assert!(!dialog.structured_value(), "claude keeps terminal view");

    dialog.set_tool("codex");
    dialog.set_structured_capable(true);
    assert!(dialog.structured_value(), "codex opens structured view");

    // A hand-set view outlives the switch, so the Agent's default cannot override it.
    dialog.set_structured(false);
    dialog.set_tool("claude");
    dialog.set_tool("codex");
    dialog.set_structured_capable(true);
    assert!(!dialog.structured_value(), "the user's choice survives");
}

/// The bundled adapter is only an ACP agent, so its tool cannot run as a
/// terminal command. Submitting it with Structured off would launch `aoe-agent`
/// as a terminal tool, so the view cannot be turned off.
#[test]
fn the_bundled_agent_cannot_leave_the_structured_view() {
    let bundle = crate::acp::quickstart::BUNDLED_AGENT;
    let mut dialog = NewSessionDialog::new_with_tools(vec![bundle], TEST_PATH.to_string());
    dialog.set_structured_capable(true);
    dialog.apply_structured_default();
    assert!(
        dialog.structured_value(),
        "the bundled agent starts structured"
    );

    dialog.set_structured(false);
    assert!(
        dialog.structured_value(),
        "aoe-agent has no terminal command, so the view cannot be turned off"
    );

    // A native tool keeps the toggle.
    let mut native = single_tool_dialog();
    native.set_structured_capable(true);
    native.apply_structured_default();
    native.set_structured(false);
    assert!(!native.structured_value());
}

/// Init a repo with one commit so it has a branch to list.
fn branch_picker_repo_in(parent: &std::path::Path) -> std::path::PathBuf {
    let dir = parent.join("repo");
    fs::create_dir_all(&dir).expect("create repo dir");
    let repo = git2::Repository::init(&dir).expect("git init");
    let sig = git2::Signature::now("Test", "test@example.com").unwrap();
    fs::write(dir.join("README.md"), "hi\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("README.md")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
    drop(tree);
    dir
}

fn worktree_config_dialog(path: String) -> NewSessionDialog {
    let mut dialog = NewSessionDialog::new_with_tools(vec!["claude"], path);
    dialog.worktree_enabled = true;
    focus(&mut dialog, |f| f.worktree);
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(dialog.worktree_config_mode);
    dialog
}

/// Rows joined into one whitespace-normalized string, so an assertion does not
/// have to know where `Wrap` broke the line.
fn screen_text(buffer: &ratatui::buffer::Buffer) -> String {
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|row| {
            (0..buffer.area.width)
                .map(|col| buffer[(col, row)].symbol())
                .collect()
        })
        .collect();
    rows.join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
#[serial_test::serial]
fn branch_picker_opens_for_reachable_repo_paths() {
    // Ctrl+P must reach the picker from every field whose hint row advertises
    // it, and for a `~` path, which the submit path expands too.
    // `isolate_home` holds the shared env lock and restores HOME/XDG on Drop.
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let repo = branch_picker_repo_in(temp_home.path());
    let absolute = repo.to_string_lossy().to_string();

    let cases = [
        (absolute.clone(), 0),
        (absolute.clone(), 1),
        (absolute, WT_BASE_BRANCH_FIELD),
        ("~/repo".to_string(), 0),
    ];
    for (path, field) in cases {
        let mut dialog = worktree_config_dialog(path.clone());
        dialog.worktree_config_focused_field = field;
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(
            dialog.branch_picker.is_active(),
            "{path} field {field} should open the picker, got {:?}",
            dialog.error_message
        );
        assert!(dialog.error_message.is_none());
    }
}

#[test]
fn branch_picker_surfaces_failures_and_clears_them() {
    // A path the picker cannot use has to say so, and the error has to be
    // drawn: the overlay used to render its hints unconditionally, leaving a
    // set `error_message` invisible.
    use ratatui::{backend::TestBackend, Terminal};

    let not_a_repo = tempfile::tempdir().expect("failed to create temp dir");
    let cases = [
        (
            not_a_repo.path().to_string_lossy().to_string(),
            "Cannot list branches",
        ),
        (String::new(), "Set the project path"),
    ];

    for (path, expected) in cases {
        let mut dialog = worktree_config_dialog(path.clone());
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(!dialog.branch_picker.is_active(), "path {path:?}");
        let error = dialog
            .error_message
            .clone()
            .unwrap_or_else(|| panic!("expected an inline error for {path:?}"));
        assert!(error.contains(expected), "unexpected error: {error}");

        let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("terminal");
        let theme = crate::tui::styles::Theme::default();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme))
            .expect("render");
        let screen = screen_text(terminal.backend().buffer());
        assert!(
            screen.contains(&format!("✗ Error: {expected}")),
            "error not rendered for {path:?}: {screen}"
        );
        assert!(
            !screen.contains("Ctrl+P branches"),
            "the error must replace the hints, not hide behind them: {screen}"
        );

        // Leaving the overlay must not strand the error in the main dialog.
        dialog.handle_key(key(KeyCode::Esc));
        assert!(!dialog.worktree_config_mode);
        assert!(dialog.error_message.is_none());
    }
}

#[test]
#[serial_test::serial]
fn test_project_sandbox_override_seeds_and_keeps_direct_toggle() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());

    let repo = tempfile::tempdir().expect("temp repo");
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        ),
        false,
    )
    .expect("register project");
    crate::session::projects::update_overrides(
        "default",
        crate::session::ProjectScope::Global,
        "demo",
        |ov| ov.sandbox_enabled = Some(true),
    )
    .expect("set override");

    // Global sandbox.enabled_by_default is false; the project's override wins.
    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    dialog.available_profiles = vec!["default".to_string()];
    dialog.profile_descriptions = vec![None];
    dialog.profile_index = 0;
    dialog.reload_config_defaults();
    assert!(dialog.sandbox_enabled);

    // A typed path applies the override once focus leaves the field.
    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    dialog.handle_key(key(KeyCode::Tab));
    assert!(dialog.sandbox_enabled);

    // Without docker the override cannot turn the sandbox on.
    let mut dialog = single_tool_dialog();
    dialog.docker_available = false;
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    dialog.handle_key(key(KeyCode::Tab));
    assert!(!dialog.sandbox_enabled);

    // A direct toggle survives later path changes.
    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    dialog.handle_key(key(KeyCode::Tab));
    focus(&mut dialog, |f| f.sandbox);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.sandbox_enabled);
    dialog.focused_field = dialog.field_indices().path;
    dialog.handle_key(key(KeyCode::Tab));
    assert!(!dialog.sandbox_enabled);
}

#[test]
#[serial_test::serial]
fn test_scratch_ignores_the_retained_projects_sandbox_override() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    fs::create_dir_all(app_dir.join("profiles").join("default")).expect("default profile");
    fs::write(
        app_dir.join("config.toml"),
        "default_profile = \"default\"\n\n[sandbox]\nenabled_by_default = true\n",
    )
    .expect("global config");

    let repo = tempfile::tempdir().expect("temp repo");
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            sandbox_enabled: Some(false),
            ..Default::default()
        }),
        false,
    )
    .expect("register project");

    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    dialog.available_profiles = vec!["default".to_string()];
    dialog.profile_descriptions = vec![None];
    dialog.profile_index = 0;
    dialog.reload_config_defaults();
    assert!(
        !dialog.sandbox_enabled,
        "the project's off override wins over the on default"
    );

    // Scratch belongs to no project: the profile default applies on entry and after a profile switch.
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(
        dialog.sandbox_enabled,
        "profile default on entering scratch"
    );
    dialog.reload_config_defaults();
    assert!(dialog.sandbox_enabled, "profile switch while scratch");

    // Leaving scratch brings the project's override back.
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(
        !dialog.sandbox_enabled,
        "project override after leaving scratch"
    );

    // A direct choice owns the toggle across the move to scratch.
    dialog.sandbox_dirty = true;
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(!dialog.sandbox_enabled, "manual choice survives scratch");
}

/// Registers a repo whose project asks for the sandbox, with the global default off, and returns the
/// repo plus the registry file's valid content so a test can break and repair it.
fn sandbox_project_with_broken_registry_helper() -> (tempfile::TempDir, std::path::PathBuf, String)
{
    let repo = tempfile::tempdir().expect("temp repo");
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            sandbox_enabled: Some(true),
            ..Default::default()
        }),
        false,
    )
    .expect("register project");
    let registry = crate::session::get_app_dir()
        .expect("app dir")
        .join("projects.json");
    let valid = fs::read_to_string(&registry).expect("registry content");
    (repo, registry, valid)
}

#[test]
#[serial_test::serial]
fn test_unreadable_registry_keeps_a_held_resolution_for_the_same_path() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let (repo, registry, _valid) = sandbox_project_with_broken_registry_helper();

    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    dialog.available_profiles = vec!["default".to_string()];
    dialog.profile_descriptions = vec![None];
    dialog.profile_index = 0;
    dialog.reload_config_defaults();
    assert!(dialog.sandbox_enabled, "the project's override resolved");

    fs::write(&registry, "{ not json").expect("break registry");
    // Structured is preselected by default, and its adapter check is not under test.
    dialog.structured_enabled = false;
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(
        data.sandbox,
        "a resolution held for this path survives an unreadable registry"
    );
}

#[test]
#[serial_test::serial]
fn test_scratch_round_trip_does_not_count_an_unreadable_registry_as_resolved() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let (repo, registry, valid) = sandbox_project_with_broken_registry_helper();

    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    dialog.available_profiles = vec!["default".to_string()];
    dialog.profile_descriptions = vec![None];
    dialog.profile_index = 0;
    dialog.reload_config_defaults();
    assert!(dialog.sandbox_enabled, "the project's override resolved");

    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert!(!dialog.sandbox_enabled, "scratch takes the profile default");

    // Back to the project while its registry is unreadable: the scratch default must not stand in
    // for the project's override.
    fs::write(&registry, "{ not json").expect("break registry");
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    let result = dialog.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(result, DialogResult::Continue),
        "a project whose defaults were replaced by scratch must not submit them"
    );

    fs::write(&registry, valid).expect("repair registry");
    // Structured is preselected by default, and its adapter check is not under test.
    dialog.structured_enabled = false;
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(
        data.sandbox,
        "the repaired registry's override applies on retry"
    );
}

#[test]
#[serial_test::serial]
fn test_unreadable_registry_blocks_submission_until_the_path_resolves() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let (repo, registry, valid) = sandbox_project_with_broken_registry_helper();
    fs::write(&registry, "{ not json").expect("break registry");

    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    let result = dialog.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(result, DialogResult::Continue),
        "an unresolved project must not submit a guessed sandbox default"
    );
    assert!(dialog
        .error_message
        .as_deref()
        .is_some_and(|m| m.contains("Could not load this project's settings")));

    // A missing registry file is genuinely empty, and a repaired one resolves the override.
    fs::write(&registry, valid).expect("repair registry");
    // Structured is preselected by default, and its adapter check is not under test.
    dialog.structured_enabled = false;
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(
        data.sandbox,
        "the repaired registry's override applies on retry"
    );
}

#[test]
#[serial_test::serial]
fn test_typed_tilde_path_finds_the_registered_projects_overrides() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());

    let repo = temp_home.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            worktree_enabled: Some(true),
            sandbox_enabled: Some(true),
            ..Default::default()
        }),
        false,
    )
    .expect("register project");

    let mut dialog = single_tool_dialog();
    dialog.docker_available = true;
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, "~/repo");
    dialog.handle_key(key(KeyCode::Tab));

    assert!(dialog.sandbox_enabled, "sandbox override via ~ path");
    assert!(dialog.worktree_enabled, "worktree override via ~ path");
}

#[test]
fn terminal_fork_hides_structured_despite_structured_default() {
    let mut dialog = single_tool_dialog();
    dialog.structured_default = true;
    dialog.set_structured_capable(true);
    dialog.apply_structured_default();
    assert!(dialog.structured_enabled);
    dialog.set_fork_from(crate::session::ForkSeed::Terminal {
        parent: Box::new(crate::session::ConversationBinding {
            session_id: "parent".into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/store".into()],
                configuration: Vec::new(),
                cwd: TEST_PATH.into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        }),
        child_session_id: "child".into(),
        unattributed_parent_agent: None,
    });
    assert!(!dialog.structured_capable);
    assert!(!dialog.structured_enabled);
}

/// A structured fork's child must run the ACP `session/fork` handshake, so the
/// dialog opens it structured under a terminal default and keeps it there.
#[test]
fn structured_fork_stays_structured_despite_terminal_default() {
    let mut dialog = single_tool_dialog();
    dialog.structured_default = false;
    dialog.set_structured_capable(true);
    dialog.apply_structured_default();
    assert!(!dialog.structured_enabled);
    dialog.set_fork_from(crate::session::ForkSeed::Structured {
        parent_acp_session_id: "acp-parent".into(),
    });
    assert!(dialog.structured_enabled);
    dialog.set_structured(false);
    assert!(dialog.structured_enabled, "the toggle cannot turn it off");
    let data = submitted(dialog.build_submit_result());
    assert!(data.structured);
    assert!(matches!(
        data.fork_seed,
        Some(crate::session::ForkSeed::Structured { .. })
    ));
}

/// A structured fork whose agent cannot run structured here is refused, not sent
/// as a terminal session carrying an ACP parent id.
#[test]
fn structured_fork_without_a_structured_capable_agent_is_refused() {
    let mut dialog = single_tool_dialog();
    dialog.set_structured_capable(false);
    dialog.set_fork_from(crate::session::ForkSeed::Structured {
        parent_acp_session_id: "acp-parent".into(),
    });
    assert!(!dialog.validate_structured());
    assert!(dialog
        .error_message
        .as_deref()
        .is_some_and(|m| m.contains("structured view")));
}

#[test]
fn only_a_title_the_user_typed_is_marked_typed() {
    let mut dialog = single_tool_dialog();
    assert!(!submitted(dialog.build_submit_result()).title_typed);

    focus(&mut dialog, |f| f.title);
    type_str(&mut dialog, "night shift");
    let data = submitted(dialog.build_submit_result());
    assert_eq!(data.title, "night shift");
    assert!(data.title_typed);

    let mut fork = single_tool_dialog();
    fork.set_title("plan (fork)".to_string());
    assert!(
        !submitted(fork.build_submit_result()).title_typed,
        "a suggested title left as it is"
    );
    focus(&mut fork, |f| f.title);
    type_str(&mut fork, " b");
    let data = submitted(fork.build_submit_result());
    assert_eq!(data.title, "plan (fork) b");
    assert!(data.title_typed, "an edited suggestion is typed");
}

/// A session on `tool`, sandboxed and in yolo as asked.
fn source_session(tool: &str, sandboxed: bool, yolo: bool) -> Instance {
    let mut inst = Instance::new("source", TEST_PATH);
    inst.tool = tool.to_string();
    inst.yolo_mode = yolo;
    if sandboxed {
        inst.sandbox_info = Some(SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "ubuntu:latest".to_string(),
            container_name: "source".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
    }
    inst
}

/// "New from selection" on a session carries its agent and sandbox into the form. Yolo
/// follows the configured default whatever the source ran with.
#[test]
#[serial_test::serial]
fn a_selected_session_carries_its_agent_and_modes() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let mut dialog = multi_tool_dialog();
    dialog.docker_available = true;
    assert_eq!(dialog.selected_tool(), "claude");
    assert!(!dialog.sandbox_enabled);

    dialog.inherit_session(&source_session("opencode", true, true));
    assert_eq!(dialog.selected_tool(), "opencode");
    assert!(dialog.sandbox_enabled);
    assert!(!dialog.yolo_mode, "a yolo source does not turn yolo on");

    // An unsandboxed source never switches a profile's sandbox off: with yolo on by
    // default that would launch an unsandboxed yolo agent on the host.
    let mut dialog = multi_tool_dialog();
    dialog.docker_available = true;
    dialog.sandbox_enabled = true;
    dialog.yolo_mode_default = true;
    dialog.inherit_session(&source_session("opencode", false, false));
    assert_eq!(dialog.selected_tool(), "opencode");
    assert!(dialog.sandbox_enabled, "the sandbox default stays on");
    assert!(
        dialog.yolo_mode,
        "nor does a cautious source turn the yolo default off"
    );
}

/// Each mode lands only as the form would let the user pick it.
#[test]
#[serial_test::serial]
fn inherited_modes_stop_where_the_form_does() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let _home = crate::session::test_support::isolate_home(temp_home.path());

    let mut dialog = multi_tool_dialog();
    dialog.set_structured_capable(true);
    dialog.inherit_modes(true, false);
    assert!(dialog.structured_enabled);
    assert_eq!(dialog.structured_choice, Some(true));
    dialog.set_structured_capable(false);
    dialog.inherit_modes(true, false);
    assert!(
        !dialog.structured_enabled,
        "no structured view for this agent"
    );

    let mut dialog =
        NewSessionDialog::new_with_tools(vec!["claude", "hostplug"], TEST_PATH.to_string());
    dialog.docker_available = true;
    crate::session::test_support::install_host_only_agent_plugin();
    dialog.inherit_session(&source_session("hostplug", true, false));
    assert_eq!(dialog.selected_tool(), "hostplug");
    assert!(
        !dialog.sandbox_enabled,
        "a host-only agent is never sandboxed"
    );

    let mut dialog = multi_tool_dialog();
    dialog.docker_available = false;
    dialog.inherit_session(&source_session("opencode", true, false));
    assert_eq!(dialog.selected_tool(), "opencode");
    assert!(
        !dialog.sandbox_enabled,
        "no container runtime to sandbox in"
    );
}

#[test]
fn workspace_toggle_follows_config_and_is_forced_by_extra_repos() {
    for default in [false, true] {
        let mut config = Config::default();
        config.worktree.enabled = true;
        config.worktree.workspace_by_default = default;
        let dialog = NewSessionDialog::new_with_config(vec!["claude"], TEST_PATH.into(), config);
        assert_eq!(dialog.workspace, default);
    }

    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    for _ in 0..WT_WORKSPACE_FIELD {
        dialog.handle_key(key(KeyCode::Tab));
    }
    assert_eq!(dialog.worktree_config_focused_field, WT_WORKSPACE_FIELD);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(screen_text(&draw(&mut dialog)).contains("Workspace: [x]"));
    dialog.handle_key(key(KeyCode::Esc));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.workspace);
    assert!(data.extra_repo_paths.is_empty());

    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    let (col, row) = find(&draw(&mut dialog), "Workspace:");
    dialog.handle_click(col, row);
    assert!(dialog.workspace);
    dialog.handle_click(col, row);
    assert!(!dialog.workspace);

    // Extra repos need a workspace, so the toggle reads on and ignores input.
    dialog.workspace_repos = vec!["/repo/one".into()];
    dialog.worktree_config_focused_field = WT_WORKSPACE_FIELD;
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.workspace);
    assert!(screen_text(&draw(&mut dialog)).contains("required by extra repos"));
    dialog.handle_key(key(KeyCode::Esc));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.workspace);

    // Without a worktree there is no workspace to make.
    let mut dialog = single_tool_dialog();
    dialog.workspace = true;
    dialog.title = Input::new("t".to_string());
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(!data.workspace);
}

/// The daemon rejects `~` as a shell metacharacter, so a home-relative path
/// must reach it already expanded, and completion must read the same directory.
#[test]
#[serial_test::serial]
fn tilde_path_completes_and_submits_under_home() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    std::fs::create_dir_all(temp_home.path().join("code/projects")).unwrap();
    for typed in ["~/code", "~//code", "~///code"] {
        let mut dialog = single_tool_dialog();
        dialog.focused_field = dialog.field_indices().path;
        dialog.path = Input::new(format!("{typed}/pro"));
        dialog.recompute_path_ghost();
        assert_eq!(dialog.ghost_text(), Some("jects/"), "{typed}");
        dialog.path = Input::new(typed.to_string());
        assert_eq!(
            submitted(dialog.build_submit_result()).path,
            temp_home.path().join("code").to_string_lossy(),
            "{typed}"
        );
    }
}

/// Opened outside a repo with nothing remembered, a suggestion that names its project lands on
/// Prompt, so Enter launches its preset instead of reseeding the path's defaults.
#[test]
fn a_suggestion_with_a_project_keeps_its_preset_worktree() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let project = tempfile::tempdir().expect("project");
    let mut dialog = single_tool_dialog();
    dialog.path_required = true;
    dialog.set_path(project.path().to_string_lossy().to_string());
    dialog.set_preset(None, true, false, false);
    dialog.set_suggestion("Review PR 4562".to_string(), github_origin());
    assert_eq!(dialog.focused_field, dialog.field_indices().prompt);
    let _ = dialog.handle_key(key(KeyCode::Enter));
    assert!(
        dialog.worktree_enabled,
        "Enter reseeded the preset Worktree"
    );
}

#[test]
fn an_unresolved_project_waits_for_a_path_before_submitting() {
    let mut dialog = single_tool_dialog();
    // The order `pollers.rs` uses: a pasted folder must land in Path, not the Prompt.
    dialog.require_path();
    dialog.set_suggestion("Review PR 4562".to_string(), github_origin());
    assert_eq!(dialog.focused_field, dialog.field_indices().path);
    dialog.handle_paste("/tmp");
    assert_eq!(dialog.path.value(), "/tmp");
    dialog.path = Input::new(String::new());
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(
        screen.contains("(type or paste a folder; Ctrl+P to browse, Ctrl+T for scratch)"),
        "{screen}"
    );
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Enter)),
        DialogResult::Continue
    ));
    assert!(dialog
        .error_message
        .as_deref()
        .is_some_and(|e| e.contains("Pick a project path")));
    assert_eq!(
        dialog.prompt.value(),
        "Review PR 4562",
        "the prompt is kept"
    );

    dialog.set_path(TEST_PATH.to_string());
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert_eq!(data.initial_prompt.as_deref(), Some("Review PR 4562"));
}

#[test]
fn issue_text_row_shows_only_with_source_text_and_is_off_by_default() {
    let mut blank = single_tool_dialog();
    let mut no_text = single_tool_dialog();
    let mut origin = github_origin();
    origin.source_text = None;
    no_text.set_suggestion("Review".to_string(), origin);
    let mut with_text = single_tool_dialog();
    with_text.set_suggestion("Review".to_string(), github_origin());
    for (name, dialog, shown) in [
        ("blank", &mut blank, false),
        ("no source text", &mut no_text, false),
        ("source text", &mut with_text, true),
    ] {
        let screen = screen_of(dialog, 100, 40);
        assert_eq!(screen.contains("Issue text:"), shown, "{name}");
        assert_eq!(
            dialog.field_indices().issue_text != FieldIndices::ABSENT,
            shown
        );
    }
    assert!(screen_of(&mut with_text, 100, 40)
        .contains("Add the GitHub issue to the prompt. Not checked by AoE."));

    let data = submitted(with_text.handle_key(key(KeyCode::Enter)));
    assert_eq!(data.issue_text, None, "off by default");
    assert_eq!(data.initial_prompt.as_deref(), Some("Review"));

    with_text.focused_field = with_text.field_indices().issue_text;
    with_text.handle_key(key(KeyCode::Char(' ')));
    let data = submitted(with_text.handle_key(key(KeyCode::Enter)));
    assert_eq!(
        data.issue_text.as_deref(),
        Some("PR body: please review the \u{1b}[1mRFC\u{1b}[0m")
    );
    assert_eq!(
        data.initial_prompt.as_deref(),
        Some("Review"),
        "prompt stays editable text only"
    );
}

#[test]
#[serial_test::serial]
fn an_opted_out_yolo_survives_the_agent_the_form_picks() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    fs::create_dir_all(app_dir.join("profiles").join("default")).expect("default profile");
    fs::write(
        app_dir.join("config.toml"),
        "default_profile = \"default\"\n\n[session]\ndefault_tool = \"codex\"\n",
    )
    .expect("global config");
    let repo = tempfile::tempdir().expect("temp repo");
    let repo_path = repo.path().to_string_lossy().to_string();
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new("demo", &repo_path, crate::session::ProjectScope::Global)
            .with_overrides(crate::session::ProjectOverrides {
                default_tool: Some("claude".into()),
                ..Default::default()
            }),
        false,
    )
    .expect("register project");
    let plain = tempfile::tempdir().expect("temp plain");
    let plain_path = plain.path().to_string_lossy().to_string();
    let open_in = |dialog: &mut NewSessionDialog, path: &str| {
        dialog.path = Input::default();
        dialog.focused_field = dialog.field_indices().path;
        type_str(dialog, path);
        dialog.handle_key(key(KeyCode::Tab));
    };
    let press_on = |dialog: &mut NewSessionDialog, field: usize| {
        dialog.focused_field = field;
        dialog.handle_key(key(KeyCode::Char(' ')));
    };
    let opt_out = |dialog: &mut NewSessionDialog| {
        assert!(dialog.yolo_mode, "Yolo starts on");
        press_on(dialog, dialog.field_indices().yolo);
        assert!(!dialog.yolo_mode, "opted out");
    };
    // (form, submitted)
    let yolo = |dialog: &NewSessionDialog| {
        (
            dialog.yolo_mode,
            submitted(dialog.build_submit_result()).yolo_mode,
        )
    };
    // The test constructors don't read the config, so set its Yolo default by hand.
    let with_yolo_default = |tools: Vec<&str>, path: String| {
        let mut dialog = NewSessionDialog::new_with_tools(tools, path);
        dialog.more_options = true;
        dialog.yolo_mode_default = true;
        dialog.reset_yolo();
        dialog
    };
    // Codex first, so the project's claude is a switch.
    let tools = vec!["codex", "claude"];

    // The agent a path seeds, or the one it falls back to, keeps the opt-out.
    let mut dialog = with_yolo_default(tools.clone(), String::new());
    opt_out(&mut dialog);
    open_in(&mut dialog, &repo_path);
    assert_eq!(dialog.selected_tool(), "claude");
    assert_eq!(yolo(&dialog), (false, false), "the project's agent");
    open_in(&mut dialog, &plain_path);
    assert_eq!(dialog.selected_tool(), "codex");
    assert_eq!(yolo(&dialog), (false, false), "the profile default");

    // A hand-picked agent starts over from the default.
    dialog.set_tool("claude");
    assert_eq!(yolo(&dialog), (true, true), "a hand-picked agent");

    // Without an opt-out the seeded agent still takes the default.
    let mut dialog = with_yolo_default(tools, String::new());
    open_in(&mut dialog, &repo_path);
    assert_eq!(dialog.selected_tool(), "claude");
    assert_eq!(yolo(&dialog), (true, true), "no opt-out");

    // Leaving the lock restores the opt-out: own-pi is always Yolo in the terminal view only.
    let mut dialog = with_yolo_default(vec!["own-pi"], plain_path);
    dialog
        .agent_detect_as
        .insert("own-pi".to_string(), "pi".to_string());
    dialog
        .agent_acp_cmd
        .insert("own-pi".to_string(), "own-pi-acp".to_string());
    dialog.set_structured_capable(true);
    let structured = |dialog: &mut NewSessionDialog| {
        press_on(dialog, dialog.field_indices().structured);
    };
    structured(&mut dialog);
    assert!(dialog.structured_enabled);
    opt_out(&mut dialog);
    structured(&mut dialog);
    assert_eq!(dialog.field_indices().yolo, FieldIndices::ABSENT, "locked");
    assert_eq!(yolo(&dialog), (true, true), "the lock");
    structured(&mut dialog);
    assert_eq!(yolo(&dialog), (false, false), "the lock lifted");

    // Reselecting the current agent keeps the opt-out through the lock.
    dialog.set_tool("own-pi");
    structured(&mut dialog);
    structured(&mut dialog);
    assert_eq!(yolo(&dialog), (false, false), "a reselected agent");
}

/// The project's own agent wins, then the profile's own `default_tool`, then the one last
/// launched here, then the inherited `default_tool`; an agent that is no longer installed is
/// skipped.
#[test]
fn the_agent_defaults_to_the_project_then_the_profile_then_the_last_launch_then_the_config() {
    // (project's agent, profile's own, last launched, default_tool, preselected)
    let cases = [
        (None, None, None, None, "claude"),
        (None, None, None, Some("codex"), "codex"),
        (None, None, Some("opencode"), Some("codex"), "opencode"),
        (Some("codex"), None, Some("opencode"), None, "codex"),
        (None, None, Some("uninstalled"), Some("codex"), "codex"),
        (
            None,
            Some("codex"),
            Some("opencode"),
            Some("codex"),
            "codex",
        ),
        (Some("opencode"), Some("codex"), None, None, "opencode"),
        (
            None,
            Some("uninstalled"),
            Some("opencode"),
            None,
            "opencode",
        ),
    ];
    for (project, profile, last, configured, want) in cases {
        let mut dialog = NewSessionDialog::new_with_tools(
            vec!["claude", "codex", "opencode"],
            TEST_PATH.to_string(),
        );
        dialog.last_tool = last.map(str::to_string);
        let mut config = Config::default();
        config.session.default_tool = configured.map(str::to_string);
        let index = dialog.default_tool_index(project, profile, &config);
        assert_eq!(
            dialog.available_tools[index], want,
            "{project:?} {profile:?} {last:?} {configured:?}"
        );
    }
}

/// Ctrl+P on Path lists recent projects first; Tab falls through to the directory browser.
#[test]
#[serial_test::serial]
fn ctrl_p_on_path_offers_recent_projects_then_the_browser() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let open = |sessions: &[Instance]| {
        let mut dialog = NewSessionDialog::new_with_tools(vec!["claude"], TEST_PATH.to_string());
        dialog.set_recent_sessions(sessions);
        dialog.focused_field = dialog.path_field();
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        dialog
    };

    let picked = temp_home.path().to_string_lossy().to_string();
    let mut dialog = open(&[Instance::new("s", &picked)]);
    assert!(dialog.recent_picker.is_active());
    dialog.handle_key(key(KeyCode::Enter));
    assert!(!dialog.recent_picker.is_active());
    assert_eq!(dialog.path.value(), picked);

    for by_click in [true, false] {
        let mut dialog = open(&[Instance::new("s", &picked)]);
        if by_click {
            let (col, row) = find(&draw(&mut dialog), "Tab browse");
            dialog.handle_click(col, row);
        } else {
            dialog.handle_key(key(KeyCode::Tab));
        }
        assert!(!dialog.recent_picker.is_active(), "click={by_click}");
        assert!(dialog.dir_picker.is_active(), "click={by_click}");
        // Esc steps back one level at a time: browser, Recent projects, dialog.
        dialog.handle_key(key(KeyCode::Esc));
        assert!(!dialog.dir_picker.is_active(), "click={by_click}");
        assert!(dialog.recent_picker.is_active(), "click={by_click}");
        dialog.handle_key(key(KeyCode::Esc));
        assert!(!dialog.recent_picker.is_active(), "click={by_click}");
        assert!(!dialog.dir_picker.is_active(), "click={by_click}");
    }

    // A paste filters the list and leaves Path alone.
    let mut dialog = open(&[Instance::new("a", "/alpha"), Instance::new("b", &picked)]);
    let path_before = dialog.path.value().to_string();
    dialog.handle_paste("alph");
    assert_eq!(dialog.path.value(), path_before);
    assert_eq!(
        dialog.recent_picker.filtered_items(),
        [&"/alpha".to_string()]
    );

    // Nothing recent: straight to the browser, and Esc returns to the dialog.
    let mut dialog = open(&[]);
    assert!(!dialog.recent_picker.is_active());
    assert!(dialog.dir_picker.is_active());
    dialog.handle_key(key(KeyCode::Esc));
    assert!(!dialog.dir_picker.is_active());
    assert!(!dialog.recent_picker.is_active());
}

/// An unreadable registry is reported rather than passing for an empty one, and
/// the browser stays available.
#[test]
#[serial_test::serial]
fn ctrl_p_on_path_reports_an_unreadable_registry() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let registry = crate::session::get_app_dir()
        .expect("app dir")
        .join("projects.json");
    fs::create_dir_all(registry.parent().expect("app dir")).expect("create app dir");
    fs::write(&registry, "{ not json").expect("break registry");

    let mut dialog = NewSessionDialog::new_with_tools(vec!["claude"], TEST_PATH.to_string());
    dialog.focused_field = dialog.path_field();
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(
        dialog
            .error_message
            .as_deref()
            .is_some_and(|e| e.contains("Could not load registered Projects")),
        "got {:?}",
        dialog.error_message
    );
    assert!(!dialog.recent_picker.is_active());
    assert!(dialog.dir_picker.is_active(), "browsing stays available");
}
