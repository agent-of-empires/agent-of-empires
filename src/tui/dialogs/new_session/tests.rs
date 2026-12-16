use super::*;
use crate::session::test_support::declare_profile_agents;
use crate::session::{merge_configs, Config, Instance, ProfileConfig, SandboxInfo, View};
use crate::tui::dialogs::test_keys::{alt_key, ctrl_key, key, shift_key};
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

/// A dialog whose path field points at `dir`/`prefix`, with the ghost
/// completion computed.
fn ghosting(dir: &std::path::Path, prefix: &str) -> NewSessionDialog {
    let mut dialog = single_tool_dialog();
    dialog.focused_field = dialog.field_indices().path;
    dialog.path = Input::new(format!("{}/{prefix}", dir.display()));
    dialog.recompute_path_ghost();
    dialog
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

fn rows_of(dialog: &mut NewSessionDialog, width: u16, height: u16) -> Vec<String> {
    screen_of(dialog, width, height)
        .chars()
        .collect::<Vec<_>>()
        .chunks(width.into())
        .map(|row| row.iter().collect())
        .collect()
}

fn draw(dialog: &mut NewSessionDialog) -> ratatui::buffer::Buffer {
    crate::tui::dialogs::test_render::draw(100, 40, |f, theme| dialog.render(f, f.area(), theme))
}

#[test]
fn config_seeds_the_worktree_toggle_and_sandbox_image() {
    let mut config = Config::default();
    config.worktree.enabled = true;
    config.sandbox.default_image = Some("my-custom-sandbox:local".to_string());
    let dialog =
        NewSessionDialog::new_with_config(vec!["claude"], "/tmp/project".to_string(), config);
    assert!(dialog.worktree_enabled);
    assert_eq!(dialog.sandbox_image.value(), "my-custom-sandbox:local");
}

#[test]
fn a_profile_default_tool_beats_the_global_one() {
    let mut global = Config::default();
    global.session.default_tool = Some("claude".to_string());
    let profile: ProfileConfig =
        serde_json::from_value(serde_json::json!({"session": {"default_tool": "opencode"}}))
            .unwrap();
    let resolved = merge_configs(global, &profile);
    assert_eq!(resolved.session.default_tool.as_deref(), Some("opencode"));

    let dialog = NewSessionDialog::new_with_config(
        vec!["claude", "opencode"],
        "/tmp/project".to_string(),
        resolved,
    );
    assert_eq!(dialog.available_tools[dialog.tool_index], "opencode");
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

/// A plain session opens on Path with no Prompt row; its ask comes once it runs.
#[test]
fn a_plain_dialog_has_no_prompt_row() {
    let mut dialog = single_tool_dialog();
    assert_eq!(dialog.field_indices().prompt, FieldIndices::ABSENT);
    assert_eq!(dialog.focused_field, dialog.field_indices().path);
    let screen = screen_of(&mut dialog, 100, 40);
    for absent in ["From ", "Prompt", "Ctrl+O"] {
        assert!(!screen.contains(absent), "{absent:?}: {screen}");
    }
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    assert!(!dialog.prompt_editor);
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
        None
    );

    dialog.handle_key(key(KeyCode::Char('?')));
    assert!(dialog.show_help);
    assert!(!screen_of(&mut dialog, 100, 40).contains("Prompt"));
}

/// A suggestion's Prompt row has focus on open and edits the same text as the Ctrl+O editor.
#[test]
fn the_prompt_row_and_the_ctrl_o_editor_edit_one_prompt() {
    let mut dialog = suggested_dialog();
    assert_eq!(dialog.focused_field, dialog.field_indices().prompt);
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
        None,
        "an empty prompt is omitted"
    );
    assert!(screen_of(&mut dialog, 100, 40).contains("Ctrl+O long prompt"));

    type_str(&mut dialog, "fix the build?");
    assert!(!dialog.show_help, "? is text on the Prompt row");
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    assert!(dialog.prompt_editor);
    dialog.handle_key(key(KeyCode::Enter));
    type_str(&mut dialog, "then test");
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    assert!(!dialog.prompt_editor);
    type_str(&mut dialog, "s");
    assert!(
        screen_of(&mut dialog, 100, 40).contains("Prompt: fix the build?\u{23ce}then tests"),
        "the editor's newline shows as one cell on the row"
    );
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).initial_prompt,
        Some("fix the build?\nthen tests".to_string())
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

/// A plugin agent's prompt warning follows the dialog's config, which a selected profile
/// or project can change: an override there means its command is no longer plugin-owned.
#[test]
#[serial_test::serial]
fn the_prompt_warning_reads_the_dialogs_config_for_a_plugin_agent() {
    let temp = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
    let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
        r#"
id = "acme.owner"
name = "Owner"
version = "1.0.0"
api_version = 31
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "owner"
command = "owner-cli"
provider_versions = ["^18"]
"#,
    )
    .unwrap();
    let _registry =
        crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);
    for (override_in_config, warns) in [(false, false), (true, true)] {
        let mut dialog = NewSessionDialog::new_with_tools(vec!["owner"], TEST_PATH.to_string());
        dialog.command_override = Input::new("owner-cli".to_string());
        dialog.prompt = Input::new("fix it".to_string());
        if override_in_config {
            dialog
                .agent_command_override
                .insert("owner".to_string(), "my-owner".to_string());
        }
        assert_eq!(
            dialog.prompt_undeliverable(),
            warns,
            "override={override_in_config}"
        );
    }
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
fn the_source_wraps_by_cell_width_and_counts_hidden_rows() {
    let wide = "\u{4e2d}".repeat(10);
    assert_eq!(
        super::render::wrap_cells(&wide, 8),
        vec![
            "\u{4e2d}".repeat(4),
            "\u{4e2d}".repeat(4),
            "\u{4e2d}".repeat(2)
        ],
        "10 CJK chars are 20 cells, so 8 cols hold 4 per row"
    );
    assert_eq!(
        super::render::wrap_cells("ab\u{200d}cd", 2),
        vec!["ab\u{200d}", "cd"],
        "a zero-width char stays on its row"
    );
    assert_eq!(super::render::wrap_cells("", 8), vec![""]);

    let mut dialog = single_tool_dialog();
    let mut origin = github_origin();
    origin.source_text = Some(
        (0..20)
            .map(|i| format!("line {i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    dialog.set_suggestion("Review PR 4562".to_string(), origin);
    dialog.handle_key(ctrl_key(KeyCode::Char('o')));
    let screen = screen_of(&mut dialog, 100, 12);
    assert!(screen.contains("line 00"), "{screen}");
    assert!(screen.contains("more lines"), "{screen}");
    assert!(!screen.contains("line 19"), "{screen}");
    assert!(screen.contains("Ctrl+O to close"), "{screen}");

    let screen = screen_of(&mut dialog, 100, 40);
    assert!(screen.contains("line 19"), "{screen}");
    assert!(!screen.contains("more lines"), "{screen}");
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

/// Path, Profile, Agent and Title lead, after a suggestion's Prompt, and More options folds the rest.
/// Sub-options live in Ctrl+P overlays, so turning worktree or sandbox on adds no stop.
#[test]
fn tab_walks_the_visible_rows_in_both_directions() {
    // (tools, profiles, suggested, container runtime, worktree on, unfolded, Tab order from the first row)
    type Case<'a> = (&'a [&'a str], usize, bool, bool, bool, bool, &'a [&'a str]);
    let cases: &[Case] = &[
        (
            &["claude"],
            1,
            false,
            false,
            false,
            false,
            &["path", "title", "more"],
        ),
        (
            &["claude"],
            1,
            false,
            false,
            true,
            true,
            &["path", "title", "more", "yolo", "aoe", "worktree", "group"],
        ),
        (
            &["claude", "opencode"],
            1,
            false,
            false,
            false,
            false,
            &["path", "tool", "title", "more"],
        ),
        (
            &["claude", "opencode"],
            1,
            false,
            true,
            false,
            true,
            &[
                "path", "tool", "title", "more", "yolo", "aoe", "worktree", "sandbox", "group",
            ],
        ),
        (
            &["claude", "opencode"],
            1,
            true,
            false,
            false,
            false,
            &["prompt", "path", "tool", "title", "issue", "more"],
        ),
        (
            &["claude", "opencode"],
            2,
            false,
            false,
            false,
            false,
            &["path", "profile", "tool", "title", "more"],
        ),
        (
            &["claude", "opencode"],
            2,
            true,
            false,
            false,
            false,
            &[
                "prompt", "path", "profile", "tool", "title", "issue", "more",
            ],
        ),
    ];
    for (tools, profiles, suggested, docker, worktree, unfolded, order) in cases {
        let fresh = || {
            let mut dialog = NewSessionDialog::new_with_tools(tools.to_vec(), TEST_PATH.into());
            dialog.available_profiles = (0..*profiles).map(|i| format!("profile{i}")).collect();
            dialog.profile_descriptions = vec![None; *profiles];
            if *suggested {
                dialog.set_suggestion("Review".to_string(), github_origin());
            }
            dialog.docker_available = *docker;
            dialog.worktree_enabled = *worktree;
            dialog.more_options = *unfolded;
            dialog
        };
        let mut dialog = fresh();
        assert_eq!(focused_row(&dialog), order[0]);
        for expected in order.iter().skip(1).chain(&order[..1]) {
            dialog.handle_key(key(KeyCode::Tab));
            assert_eq!(
                focused_row(&dialog),
                *expected,
                "{tools:?} with {profiles} profiles unfolded {unfolded}"
            );
        }
        let mut dialog = fresh();
        for expected in order.iter().rev() {
            dialog.handle_key(shift_key(KeyCode::BackTab));
            assert_eq!(
                focused_row(&dialog),
                *expected,
                "{tools:?} with {profiles} profiles unfolded {unfolded}"
            );
        }
    }
}

/// Space, Enter, Left and Right on More options fold it as the user asks, which the next
/// dialog opens with; an error that unfolds it is not a choice.
#[test]
fn more_options_folds_on_its_keys_and_only_a_users_fold_is_remembered() {
    // (key, starts unfolded, unfolded after)
    let cases = [
        (KeyCode::Char(' '), false, true),
        (KeyCode::Char(' '), true, false),
        (KeyCode::Enter, false, true),
        (KeyCode::Enter, true, false),
        (KeyCode::Right, false, true),
        (KeyCode::Right, true, true),
        (KeyCode::Left, true, false),
        (KeyCode::Left, false, false),
    ];
    for (code, open, want) in cases {
        let mut dialog = single_tool_dialog();
        dialog.more_options = open;
        focus_more(&mut dialog);
        assert!(matches!(
            dialog.handle_key(key(code)),
            DialogResult::Continue
        ));
        assert_eq!(dialog.more_options, want, "{code:?} from unfolded {open}");
        assert_eq!(dialog.more_options_choice, Some(want));
        assert_eq!(focused_row(&dialog), "more");
    }

    let mut dialog = single_tool_dialog();
    dialog.reveal(|f| f.worktree);
    assert!(dialog.more_options);
    assert_eq!(focused_row(&dialog), "worktree");
    assert_eq!(dialog.more_options_choice, None);

    // A click on the row folds it like Space.
    let mut dialog = single_tool_dialog();
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(screen.contains("\u{25b8} More options"), "{screen}");
    let more = dialog.field_indices().more;
    let rect = dialog
        .focusable_rects
        .iter()
        .find(|(field, _)| *field == more)
        .map(|(_, rect)| *rect)
        .expect("More options row");
    dialog.handle_click(rect.x, rect.y);
    assert!(dialog.more_options);
    assert!(screen_of(&mut dialog, 100, 40).contains("\u{25be} More options"));
}

fn focus_more(dialog: &mut NewSessionDialog) {
    dialog.focused_field = dialog.field_indices().more;
}

/// Folded, the More options row names what its rows would launch with beyond the defaults.
#[test]
fn the_folded_summary_names_what_differs_from_a_plain_session() {
    type Setup = fn(&mut NewSessionDialog);
    let cases: &[(Setup, &str)] = &[
        (|_| {}, ""),
        (|d| d.worktree_enabled = true, "worktree on"),
        (
            |d| {
                d.worktree_enabled = true;
                d.scratch = true;
            },
            "",
        ),
        (
            |d| {
                d.title = Input::new("plan".into());
                d.yolo_mode = true;
                d.sandbox_enabled = true;
                d.group = Input::new("work".into());
            },
            "yolo on, sandbox on, group work",
        ),
        (
            |d| {
                d.available_profiles = vec!["default".into(), "work".into()];
                d.profile_descriptions = vec![None, None];
                d.profile_index = 1;
            },
            "",
        ),
        (
            |d| {
                d.set_structured_capable(true);
                d.structured_enabled = true;
            },
            "structured view",
        ),
        (
            |d| {
                d.set_structured_capable(true);
                d.structured_default = true;
            },
            "terminal view",
        ),
    ];
    for (setup, want) in cases {
        let mut dialog = single_tool_dialog();
        setup(&mut dialog);
        assert_eq!(dialog.folded_summary(), *want);
        let screen = screen_of(&mut dialog, 100, 40);
        let row = if want.is_empty() {
            "\u{25b8} More options ".to_string()
        } else {
            format!("\u{25b8} More options \u{b7} {want}")
        };
        assert!(screen.contains(&row), "{screen}");
    }
}

#[test]
fn text_keys_edit_the_focused_field() {
    // (focused row, typed text, what it should read back)
    type Pick = fn(&FieldIndices) -> usize;
    type Read = fn(&NewSessionDialog) -> String;
    let cases: &[(Pick, &str, &str, Read)] = &[
        (|f| f.title, "Hi", "Hi", |d| d.title.value().to_string()),
        (|f| f.path, "/a", "./a", |d| d.path.value().to_string()),
        (|f| f.group, "work", "work", |d| d.group.value().to_string()),
    ];
    for (field, typed, want, read) in cases {
        let mut dialog = single_tool_dialog();
        focus(&mut dialog, field);
        type_str(&mut dialog, typed);
        assert_eq!(read(&dialog), *want);
    }

    let mut dialog = single_tool_dialog();
    focus(&mut dialog, |f| f.title);
    dialog.handle_key(key(KeyCode::Backspace));
    assert_eq!(dialog.title.value(), "", "backspace on empty is inert");
    dialog.title = Input::new("Hello".to_string());
    dialog.handle_key(key(KeyCode::Backspace));
    assert_eq!(dialog.title.value(), "Hell");

    // Any edit clears a stale error.
    dialog.error_message = Some("Some error".to_string());
    type_str(&mut dialog, "a");
    assert_eq!(dialog.error_message, None);
}

#[test]
fn path_field_takes_readline_style_cursor_jumps() {
    // (keys that move the cursor, where an inserted X lands)
    type Move = fn(&mut NewSessionDialog);
    let cases: &[(Move, &str)] = &[
        (
            |d| {
                d.handle_key(ctrl_key(KeyCode::Left));
            },
            "/tmp/alpha/Xbeta",
        ),
        (
            |d| {
                d.handle_key(alt_key(KeyCode::Char('b')));
            },
            "/tmp/alpha/Xbeta",
        ),
        (
            |d| {
                d.handle_key(ctrl_key(KeyCode::Char('a')));
            },
            "X/tmp/alpha/beta",
        ),
    ];
    for (move_cursor, want) in cases {
        let mut dialog = single_tool_dialog();
        dialog.focused_field = dialog.field_indices().path;
        dialog.path = Input::new("/tmp/alpha/beta".to_string());
        move_cursor(&mut dialog);
        dialog.handle_key(key(KeyCode::Char('X')));
        assert_eq!(dialog.path.value(), *want);
    }

    // Away from the end of the input, Right is an ordinary cursor move.
    let mut dialog = single_tool_dialog();
    dialog.focused_field = dialog.field_indices().path;
    dialog.path = Input::new("/tmp/alpha/beta".to_string());
    dialog.handle_key(ctrl_key(KeyCode::Char('a')));
    let before = dialog.path.visual_cursor();
    dialog.handle_key(key(KeyCode::Right));
    assert_eq!(dialog.path.visual_cursor(), before + 1);
}

#[test]
fn path_ghost_completes_the_typed_prefix() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let at = tmp.path();
    for dir in ["project-alpha", "client-api", "client-web", "alpha"] {
        fs::create_dir(at.join(dir)).expect("create dir");
    }
    fs::create_dir(at.join("alpha").join("inner")).expect("create dir");
    fs::write(at.join("project-file"), "not a directory").expect("write file");

    // A lone match completes it, several share their prefix, an exact
    // directory only gains its separator, and a miss shows nothing.
    for (prefix, want) in [
        ("pro", Some("ject-alpha/")),
        ("cl", Some("ient-")),
        ("alpha", Some("/")),
        ("zzz_nonexistent", None),
    ] {
        assert_eq!(ghosting(at, prefix).ghost_text(), want, "{prefix}");
    }

    // Right and End accept it, and the next level is offered straight away.
    for accept in [KeyCode::Right, KeyCode::End] {
        let mut dialog = ghosting(at, "alp");
        dialog.handle_key(key(accept));
        assert_eq!(dialog.path.value(), format!("{}/alpha/", at.display()));
        assert_eq!(dialog.ghost_text(), Some("inner/"));
    }

    // Tab navigates instead of accepting, and drops the ghost on the way out.
    let mut dialog = ghosting(at, "pro");
    assert!(dialog.ghost_text().is_some());
    dialog.handle_key(key(KeyCode::Tab));
    assert_eq!(focused_row(&dialog), "title");
    assert_eq!(dialog.ghost_text(), None);

    // A cursor away from the end has nothing to complete.
    let mut dialog = single_tool_dialog();
    dialog.focused_field = dialog.field_indices().path;
    dialog.path = Input::new(format!("{}/alp", at.display()));
    dialog.handle_key(ctrl_key(KeyCode::Char('a')));
    dialog.recompute_path_ghost();
    assert_eq!(dialog.ghost_text(), None);
}

#[test]
fn invalid_path_flash_expires_on_the_next_tick() {
    let mut dialog = single_tool_dialog();
    dialog.path_invalid_flash_until =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    assert!(dialog.tick());
    assert!(!dialog.is_path_invalid_flash_active());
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
fn the_deprecated_tool_badge_survives_every_tool_row_layout() {
    let mut read_only = NewSessionDialog::new_with_tools(vec!["gemini"], TEST_PATH.to_string());
    let mut configured =
        NewSessionDialog::new_with_tools(vec!["claude", "codex", "gemini"], TEST_PATH.to_string());
    configured.tool_index = 2;
    focus(&mut configured, |f| f.tool);
    configured.command_override = Input::new("custom-wrapper".to_string());
    configured.extra_args = Input::new("--model long --verbose".to_string());

    let screen = screen_of(&mut read_only, 100, 40);
    assert!(screen.contains("⚠ deprecated"), "read-only row: {screen}");

    // The narrow row has to keep the suffix behind the configuration metadata.
    let screen = screen_of(&mut configured, 64, 40);
    assert!(screen.contains("⚠ deprecated"), "configured row: {screen}");
    assert!(screen.contains("(configured) Ctrl+P"), "{screen}");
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
fn the_aoe_tools_row_sits_between_yolo_and_worktree_and_is_drawn() {
    let mut dialog = single_tool_dialog();
    dialog.more_options = true;
    let fields = dialog.field_indices();
    assert_eq!(fields.mcp_access, fields.yolo + 1);
    assert_eq!(fields.worktree, fields.mcp_access + 1);
    let screen = screen_of(&mut dialog, 90, 40);
    assert!(screen.contains("AoE tools:"), "{screen}");
    assert!(screen.contains("‹ inherit ›"), "{screen}");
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
#[serial_test::serial]
fn the_sandbox_config_overlay_opens_on_ctrl_p_and_edits_the_image() {
    let mut dialog = sandboxed_dialog();
    focus(&mut dialog, |f| f.sandbox);
    assert!(matches!(
        dialog.handle_key(ctrl_key(KeyCode::Char('p'))),
        DialogResult::Continue
    ));
    assert!(dialog.sandbox_config_mode);
    assert_eq!(dialog.sandbox_focused_field, 0);

    // Tab wraps the three rows; Esc and Enter both return to the main form.
    for expected in [1, 2, 0] {
        dialog.handle_key(key(KeyCode::Tab));
        assert_eq!(dialog.sandbox_focused_field, expected);
    }
    for code in [KeyCode::Esc, KeyCode::Enter] {
        let mut dialog = sandboxed_dialog();
        dialog.sandbox_config_mode = true;
        dialog.sandbox_focused_field = 0;
        assert!(matches!(
            dialog.handle_key(key(code)),
            DialogResult::Continue
        ));
        assert!(!dialog.sandbox_config_mode);
    }

    // Typing on the image row appends to the field.
    let mut dialog = sandboxed_dialog();
    dialog.sandbox_config_mode = true;
    dialog.sandbox_focused_field = 0;
    type_str(&mut dialog, "abc");
    assert_eq!(
        dialog.sandbox_image.value(),
        format!(
            "{}abc",
            crate::containers::sandbox_image::automatic_sandbox_image()
        )
    );

    // On the main form the sandbox row submits on Enter, and Ctrl+P is inert
    // while the sandbox is off.
    let mut dialog = sandboxed_dialog();
    focus(&mut dialog, |f| f.sandbox);
    assert!(matches!(
        dialog.handle_key(key(KeyCode::Enter)),
        DialogResult::Submit(_)
    ));
    assert!(!dialog.sandbox_config_mode);

    let mut dialog = sandboxed_dialog();
    dialog.sandbox_enabled = false;
    focus(&mut dialog, |f| f.sandbox);
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(!dialog.sandbox_config_mode);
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

#[test]
#[serial_test::serial]
fn the_profile_row_cycles_and_rides_along_on_submit() {
    let with_profiles = |names: &[&str]| {
        let mut dialog = single_tool_dialog();
        dialog.available_profiles = names.iter().map(|s| s.to_string()).collect();
        dialog.profile_descriptions = names.iter().map(|_| None).collect();
        dialog.profile_index = 0;
        dialog.focused_field = dialog.field_indices().profile;
        dialog
    };

    let mut dialog = with_profiles(&["default", "work", "personal"]);
    for (code, want) in [
        (KeyCode::Right, "work"),
        (KeyCode::Right, "personal"),
        (KeyCode::Right, "default"),
        (KeyCode::Left, "personal"),
    ] {
        dialog.handle_key(key(code));
        assert_eq!(dialog.selected_profile(), want);
        assert_eq!(focused_row(&dialog), "profile");
    }

    // A lone profile is not a picker, so the row does not cycle.
    let mut dialog = with_profiles(&["default"]);
    dialog.handle_key(key(KeyCode::Right));
    assert_eq!(dialog.profile_index, 0);

    let mut dialog = with_profiles(&["default", "work"]);
    dialog.handle_key(key(KeyCode::Right));
    // Structured is preselected by default, and its adapter check is not under test.
    dialog.structured_enabled = false;
    assert_eq!(
        submitted(dialog.handle_key(key(KeyCode::Enter))).profile,
        "work"
    );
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
fn the_agent_list_follows_the_profile_the_dialog_is_on() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    declare_profile_agents("alpha", &["alpha-agent"], None);
    declare_profile_agents("beta", &["beta-agent"], None);

    let mut dialog = dialog_on_profile(&["claude"], "alpha", &["alpha", "beta"]);
    assert_eq!(dialog.available_tools, ["claude", "alpha-agent"]);

    focus(&mut dialog, |f| f.profile);
    for (code, want) in [
        (KeyCode::Right, ["claude", "beta-agent"]),
        (KeyCode::Left, ["claude", "alpha-agent"]),
    ] {
        dialog.handle_key(key(code));
        assert_eq!(dialog.available_tools, want);
    }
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
fn cycling_profile_keeps_focus_on_it_as_the_agent_row_comes_and_goes() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    declare_profile_agents("plain", &[], None);
    declare_profile_agents("many", &["many-a", "many-b"], None);

    let mut dialog = dialog_on_profile(&["claude"], "plain", &["plain", "many"]);
    focus(&mut dialog, |f| f.profile);
    assert_eq!(dialog.field_indices().tool, FieldIndices::ABSENT);

    for (code, agent_row_shown) in [(KeyCode::Right, true), (KeyCode::Left, false)] {
        dialog.handle_key(key(code));
        assert_eq!(
            dialog.field_indices().tool != FieldIndices::ABSENT,
            agent_row_shown
        );
        assert_eq!(focused_row(&dialog), "profile");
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
fn an_unset_hook_env_variable_warns_about_the_host_hook_not_the_container() {
    let mut dialog = single_tool_dialog();
    dialog.sandbox_config_mode = true;
    dialog.sandbox_focused_field = SANDBOX_HOOK_ENV_FIELD;
    dialog.hook_env.expanded = true;

    dialog.handle_hook_env_list_key(key(KeyCode::Char('a')));
    for ch in "AOE_TEST_UNSET_HOOK_VAR".chars() {
        dialog.handle_hook_env_list_key(key(KeyCode::Char(ch)));
    }
    dialog.handle_hook_env_list_key(key(KeyCode::Enter));

    let warning = dialog.error_message.expect("warning for unset variable");
    assert!(warning.contains("skipped by the host hook"), "{warning}");
    assert!(!warning.contains("container"), "{warning}");
}

#[test]
fn structured_view_setting_gates_the_offer_and_sets_the_default() {
    use crate::session::config::StructuredView;
    for (view, offered, starts_structured) in [
        (StructuredView::Auto, true, false),
        (StructuredView::Off, false, false),
        (StructuredView::Terminal, true, false),
        (StructuredView::Structured, true, true),
    ] {
        let mut config = Config::default();
        config.acp.structured_view = view;
        assert_eq!(compute_structured_capable("claude", &config), offered);
        assert_eq!(
            config.acp.structured_view.starts_structured(),
            starts_structured
        );
    }
    assert_eq!(Config::default().acp.structured_view, StructuredView::Auto);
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
fn a_custom_agent_locks_yolo_only_in_the_views_that_run_an_always_yolo_base() {
    // (terminal locked, structured locked), with a Yolo the user turned on beforehand.
    for (name, expected) in [
        ("my-pi", (true, true)),
        ("own-pi", (true, false)),
        ("my-claude", (false, false)),
    ] {
        let mut dialog = NewSessionDialog::new_with_tools(vec![name], TEST_PATH.to_string());
        dialog.more_options = true;
        let base = name.trim_start_matches("my-").trim_start_matches("own-");
        dialog
            .agent_detect_as
            .insert(name.to_string(), base.to_string());
        dialog
            .agent_acp_cmd
            .insert("own-pi".to_string(), "own-pi-acp".to_string());
        dialog.set_structured_capable(true);
        dialog.yolo_mode = true;
        let locked = |d: &NewSessionDialog| d.field_indices().yolo == FieldIndices::ABSENT;
        assert_eq!(locked(&dialog), expected.0, "{name} terminal");

        dialog.focused_field = dialog.field_indices().structured;
        dialog.handle_key(key(KeyCode::Char(' ')));
        assert!(dialog.structured_enabled, "{name}");
        assert_eq!(locked(&dialog), expected.1, "{name} structured");
        // Leaving the lock resets Yolo to the default; an unchanged lock keeps the choice.
        let yolo = expected.1 || expected.0 == expected.1;
        assert_eq!(dialog.yolo_mode, yolo, "{name}");
        assert_eq!(
            submitted(dialog.build_submit_result()).yolo_mode,
            yolo,
            "{name}"
        );
    }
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
#[serial_test::serial]
fn clicks_focus_and_act_on_a_row_while_hover_only_tints_it() {
    assert!(single_tool_dialog().handle_click(5, 5).is_none());

    // (dialog, clicked row, toggles yolo, cycles the tool): a checkbox toggles, a text row only
    // takes focus, a cycler advances.
    type Pick = fn(&FieldIndices) -> usize;
    let cases: [(fn() -> NewSessionDialog, Pick, bool, bool); 3] = [
        (single_tool_dialog, |f| f.yolo, true, false),
        (single_tool_dialog, |f| f.path, false, false),
        (multi_tool_dialog, |f| f.tool, false, true),
    ];
    for (make, pick, toggled, cycles) in cases {
        let mut dialog = make();
        focus(&mut dialog, |f| f.title);
        let field = pick(&dialog.field_indices());
        let rect = ratatui::layout::Rect::new(0, 5, 30, 1);
        dialog.focusable_rects.push((field, rect));
        let (yolo, tool, path) = (
            dialog.yolo_mode,
            dialog.tool_index,
            dialog.path.value().to_string(),
        );
        assert!(matches!(
            dialog.handle_click(10, 5),
            Some(DialogResult::Continue)
        ));
        assert_eq!(dialog.focused_field, field);
        assert_eq!(dialog.path.value(), path);
        assert_eq!(dialog.yolo_mode, yolo != toggled);
        let cycled = if cycles {
            (tool + 1) % dialog.available_tools.len()
        } else {
            tool
        };
        assert_eq!(dialog.tool_index, cycled);
    }

    // Hover tints the row but never steals focus from the field being typed
    // into, nor toggles anything.
    let mut dialog = single_tool_dialog();
    dialog.more_options = true;
    let yolo = dialog.yolo_mode;
    let (col, row) = find(&draw(&mut dialog), "YOLO Mode:");
    assert!(dialog.handle_hover(col, row));
    assert!(!dialog.handle_hover(col + 3, row), "same row, no change");
    let buffer = draw(&mut dialog);
    let theme = crate::tui::styles::Theme::default();
    assert_eq!(buffer[(col, row)].bg, theme.selection);
    assert_ne!(
        buffer[(col, row + 1)].bg,
        theme.selection,
        "the next row untinted"
    );
    assert_eq!(dialog.focused_field, 0);
    assert_eq!(dialog.yolo_mode, yolo);
    assert!(dialog.handle_hover(0, 0));
    assert_eq!(dialog.hover.current(), None);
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

#[test]
fn config_overlay_clicks_act_like_their_keys() {
    // Sandbox: a collapsed list expands like Enter, an entry row selects it,
    // and leaving the list collapses it like Esc would.
    let mut dialog = sandboxed_dialog();
    dialog.sandbox_config_mode = true;
    dialog.extra_env = vec!["ALPHA=1".into(), "BETA=2".into()];
    let (col, row) = find(&draw(&mut dialog), "Environment:");
    dialog.handle_click(col, row);
    assert_eq!(dialog.sandbox_focused_field, SANDBOX_ENV_FIELD);
    assert!(dialog.env_list_expanded);
    let (col, row) = find(&draw(&mut dialog), "BETA=2");
    dialog.handle_click(col, row);
    assert_eq!(dialog.env_selected_index, 1);
    let (col, row) = find(&draw(&mut dialog), "Image:");
    dialog.handle_click(col, row);
    assert_eq!(dialog.sandbox_focused_field, SANDBOX_IMAGE_FIELD);
    assert!(!dialog.env_list_expanded);

    // Worktree: the checkbox toggles, text rows only focus, and while an
    // entry is being typed every click waits for Enter or Esc.
    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    dialog.workspace_repos = vec!["/repo/one".into(), "/repo/two".into()];
    let before = dialog.create_new_branch;
    let (col, row) = find(&draw(&mut dialog), "New Branch:");
    dialog.handle_click(col, row);
    assert_eq!(dialog.worktree_config_focused_field, WT_NEW_BRANCH_FIELD);
    assert_eq!(dialog.create_new_branch, !before);
    let (col, row) = find(&draw(&mut dialog), "Base:");
    dialog.handle_click(col, row);
    assert_eq!(dialog.worktree_config_focused_field, WT_BASE_BRANCH_FIELD);
    assert_eq!(dialog.create_new_branch, !before);
    let (col, row) = find(&draw(&mut dialog), "Extra Repos:");
    dialog.handle_click(col, row);
    assert!(dialog.workspace_repos_expanded);
    let (col, row) = find(&draw(&mut dialog), "/repo/two");
    dialog.handle_click(col, row);
    assert_eq!(dialog.workspace_repo_selected_index, 1);

    dialog.handle_key(key(KeyCode::Enter));
    assert!(dialog.workspace_repo_editing_input.is_some());
    let (col, row) = find(&draw(&mut dialog), "Name:");
    assert!(!dialog.handle_hover(col, row), "nothing hoverable mid-edit");
    dialog.handle_click(col, row);
    assert_eq!(dialog.worktree_config_focused_field, WT_EXTRA_REPOS_FIELD);
    assert!(dialog.workspace_repo_editing_input.is_some());

    // Hover tints an overlay row without moving its focus.
    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    let (col, row) = find(&draw(&mut dialog), "Base:");
    assert!(dialog.handle_hover(col, row));
    assert!(dialog.hover.current().is_some());
    assert_eq!(dialog.worktree_config_focused_field, WT_NAME_FIELD);
}

#[test]
#[serial_test::serial]
fn the_directory_browser_takes_clicks_in_both_of_its_hosts() {
    // `isolate_home` keeps `persist_last_browse_dir` off the real config.
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let base = temp_home.path().join("projects");
    fs::create_dir_all(base.join("alpha")).unwrap();
    let alpha = base.join("alpha").to_string_lossy().to_string();

    // From the path field: navigate into a row, then pick it with `./`.
    let mut dialog = single_tool_dialog();
    dialog.path = Input::new(base.to_string_lossy().to_string());
    dialog.focused_field = dialog.field_indices().path;
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    let (col, row) = find(&draw(&mut dialog), "alpha/");
    assert!(dialog.handle_hover(col, row));
    dialog.handle_click(col, row);
    let (col, row) = find(&draw(&mut dialog), "> ./");
    dialog.handle_click(col, row);
    assert!(!dialog.dir_picker.is_active());
    assert_eq!(dialog.path.value(), alpha);

    // From an extra-repo entry, opened over the worktree overlay. Keys must
    // reach the browser too, not the entry being typed underneath it.
    for by_click in [true, false] {
        let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
        dialog.worktree_config_focused_field = WT_EXTRA_REPOS_FIELD;
        dialog.workspace_repos_expanded = true;
        dialog.workspace_repo_adding_new = true;
        dialog.workspace_repo_editing_input = Some(Input::new(alpha.clone()));
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(dialog.dir_picker.is_active());
        if by_click {
            let (col, row) = find(&draw(&mut dialog), "> ./");
            dialog.handle_click(col, row);
        } else {
            dialog.handle_key(key(KeyCode::Enter));
        }
        assert!(!dialog.dir_picker.is_active(), "click={by_click}");
        assert!(!dialog.workspace_repo_dir_picker_active);
        assert!(dialog.worktree_config_mode);
        let editing = dialog
            .workspace_repo_editing_input
            .as_ref()
            .map(Input::value);
        assert_eq!(editing, Some(alpha.as_str()), "click={by_click}");
        assert!(dialog.workspace_repos.is_empty(), "click={by_click}");
    }
}

#[test]
fn structured_default_reseeds_only_until_the_user_decides() {
    let cases = [
        // (configured default, user toggled first, expected after regain)
        (true, false, true),
        (false, false, false),
        // A chosen value survives a trip through an incapable tool, in both
        // directions: the choice is restored, not the configured default.
        (true, true, false),
        (false, true, true),
    ];
    for (structured_default, user_toggled, expected) in cases {
        let mut dialog = single_tool_dialog();
        dialog.structured_default = structured_default;
        dialog.set_structured_capable(true);
        dialog.structured_enabled = structured_default;
        if user_toggled {
            focus(&mut dialog, |f| f.structured);
            dialog.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        }
        // A tool change away from and back to an ACP-capable agent.
        dialog.structured_capable = false;
        dialog.apply_structured_default();
        assert!(!dialog.structured_enabled);
        dialog.structured_capable = true;
        dialog.apply_structured_default();
        assert_eq!(
            dialog.structured_enabled, expected,
            "default={structured_default} toggled={user_toggled}"
        );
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
#[serial_test::serial]
fn branch_picker_in_attach_mode_lists_only_branches_with_a_worktree() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let repo = branch_picker_repo_in(temp_home.path());
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
    };
    git(&["branch", "no-worktree"]);
    let linked = temp_home.path().join("linked");
    git(&[
        "worktree",
        "add",
        "-b",
        "has-worktree",
        linked.to_str().unwrap(),
    ]);

    let picker_items = |create_new_branch: bool, field: usize| {
        let mut dialog = worktree_config_dialog(repo.to_string_lossy().to_string());
        dialog.create_new_branch = create_new_branch;
        dialog.worktree_config_focused_field = field;
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(dialog.branch_picker.is_active());
        dialog
            .branch_picker
            .filtered_items()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>()
    };

    let attach = picker_items(false, 0);
    assert!(attach.contains(&"has-worktree".to_string()), "{attach:?}");
    assert!(!attach.contains(&"no-worktree".to_string()), "{attach:?}");
    for (create, field) in [(true, 0), (false, WT_BASE_BRANCH_FIELD)] {
        let all = picker_items(create, field);
        assert!(all.contains(&"no-worktree".to_string()), "{all:?}");
    }

    // A multi-repo workspace builds a new worktree per repo, so attach mode
    // keeps the full branch list there.
    let mut dialog = worktree_config_dialog(repo.to_string_lossy().to_string());
    dialog.create_new_branch = false;
    dialog.workspace_repos = vec!["/tmp/other".to_string()];
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(dialog
        .branch_picker
        .filtered_items()
        .contains(&&"no-worktree".to_string()));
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
fn branch_picker_mouse_selection_routes_to_the_focused_field() {
    // A branch picked with the mouse lands in the field a keyboard pick would,
    // so opening from Base and clicking a row must not overwrite Name. Needs a
    // real render: the picker learns its clickable area while drawing.
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let repo = branch_picker_repo_in(temp_home.path());

    let mut dialog = worktree_config_dialog(repo.to_string_lossy().to_string());
    dialog.worktree_config_focused_field = WT_BASE_BRANCH_FIELD;
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(dialog.branch_picker.is_active());

    let buffer = draw(&mut dialog);
    let branch = dialog
        .branch_picker
        .filtered_items()
        .first()
        .map(|s| (*s).clone())
        .expect("repo should expose a branch");
    let (col, row) = find(&buffer, &format!("> {branch}"));

    dialog.handle_click(col, row);

    assert_eq!(dialog.base_branch.value(), branch);
    assert!(
        dialog.worktree_branch.value().is_empty(),
        "Name must stay untouched, got {:?}",
        dialog.worktree_branch.value()
    );
}

#[test]
#[serial_test::serial]
fn test_reload_config_defaults_uses_project_worktree_override() {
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
        |ov| ov.worktree_enabled = Some(true),
    )
    .expect("set override");

    let mut dialog = single_tool_dialog();
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    dialog.available_profiles = vec!["default".to_string()];
    dialog.profile_descriptions = vec![None];
    dialog.profile_index = 0;
    // Global config's worktree.enabled defaults to false; the project's
    // override should win.
    dialog.reload_config_defaults();

    assert!(
        dialog.worktree_enabled,
        "project override should win over the false global default"
    );

    // Browsing to the project applies its override without resetting other edits.
    let mut dialog = multi_tool_dialog();
    // A hand-picked tool owns the choice; only an automatic one follows the path.
    dialog.pick_tool(1);
    dialog.yolo_mode = true;
    dialog.focused_field = dialog.field_indices().path;
    dialog.path = Input::new(repo.path().to_string_lossy().to_string());
    // The registered project makes Ctrl+P list recent projects; Tab browses.
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    dialog.handle_key(key(KeyCode::Tab));
    dialog.handle_key(key(KeyCode::Enter));
    assert!(!dialog.dir_picker.is_active());
    assert!(dialog.worktree_enabled);
    assert_eq!((dialog.tool_index, dialog.yolo_mode), (1, true));

    let pick = |dialog: &mut NewSessionDialog, path: &std::path::Path| {
        dialog.focused_field = dialog.field_indices().path;
        dialog.path = Input::new(path.to_string_lossy().to_string());
        dialog.handle_key(ctrl_key(KeyCode::Char('p')));
        dialog.handle_key(key(KeyCode::Tab));
        dialog.handle_key(key(KeyCode::Enter));
    };
    // Leaving the project drops its override; a direct toggle then survives picks.
    let unregistered = tempfile::tempdir().expect("unregistered dir");
    pick(&mut dialog, unregistered.path());
    assert!(!dialog.worktree_enabled);
    focus(&mut dialog, |f| f.worktree);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.worktree_enabled);
    pick(&mut dialog, unregistered.path());
    assert!(dialog.worktree_enabled);

    // A typed path applies the override once focus leaves the field.
    let mut dialog = single_tool_dialog();
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    dialog.handle_key(key(KeyCode::Tab));
    assert!(dialog.worktree_enabled);

    // Submitting straight from the path field applies it too.
    let mut dialog = single_tool_dialog();
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &repo.path().to_string_lossy());
    assert!(submitted(dialog.handle_key(key(KeyCode::Enter))).worktree_enabled);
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

#[test]
#[serial_test::serial]
fn test_the_projects_agent_outranks_the_profile_default_and_leaves_with_the_project() {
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
                default_tool: Some("opencode".into()),
                ..Default::default()
            }),
        false,
    )
    .expect("register project");
    let tools = vec!["claude", "codex", "opencode"];
    let open_in = |dialog: &mut NewSessionDialog, path: &str| {
        dialog.path = Input::default();
        dialog.focused_field = dialog.field_indices().path;
        type_str(dialog, path);
        dialog.handle_key(key(KeyCode::Tab));
    };

    // A typed project path seeds its agent over the profile's default.
    let mut dialog = NewSessionDialog::new_with_tools(tools.clone(), String::new());
    open_in(&mut dialog, &repo_path);
    assert_eq!(dialog.selected_tool(), "opencode");

    // A path outside the registry takes the profile default.
    let plain = tempfile::tempdir().expect("temp plain");
    open_in(&mut dialog, &plain.path().to_string_lossy());
    assert_eq!(dialog.selected_tool(), "codex");

    // A hand-picked tool survives later path picks.
    dialog.set_tool("claude");
    open_in(&mut dialog, &repo_path);
    assert_eq!(dialog.selected_tool(), "claude");

    // Scratch owns no project, so the project's agent leaves with it.
    let mut dialog = NewSessionDialog::new_with_tools(tools, repo_path);
    dialog.reload_config_defaults();
    assert_eq!(dialog.selected_tool(), "opencode");
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert_eq!(
        dialog.selected_tool(),
        "codex",
        "profile default in scratch"
    );
}

#[test]
#[serial_test::serial]
fn test_a_departed_project_falls_back_to_the_first_agent_without_a_profile_default() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    fs::create_dir_all(app_dir.join("profiles").join("default")).expect("default profile");
    // No `session.default_tool`: nothing names an agent once the project goes.
    fs::write(
        app_dir.join("config.toml"),
        "default_profile = \"default\"\n",
    )
    .expect("global config");

    let repo = tempfile::tempdir().expect("temp repo");
    let repo_path = repo.path().to_string_lossy().to_string();
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new("demo", &repo_path, crate::session::ProjectScope::Global)
            .with_overrides(crate::session::ProjectOverrides {
                default_tool: Some("opencode".into()),
                ..Default::default()
            }),
        false,
    )
    .expect("register project");
    let tools = vec!["claude", "codex", "opencode"];

    let mut dialog = NewSessionDialog::new_with_tools(tools.clone(), repo_path.clone());
    dialog.reload_config_defaults();
    assert_eq!(dialog.selected_tool(), "opencode", "the project's agent");

    // A path outside the registry has no project and no profile default to fall back to.
    let plain = tempfile::tempdir().expect("temp plain");
    dialog.path = Input::default();
    dialog.focused_field = dialog.field_indices().path;
    type_str(&mut dialog, &plain.path().to_string_lossy());
    dialog.handle_key(key(KeyCode::Tab));
    assert_eq!(
        dialog.selected_tool(),
        "claude",
        "the ordinary fallback, not the departed project's agent"
    );

    // Scratch leaves the project too.
    let mut dialog = NewSessionDialog::new_with_tools(tools, repo_path);
    dialog.reload_config_defaults();
    assert_eq!(dialog.selected_tool(), "opencode");
    dialog.handle_key(ctrl_key(KeyCode::Char('t')));
    assert_eq!(dialog.selected_tool(), "claude", "scratch fallback");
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

/// A structured fork runs its parent's agent in its parent's profile, which the
/// daemon enforces: the dialog keeps both rather than build a request it refuses.
#[test]
fn structured_fork_keeps_its_tool_and_profile() {
    let mut dialog = multi_tool_dialog();
    dialog.available_profiles = vec!["work".into(), "personal".into()];
    dialog.profile_index = 0;
    dialog.set_fork_from(crate::session::ForkSeed::Structured {
        parent_acp_session_id: "acp-parent".into(),
    });
    let fields = dialog.field_indices();
    for field in [fields.tool, fields.profile] {
        dialog.focused_field = field;
        for code in [KeyCode::Right, KeyCode::Left, KeyCode::Char(' ')] {
            dialog.handle_key(key(code));
        }
        dialog.activate_focused_field();
    }
    dialog.focused_field = fields.tool;
    dialog.handle_key(key(KeyCode::Char('2')));
    assert_eq!(dialog.selected_tool(), "claude");
    assert_eq!(dialog.selected_profile(), "work");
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

#[test]
fn an_unfocused_long_title_shows_its_start() {
    let mut dialog = single_tool_dialog();
    dialog.set_title(format!("Review: the start {}the end", "x".repeat(200)));
    let screen = screen_of(&mut dialog, 100, 40);
    assert!(screen.contains("Title: Review: the start"), "{screen}");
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

/// The view follows the source session where the agent can back a structured one, over the
/// configured default in either direction.
#[test]
#[serial_test::serial]
fn a_selected_session_carries_its_view() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    fs::create_dir_all(app_dir.join("profiles").join("default")).expect("default profile");
    fs::write(
        app_dir.join("config.toml"),
        "[acp]\nstructured_view = \"structured\"\n",
    )
    .expect("global config");

    for (default_structured, source_view) in [(true, View::Terminal), (false, View::Structured)] {
        let mut dialog = multi_tool_dialog();
        dialog.reload_tool_config();
        dialog.structured_default = default_structured;
        let mut source = source_session("claude", false, false);
        source.view = source_view;
        dialog.inherit_session(&source);
        assert!(
            dialog.structured_capable,
            "claude can back a structured view"
        );
        let structured = source_view == View::Structured;
        assert_eq!(dialog.structured_enabled, structured, "{source_view:?}");
        assert_eq!(
            dialog.structured_choice,
            Some(structured),
            "{source_view:?}"
        );
    }
}

/// The carried agent's structured capability comes from the repo config at the form's path,
/// as it does for the agent the form opened on, so a repo's `agent_detect_as` still counts.
#[test]
#[serial_test::serial]
fn a_carried_agent_is_judged_by_the_repo_config() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    fs::create_dir_all(app_dir.join("profiles").join("default")).expect("default profile");
    fs::write(
        app_dir.join("config.toml"),
        "[acp]\nstructured_view = \"structured\"\n",
    )
    .expect("global config");
    let repo = tempfile::tempdir().expect("repo");
    fs::create_dir_all(repo.path().join(".agent-of-empires")).expect("repo config dir");
    fs::write(
        repo.path().join(".agent-of-empires").join("config.toml"),
        "[session]\nagent_detect_as = { my-agent = \"claude\" }\n",
    )
    .expect("repo config");

    let mut dialog =
        NewSessionDialog::new_with_tools(vec!["claude", "my-agent"], TEST_PATH.to_string());
    dialog.set_path(repo.path().to_string_lossy().to_string());
    let mut source = source_session("my-agent", false, false);
    source.view = View::Structured;
    dialog.inherit_session(&source);

    assert_eq!(dialog.selected_tool(), "my-agent");
    assert!(
        dialog.structured_capable,
        "the repo maps my-agent onto claude"
    );
    assert!(dialog.structured_enabled);
}

/// A session whose agent is not offered here leaves the form on its defaults: its modes
/// belong to that agent.
#[test]
#[serial_test::serial]
fn a_session_on_an_agent_not_offered_here_carries_nothing() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let mut dialog = multi_tool_dialog();
    dialog.docker_available = true;

    dialog.inherit_session(&source_session("codex", true, false));
    assert_eq!(dialog.selected_tool(), "claude");
    assert!(!dialog.sandbox_enabled);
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

#[test]
fn workspace_is_unavailable_when_attaching_an_existing_branch() {
    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    dialog.workspace = true;
    dialog.create_new_branch = false;
    dialog.worktree_config_focused_field = WT_WORKSPACE_FIELD;
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(dialog.workspace, "the toggle ignores input while attaching");
    let screen = screen_text(&draw(&mut dialog));
    assert!(screen.contains("Workspace: [ ]"), "{screen}");
    assert!(screen.contains("new branches only"), "{screen}");
    dialog.handle_key(key(KeyCode::Esc));
    assert!(!screen_text(&draw(&mut dialog)).contains("workspace)"));
    dialog.worktree_branch = Input::new("feat/existing".to_string());
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(!data.workspace);

    // Extra repos make a fresh worktree per repo, so they still need one.
    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    dialog.create_new_branch = false;
    dialog.workspace_repos = vec!["/repo/one".into()];
    dialog.worktree_branch = Input::new("feat/existing".to_string());
    assert!(screen_text(&draw(&mut dialog)).contains("Workspace: [x]"));
    dialog.handle_key(key(KeyCode::Esc));
    let data = submitted(dialog.handle_key(key(KeyCode::Enter)));
    assert!(data.workspace);

    // The choice comes back with New Branch.
    let mut dialog = worktree_config_dialog(TEST_PATH.to_string());
    dialog.workspace = true;
    dialog.create_new_branch = false;
    assert!(screen_text(&draw(&mut dialog)).contains("Workspace: [ ]"));
    dialog.create_new_branch = true;
    assert!(screen_text(&draw(&mut dialog)).contains("Workspace: [x]"));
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

#[test]
fn the_prompt_wraps_by_word_and_line_and_places_the_cursor_by_display_cells() {
    use super::render::wrap_prompt;
    // 40 double-width characters are 80 cells: 34 fit a 68-cell row.
    let rows = wrap_prompt(&"\u{4e2d}".repeat(40), 68);
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].0, rows[0].1.chars().count()), (0, 34));
    assert_eq!((rows[1].0, rows[1].1.chars().count()), (34, 6));
    // A row filled to the width leaves an empty one for the cursor.
    let rows = wrap_prompt(&"\u{4e2d}".repeat(34), 68);
    assert_eq!(rows[1], (34, String::new()));
    assert_eq!(wrap_prompt("", 68).len(), 1);
    // A newline starts a row, and a word that does not fit moves down whole.
    let rows = wrap_prompt("Review PR\nRead the diff carefully", 12);
    let rows: Vec<(usize, &str)> = rows.iter().map(|(i, t)| (*i, t.as_str())).collect();
    assert_eq!(
        rows,
        [
            (0, "Review PR"),
            (10, "Read the "),
            (19, "diff "),
            (24, "carefully")
        ]
    );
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
fn paste_on_a_non_text_row_leaves_the_title_alone() {
    let mut dialog = single_tool_dialog();
    dialog.set_suggestion("Review".to_string(), github_origin());
    dialog.focused_field = dialog.field_indices().issue_text;
    dialog.handle_paste("x");
    assert_eq!(dialog.title.value(), "");
}

/// A suggestion with every row (From, Profile, Sandbox, the prompt line) fits
/// 24 rows, with room for a three-line error: the layout drops spacer rows.
#[test]
fn a_full_suggestion_dialog_fits_80_by_24() {
    let mut dialog = multi_tool_dialog();
    dialog.docker_available = true;
    dialog.structured_capable = true;
    dialog.available_profiles = vec!["default".to_string(), "work".to_string()];
    dialog.more_options = true;
    dialog.set_suggestion("Review PR 4562".to_string(), github_origin());
    dialog.error_message = Some(format!("{} end-of-error", "word ".repeat(36)));
    let all = rows_of(&mut dialog, 80, 24).join("\n");
    for label in [
        "From GitHub",
        "Profile",
        "Prompt:",
        "Title:",
        "Agent:",
        "Structured",
        "YOLO",
        "Worktree",
        "Sandbox",
        "Group",
        "Prompt from GitHub",
        "end-of-error",
    ] {
        assert!(all.contains(label), "{label}: {all}");
    }
}

#[test]
fn the_profile_row_sits_between_path_and_agent_while_more_options_is_folded() {
    for (description, height) in [(None, 1), (Some("Client work".to_string()), 2)] {
        let mut dialog = multi_tool_dialog();
        dialog.available_profiles = vec!["default".to_string(), "work".to_string()];
        dialog.profile_descriptions = vec![description, None];
        let rows = rows_of(&mut dialog, 100, 40);
        let row_of = |label: &str| rows.iter().position(|row| row.contains(label));
        let path = row_of("Path:").expect("Path row");
        assert_eq!(row_of("Profile:"), Some(path + 1), "{rows:#?}");
        assert_eq!(row_of("Agent:"), Some(path + 1 + height), "{rows:#?}");
    }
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

/// What a dialog launched with and the fold the user picked come back in the next one.
#[test]
#[serial_test::serial]
fn the_next_dialog_opens_on_the_last_launched_agent_and_the_chosen_fold() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let open = || {
        NewSessionDialog::new(
            AvailableTools::with_tools(&["claude", "codex"]),
            Vec::new(),
            "default",
            vec!["default".to_string()],
        )
    };
    let mut dialog = open();
    assert_eq!(dialog.selected_tool(), "claude");
    assert!(!dialog.more_options);
    // An error's unfold is not the user's choice.
    dialog.reveal(|f| f.group);
    dialog.remember_choices();
    assert!(!open().more_options);

    focus_more(&mut dialog);
    dialog.handle_key(key(KeyCode::Char(' ')));
    assert!(!dialog.more_options);
    dialog.handle_key(key(KeyCode::Char(' ')));
    let project = temp_home.path().to_string_lossy().to_string();
    dialog.remember_choices();
    remember_launch("codex", &project);
    let next = open();
    assert_eq!(next.selected_tool(), "codex");
    assert!(next.more_options);
    assert_eq!(next.focused_field, next.field_indices().path);
    let state = load_config().unwrap().unwrap().app_state;
    assert_eq!(state.new_session_last_path, Some(temp_home.path().into()));

    // A scratch launch sends no path and keeps the last project.
    remember_launch("codex", "");
    let state = load_config().unwrap().unwrap().app_state;
    assert_eq!(state.new_session_last_path, Some(temp_home.path().into()));
}

#[test]
fn path_seeds_from_a_repo_working_directory_else_the_last_project_else_nothing() {
    let cases = [
        (true, Some("/last"), Some("/cwd")),
        (false, Some("/last"), Some("/last")),
        (false, None, None),
        (true, None, Some("/cwd")),
    ];
    for (in_repo, last, want) in cases {
        let got = seed_path("/cwd".into(), in_repo, last.map(str::to_string));
        assert_eq!(got.as_deref(), want, "{in_repo} {last:?}");
    }
}

#[test]
fn recent_projects_list_sessions_by_last_use_then_registered_projects() {
    use crate::session::{Project, ProjectScope};
    use crate::time::{Duration, Timestamp};
    let now = Timestamp::now();
    let session = |path: &str, minutes_ago: i64, accessed: bool| {
        let mut inst = Instance::new("s", path);
        inst.created_at = now - Duration::minutes(minutes_ago);
        if accessed {
            inst.last_accessed_at = Some(now);
            inst.created_at = now - Duration::days(1);
        }
        inst
    };
    let mut worktree = session("/repo-wt", 5, false);
    worktree.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "b".into(),
        main_repo_path: "/repo".into(),
        managed_by_aoe: true,
        created_at: now,
        base_branch: None,
    });
    let mut scratch = session("/scratch", 0, false);
    scratch.scratch = true;
    // A workspace lists its repos, not its non-git wrapper.
    let mut workspace = session("/ws-wrapper", 45, false);
    workspace.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "b".into(),
        workspace_dir: "/ws-wrapper".into(),
        repos: vec![crate::session::WorkspaceRepo {
            name: "api".into(),
            source_path: "/api".into(),
            branch: "b".into(),
            worktree_path: "/ws-wrapper/api".into(),
            main_repo_path: "/api".into(),
            managed_by_aoe: true,
            branch_preexisting: false,
            base_branch: None,
            base_branch_override: None,
            diff_base_generation: 0,
        }],
        created_at: now,
        cleanup_on_delete: true,
    });
    let sessions = [
        session("/old", 60, false),
        workspace,
        worktree,
        session("/touched", 600, true),
        session("/repo", 30, false),
        scratch,
    ];
    let projects = [
        Project::new("old", "/old", ProjectScope::Global),
        Project::new("reg", "/registered", ProjectScope::Profile),
    ];

    let cases: [(&[Instance], &[Project], &[&str]); 3] = [
        (
            &sessions,
            &projects,
            &["/touched", "/repo", "/api", "/old", "/registered"],
        ),
        (&[], &projects, &["/old", "/registered"]),
        (&sessions, &[], &["/touched", "/repo", "/api", "/old"]),
    ];
    for (sessions, projects, want) in cases {
        let got = recent_projects(&recent_session_paths(sessions), projects);
        assert_eq!(got, want);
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

/// A registry error clears once the registry reads again, and nothing else does.
#[test]
#[serial_test::serial]
fn ctrl_p_clears_only_the_registry_error_once_it_reads_again() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let registry = crate::session::get_app_dir()
        .expect("app dir")
        .join("projects.json");
    fs::create_dir_all(registry.parent().expect("app dir")).expect("create app dir");

    let mut dialog = NewSessionDialog::new_with_tools(vec!["claude"], TEST_PATH.to_string());
    dialog.focused_field = dialog.path_field();

    fs::write(&registry, "{ not json").expect("break registry");
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert!(
        dialog
            .error_message
            .as_deref()
            .is_some_and(|e| e.contains("Could not load registered Projects")),
        "got {:?}",
        dialog.error_message
    );

    dialog.handle_key(key(KeyCode::Esc));
    fs::write(&registry, "[]").expect("fix registry");
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert_eq!(dialog.error_message, None);

    let unrelated = "Pick a project path before starting.".to_string();
    dialog.handle_key(key(KeyCode::Esc));
    dialog.error_message = Some(unrelated.clone());
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert_eq!(dialog.error_message, Some(unrelated.clone()));

    dialog.handle_key(key(KeyCode::Esc));
    fs::write(&registry, "{ not json").expect("break registry");
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    dialog.handle_key(key(KeyCode::Esc));
    dialog.error_message = Some(unrelated.clone());
    fs::write(&registry, "[]").expect("fix registry");
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    assert_eq!(dialog.error_message, Some(unrelated));
}

/// Where the dialog's frame sits: its top and bottom rows, by its rounded corners, and how many
/// boxes are drawn at all.
fn frame_rows(buf: &ratatui::buffer::Buffer) -> (usize, usize, usize) {
    let text = crate::tui::dialogs::test_render::text(buf);
    let rows: Vec<&str> = text.lines().collect();
    let tops: Vec<usize> = (0..rows.len()).filter(|&y| rows[y].contains('╭')).collect();
    let bottoms: Vec<usize> = (0..rows.len()).filter(|&y| rows[y].contains('╰')).collect();
    let boxes = text.matches('╭').count();
    (
        tops.first().copied().unwrap_or(usize::MAX),
        bottoms.last().copied().unwrap_or(usize::MAX),
        boxes,
    )
}

#[test]
fn each_picker_draws_inside_the_dialogs_own_frame() {
    let tree = tempfile::tempdir().expect("tree");
    // Longer than either frame leaves for the path on any host, so both Browse titles show it cut from the left.
    let leaf = "a-folder-name-long-enough-to-be-cut-from-the-left";
    let browsed = tree.path().join(leaf);
    for name in ["alpha", "beta", "gamma"] {
        fs::create_dir_all(browsed.join(name)).expect("subdir");
    }
    let root = browsed.display().to_string();
    let cut = (
        "Browse: ...".to_string(),
        leaf[leaf.len() - 20..].to_string(),
    );
    let whole = |title: &str| (title.to_string(), title.to_string());
    let many: Vec<String> = (1..=9).map(|n| format!("/projects/p{n}")).collect();
    // (case, worktree view, how the title after "›" starts and ends, open)
    type Open = Box<dyn Fn(&mut NewSessionDialog)>;
    let cases: Vec<(&str, bool, (String, String), Open)> = vec![
        ("recent", false, whole("Recent projects"), {
            let many = many.clone();
            Box::new(move |d| d.recent_picker.activate(many.clone()))
        }),
        ("browse", false, cut.clone(), {
            let root = root.clone();
            Box::new(move |d| d.dir_picker.activate(&root))
        }),
        (
            "group",
            false,
            whole("Select Group"),
            Box::new(|d| d.group_picker.activate(vec!["work".into(), "home".into()])),
        ),
        (
            "branch",
            true,
            whole("Select Branch"),
            Box::new(|d| d.branch_picker.activate(vec!["main".into(), "dev".into()])),
        ),
        (
            "projects",
            true,
            whole("Add registered project"),
            Box::new(|d| d.projects_picker.activate(vec!["aoe".into()])),
        ),
        ("worktree browse", true, cut.clone(), {
            let root = root.clone();
            Box::new(move |d| d.dir_picker.activate(&root))
        }),
    ];
    let mut failures = Vec::new();
    for (case, worktree, title, open) in &cases {
        let mut dialog = single_tool_dialog();
        dialog.worktree_config_mode = *worktree;
        let (form_top, form_bottom, _) = frame_rows(&draw(&mut dialog));
        open(&mut dialog);
        let buf = draw(&mut dialog);
        let text = crate::tui::dialogs::test_render::text(&buf);
        let (top, bottom, boxes) = frame_rows(&buf);
        let dialog_name = if *worktree {
            "Worktree Configuration"
        } else {
            "New Session"
        };
        let (starts, ends) = (
            format!(" {dialog_name} \u{203a} {}", title.0),
            format!("{} ", title.1),
        );
        let form_row = if *worktree {
            "Base Branch"
        } else {
            "More options"
        };
        let mut wrong = Vec::new();
        if boxes != 1 {
            wrong.push(format!("{boxes} boxes drawn"));
        }
        let row = text.lines().nth(top).unwrap_or_default();
        let titled = row
            .find(&starts)
            .is_some_and(|at| row[at + starts.len() - title.0.len()..].contains(&ends));
        if !titled {
            wrong.push(format!("top border lacks {starts:?} ... {ends:?}: {row}"));
        }
        if top != form_top {
            wrong.push(format!("top edge moved from row {form_top} to {top}"));
        }
        if bottom < form_bottom {
            wrong.push(format!("shorter than the form ({bottom} < {form_bottom})"));
        }
        if text.contains(form_row) {
            wrong.push(format!(
                "the form's {form_row:?} row shows behind the picker"
            ));
        }
        if !wrong.is_empty() {
            failures.push(format!("{case}: {}", wrong.join("; ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // Nine recent projects grow the short form downward to the picker's usual eight rows.
    let mut dialog = single_tool_dialog();
    let (form_top, form_bottom, _) = frame_rows(&draw(&mut dialog));
    dialog.recent_picker.activate(many.clone());
    let buf = draw(&mut dialog);
    let (top, bottom, _) = frame_rows(&buf);
    assert_eq!(top, form_top);
    assert!(bottom > form_bottom, "{bottom} <= {form_bottom}");
    let text = crate::tui::dialogs::test_render::text(&buf);
    let shown = many.iter().filter(|p| text.contains(p.as_str())).count();
    assert_eq!(shown, 8, "{text}");
}

#[test]
#[serial_test::serial]
fn esc_steps_back_from_browse_to_recent_to_the_form_in_one_box() {
    let temp_home = tempfile::tempdir().expect("temp home");
    let _home = crate::session::test_support::isolate_home(temp_home.path());
    let picked = temp_home.path().to_string_lossy().to_string();
    let mut dialog = NewSessionDialog::new_with_tools(vec!["claude"], TEST_PATH.to_string());
    dialog.set_recent_sessions(&[Instance::new("s", &picked)]);
    dialog.focused_field = dialog.path_field();
    let heading = |dialog: &mut NewSessionDialog| {
        let buf = draw(dialog);
        let (top, _, boxes) = frame_rows(&buf);
        let text = crate::tui::dialogs::test_render::text(&buf);
        let row = text.lines().nth(top).unwrap_or_default().to_string();
        (row, boxes)
    };
    dialog.handle_key(ctrl_key(KeyCode::Char('p')));
    let (row, boxes) = heading(&mut dialog);
    assert!(
        row.contains(" New Session \u{203a} Recent projects "),
        "{row}"
    );
    assert_eq!(boxes, 1);
    dialog.handle_key(key(KeyCode::Tab));
    let (row, boxes) = heading(&mut dialog);
    assert!(row.contains(" New Session \u{203a} Browse: "), "{row}");
    assert_eq!(boxes, 1);
    // The help replaces the entries in the same box.
    dialog.handle_key(key(KeyCode::Char('?')));
    let buf = draw(&mut dialog);
    assert_eq!(frame_rows(&buf).2, 1);
    find(&buf, "Go to parent directory");
    dialog.handle_key(key(KeyCode::Esc));
    dialog.handle_key(key(KeyCode::Esc));
    let (row, _) = heading(&mut dialog);
    assert!(
        row.contains(" New Session \u{203a} Recent projects "),
        "{row}"
    );
    dialog.handle_key(key(KeyCode::Esc));
    let (row, boxes) = heading(&mut dialog);
    assert!(
        row.contains(" New Session ") && !row.contains('\u{203a}'),
        "{row}"
    );
    assert_eq!(boxes, 1);
}

/// The frame's title keeps the picker's own name when room runs short: Browse's folder in a
/// terminal narrower than the form or under a path of wide characters, and at 30 columns, where the
/// dialog's name gives way, Browse's label and a list picker's whole name.
#[test]
fn picker_titles_keep_their_own_name_when_the_frame_is_short_of_room() {
    let tree = tempfile::tempdir().expect("tree");
    let browse = |leaf: &str| {
        let path = tree.path().join(leaf);
        fs::create_dir_all(path.join("alpha")).expect("subdir");
        path.display().to_string()
    };
    let ascii = "a-folder-name-long-enough-to-be-cut-from-the-left";
    // Double-width characters, which overflow a budget counted in characters.
    let wide = format!("{}-end", "\u{6587}".repeat(20));
    let (ascii_root, wide_root) = (browse(ascii), browse(&wide));
    type Open = Box<dyn Fn(&mut NewSessionDialog)>;
    let browse_at = |root: &str| -> Open {
        let root = root.to_string();
        Box::new(move |d| d.dir_picker.activate(&root))
    };
    // (terminal width, worktree view, open, what the title row must show)
    let mut cases: Vec<(u16, bool, Open, String)> = Vec::new();
    for width in [60u16, 70] {
        for worktree in [false, true] {
            let tail = format!("{} ", &ascii[ascii.len() - 20..]);
            cases.push((width, worktree, browse_at(&ascii_root), tail));
        }
    }
    for worktree in [false, true] {
        cases.push((100, worktree, browse_at(&wide_root), "-end ".into()));
    }
    cases.push((30, true, browse_at(&ascii_root), " Browse: ...".into()));
    cases.push((
        30,
        true,
        Box::new(|d| d.branch_picker.activate(vec!["main".into()])),
        " Select Branch ".into(),
    ));
    cases.push((
        30,
        true,
        Box::new(|d| d.projects_picker.activate(vec!["aoe".into()])),
        " Add registered project ".into(),
    ));
    let mut wrong = Vec::new();
    for (width, worktree, open, want) in &cases {
        let mut dialog = single_tool_dialog();
        dialog.worktree_config_mode = *worktree;
        open(&mut dialog);
        let buf = crate::tui::dialogs::test_render::draw(*width, 30, |f, theme| {
            dialog.render(f, f.area(), theme)
        });
        let text = crate::tui::dialogs::test_render::text(&buf);
        let row = text.lines().nth(frame_rows(&buf).0).unwrap_or_default();
        if !row.contains(want.as_str()) {
            wrong.push(format!(
                "{width} cols, worktree={worktree}, want {want:?}: {row:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "picker name cut off: {wrong:#?}");
}

/// The `?` help sizes the box itself, so every line shows when no entry is listed and the form is short.
#[test]
fn browse_help_shows_every_line_when_no_entry_is_listed() {
    let empty = tempfile::tempdir().expect("empty dir");
    let full = tempfile::tempdir().expect("dir");
    fs::create_dir(full.path().join("alpha")).expect("subdir");
    for (case, dir, filter) in [
        ("empty directory", empty.path(), ""),
        ("no match", full.path(), "zzz"),
    ] {
        let mut dialog = single_tool_dialog();
        dialog.dir_picker.activate(&dir.display().to_string());
        for c in filter.chars() {
            dialog.handle_key(key(KeyCode::Char(c)));
        }
        dialog.handle_key(key(KeyCode::Char('?')));
        let text = crate::tui::dialogs::test_render::text(&draw(&mut dialog));
        let hidden: Vec<&str> = ["Open directory", "Show dotfiles", "Cancel", "to close"]
            .into_iter()
            .filter(|line| !text.contains(line))
            .collect();
        assert!(hidden.is_empty(), "{case}: {hidden:?} hidden\n{text}");
    }
}
