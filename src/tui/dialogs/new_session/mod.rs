//! New session dialog

mod group_input;
mod path_input;
mod render;

#[cfg(test)]
mod tests;

use crate::plugin::PluginRegistry;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::sync::Arc;
use std::time::Instant;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::{cycle_focus, DialogResult};
use crate::containers;
use crate::session::config::profile_config::resolve_config_or_warn;
use crate::session::config::{load_config, update_app_state, DefaultTerminalMode, SandboxConfig};
#[cfg(test)]
use crate::session::Config;
use crate::session::Instance;
use crate::tmux::AvailableTools;
use crate::tui::components::hover::HoverState;
use crate::tui::components::{
    DirPicker, DirPickerResult, GroupGhostCompletion, ListPicker, ListPickerResult,
};
use path_input::PathGhostCompletion;

pub(super) struct FieldHelp {
    pub(super) name: &'static str,
    pub(super) description: &'static str,
}

pub(super) const HELP_DIALOG_WIDTH: u16 = 85;

// Field indices in the config overlays, shared by the key and mouse handlers.
const WT_NAME_FIELD: usize = 0;
const WT_NEW_BRANCH_FIELD: usize = 1;
const WT_BASE_BRANCH_FIELD: usize = 2;
const WT_EXTRA_REPOS_FIELD: usize = 3;
const WT_WORKSPACE_FIELD: usize = 4;
const SANDBOX_IMAGE_FIELD: usize = 0;
const SANDBOX_ENV_FIELD: usize = 1;
const SANDBOX_HOOK_ENV_FIELD: usize = 2;

pub(super) const FIELD_HELP: &[FieldHelp] = &[
    FieldHelp {
        name: "Prompt",
        description: "First message for the agent; Enter launches, Ctrl+O opens a multi-line editor",
    },
    FieldHelp {
        name: "Scratch",
        description: "Ctrl+T from any field: run in a fresh scratch dir (no project path needed)",
    },
    FieldHelp {
        name: "Path",
        description: "Working directory for the session",
    },
    FieldHelp {
        name: "Profile",
        description: "Settings profile for session defaults (Left/Right to cycle)",
    },
    FieldHelp {
        name: "Agent",
        description: "Which agent to run (1-9 to pick, Ctrl+P to configure command and extra args)",
    },
    FieldHelp {
        name: "Title",
        description: "Session name (auto-generates if empty)",
    },
    FieldHelp {
        name: "More options",
        description: "Space or Enter folds or unfolds the rows below; the choice is remembered",
    },
    FieldHelp {
        name: "Structured",
        description: "Render as a structured (ACP) transcript; runs under aoe serve",
    },
    FieldHelp {
        name: "YOLO Mode",
        description:
            "Skip permission prompts for autonomous operation (--dangerously-skip-permissions)",
    },
    FieldHelp {
        name: "Issue text",
        description: "Add the GitHub issue to the prompt. Not checked by AoE.",
    },
    FieldHelp {
        name: "AoE tools",
        description:
            "How far the session's aoe tools reach: inherit, own tree, whole profile or everything (Left/Right to cycle)",
    },
    FieldHelp {
        name: "Worktree",
        description:
            "Create a git worktree (Ctrl+P to configure name, branch mode, extra repos, and workspace)",
    },
    FieldHelp {
        name: "Sandbox",
        description: "Run session in a container for isolation (Ctrl+P to configure)",
    },
    FieldHelp {
        name: "Image",
        description: "Container image. Edit config.toml [sandbox] default_image to change default",
    },
    FieldHelp {
        name: "Environment",
        description: "Env vars: bare KEY passes host value, KEY=VALUE sets explicitly",
    },
    FieldHelp {
        name: "Host hook env",
        description: "Env for the host before_start hook only; never enters the container",
    },
    FieldHelp {
        name: "Group",
        description: "Optional grouping for organization (Ctrl+P to browse existing groups)",
    },
];

/// Where a prefilled prompt came from, shown above the form.
#[derive(Clone)]
pub struct PromptOrigin {
    pub provider: String,
    pub source_ref: String,
    pub reason: String,
    /// Untrusted provider text behind the prompt, shown in the Ctrl+O editor.
    pub source_text: Option<String>,
    /// Links the created Session to the suggestion; `None` for "Start another".
    pub suggestion: Option<crate::session::SuggestionOrigin>,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
pub struct NewSessionData {
    /// The Daemon's plugin revision this was accepted under, stamped at the first send.
    pub plugin_revision: Option<String>,
    pub profile: String,
    pub title: String,
    pub path: String,
    pub group: String,
    pub tool: String,
    pub worktree_enabled: bool,
    pub worktree_branch: Option<String>,
    pub create_new_branch: bool,
    /// Base for the new worktree branch, only read when `create_new_branch`.
    /// `None` falls back to the repository's default branch.
    pub base_branch: Option<String>,
    pub extra_repo_paths: Vec<String>,
    /// Create the worktree inside a workspace directory even with no extra repos.
    pub workspace: bool,
    pub sandbox: bool,
    pub sandbox_image: String,
    pub yolo_mode: bool,
    pub mcp_access: aoe_daemon_client::McpAccess,
    /// Container env: `KEY` passes through from the host, `KEY=VALUE` sets.
    pub extra_env: Vec<String>,
    /// Env for the host `before_start` hook only; never enters the container.
    pub hook_env: Vec<String>,
    pub extra_args: String,
    pub command_override: String,
    /// Provision a fresh `<app_dir>/scratch/<id>/` directory. Mutually
    /// exclusive with worktree mode.
    pub scratch: bool,
    pub fork_seed: Option<crate::session::ForkSeed>,
    /// The user typed `title` rather than leaving it empty or as suggested.
    pub title_typed: bool,
    /// Create in the structured (ACP) view instead of a tmux terminal. Only
    /// true for ACP-capable tools; `validate_structured_choice` enforces it.
    pub structured: bool,
    /// First turn typed into the agent once it is ready.
    pub initial_prompt: Option<String>,
    /// The prompt origin's source text, set only when the user ticked "Issue text".
    pub issue_text: Option<String>,
    pub suggestion: Option<crate::session::SuggestionOrigin>,
}

/// The one conversion from wizard output to builder input, so a new field
/// cannot be forwarded on `create_session` and dropped in `CreationPoller`.
/// `profile` is not carried: builders take it as a separate argument. Nor is
/// `structured`: both paths read it off `NewSessionData` and apply it after
/// the build via `builder::structured::apply_structured_choice`.
impl From<NewSessionData> for crate::session::builder::InstanceParams {
    fn from(data: NewSessionData) -> Self {
        Self {
            title: data.title,
            title_typed: data.title_typed,
            titled_by_prompt: false,
            path: data.path,
            group: data.group,
            tool: data.tool,
            worktree_enabled: data.worktree_enabled,
            worktree_branch: data.worktree_branch,
            create_new_branch: data.create_new_branch,
            base_branch: data.base_branch,
            sandbox: data.sandbox,
            sandbox_image: data.sandbox_image,
            yolo_mode: data.yolo_mode,
            extra_env: data.extra_env,
            before_start_hook_env: data.hook_env,
            extra_args: data.extra_args,
            command_override: data.command_override,
            extra_repo_paths: data.extra_repo_paths,
            workspace: data.workspace,
            // The dialog collects one base for the whole session; per-repo
            // bases are a CLI and web-wizard input.
            repo_base_branches: Vec::new(),
            scratch: data.scratch,
            fork_seed: data.fork_seed,
            generated_name: false,
            no_submodules: false,
            tie_workdir_to_name: false,
            worktree_path_id: None,
            session_id: None,
        }
    }
}

/// Everything a confirmation stands for, with empty fields resolved as the Daemon does.
#[derive(PartialEq)]
struct EffectiveLaunch {
    tool: String,
    /// Yolo, sandbox, fork leaving it, worktree, workspace, structured view.
    toggles: [bool; 6],
    weaker: [bool; 4],
    command: String,
    args: String,
    sandbox: Option<(String, Vec<String>)>,
    /// What the agent's plugin declares for a Terminal launch.
    declared: Option<Declared>,
    /// The structured view adapter that would be spawned.
    adapter: Option<Adapter>,
}

/// The command, launch, hooks, trust and, when sandboxed, mounts a plugin declares for an agent.
type Declared = (
    Option<String>,
    Option<aoe_plugin_api::agent_integration::AgentLaunchDeclaration>,
    Option<aoe_plugin_api::agent_integration::AgentHooksDeclaration>,
    Option<aoe_plugin_api::agent_integration::AgentTrustDeclaration>,
    Option<Vec<aoe_plugin_api::agent_integration::AgentSandboxMount>>,
);

/// The spawned agent, its command, and the whole plugin row the Daemon launches it from.
type Adapter = (
    String,
    Result<Option<crate::acp::AgentSpec>, String>,
    Option<crate::acp::resolved_agent::ResolvedAcpAgent>,
);

/// The config values last prefilled. A field still holding its one follows a refresh.
#[derive(Default)]
struct Prefill {
    command: String,
    extra_args: String,
    image: String,
    workspace: bool,
}

fn follow(input: &mut Input, prefill: &mut String, next: String) {
    if input.value() == prefill.as_str() && *prefill != next {
        *input = Input::new(next.clone());
        *prefill = next;
    }
}

pub struct NewSessionDialog {
    prefill: Prefill,
    pub(super) profile: String,
    pub(super) available_profiles: Vec<String>,
    /// Short descriptions in lockstep with `available_profiles`, shown as
    /// helper text under the profile name.
    pub(super) profile_descriptions: Vec<Option<String>>,
    pub(super) profile_index: usize,
    pub(super) title: Input,
    pub(super) path: Input,
    pub(super) group: Input,
    pub(super) tool_index: usize,
    pub(super) focused_field: usize,
    /// More options is unfolded, showing the rows after it.
    pub(super) more_options: bool,
    /// The rows as last drawn.
    drawn_fields: Option<FieldIndices>,
    /// The fold the user picked here, which the next dialog opens with.
    more_options_choice: Option<bool>,
    /// The agent last launched from this dialog, preselected unless the project names its own.
    last_tool: Option<String>,
    tools: AvailableTools,
    pub(super) available_tools: Vec<String>,
    /// Featured agents whose plugin is not installed; shown, never selectable.
    pub(super) missing_plugin_agents: Vec<crate::plugin::agent_integration::AgentPluginOffer>,
    /// Set by a direct tool choice, so a later path pick keeps the user's choice.
    pub(super) tool_dirty: bool,
    pub(super) worktree_enabled: bool,
    /// Set by a direct worktree toggle, so a later path pick keeps the user's choice.
    pub(super) worktree_dirty: bool,
    /// Set by a direct sandbox toggle, so a later path pick keeps the user's choice.
    pub(super) sandbox_dirty: bool,
    /// The project registry could not be read for the form's path, so its sandbox and worktree
    /// defaults are unknown and submission waits for a successful lookup.
    pub(super) overrides_unresolved: bool,
    /// The path key the overrides were last read for successfully, which an unreadable registry
    /// does not invalidate.
    pub(super) overrides_resolved_for: Option<String>,
    pub(super) worktree_branch: Input,
    pub(super) create_new_branch: bool,
    /// Base branch input in the worktree config overlay; empty means the
    /// repo default.
    pub(super) base_branch: Input,
    pub(super) sandbox_enabled: bool,
    pub(super) sandbox_required: bool,
    pub(super) sandbox_image: Input,
    pub(super) docker_available: bool,
    pub(super) yolo_mode: bool,
    pub(super) yolo_mode_default: bool,
    /// The Yolo the person set on its row, kept when the form picks the agent for them.
    pub(super) yolo_choice: Option<bool>,
    pub(super) mcp_access: aoe_daemon_client::McpAccess,
    /// Append `prompt_origin.source_text` to the first turn at launch; off by default.
    pub(super) issue_text_enabled: bool,
    pub(super) structured_enabled: bool,
    /// Configured opening state (`acp.structured_view`), re-applied
    /// when a tool change makes the structured view available again.
    pub(super) structured_default: bool,
    /// The user's own toggle choice, restored instead of the configured
    /// default after passing through a tool that cannot back a structured session.
    pub(super) structured_choice: Option<bool>,
    /// Whether the selected tool can back a structured session, recomputed on
    /// every tool or profile change. Gates the Structured field's visibility
    /// like `has_yolo` / `has_sandbox`.
    pub(super) structured_capable: bool,
    /// The profile's custom-agent maps, which decide whether a custom tool always
    /// runs in Yolo mode in the chosen view.
    pub(super) agent_acp_cmd: std::collections::HashMap<String, String>,
    pub(super) agent_detect_as: std::collections::HashMap<String, String>,
    pub(super) custom_agents: std::collections::HashMap<String, String>,
    pub(super) agent_command_override: std::collections::HashMap<String, String>,
    pub(super) workspace_repos: Vec<String>,
    /// Workspace toggle in the worktree overlay; extra repos force a workspace regardless.
    pub(super) workspace: bool,
    pub(super) workspace_repos_expanded: bool,
    pub(super) workspace_repo_selected_index: usize,
    pub(super) workspace_repo_editing_input: Option<Input>,
    pub(super) workspace_repo_adding_new: bool,
    pub(super) workspace_repo_ghost: Option<path_input::PathGhostCompletion>,
    pub(super) workspace_repo_dir_picker_active: bool,
    pub(super) worktree_config_mode: bool,
    /// Focused field within the worktree config overlay, one of the `WT_*` consts.
    pub(super) worktree_config_focused_field: usize,
    /// Session env: `KEY` passes through, `KEY=VALUE` sets.
    pub(super) extra_env: Vec<String>,
    /// Inherited env is shown for review but only submitted as a per-session
    /// override once the user edits the list.
    pub(super) extra_env_overridden: bool,
    pub(super) env_list_expanded: bool,
    pub(super) env_selected_index: usize,
    pub(super) env_editing_input: Option<Input>,
    pub(super) env_adding_new: bool,
    pub(super) hook_env: HookEnvList,
    pub(super) inherited_settings: Vec<(String, String)>,
    pub(super) sandbox_config_mode: bool,
    pub(super) sandbox_focused_field: usize,
    pub(super) tool_config_mode: bool,
    pub(super) tool_config_focused_field: usize,
    pub(super) extra_args: Input,
    pub(super) command_override: Input,
    pub(super) existing_groups: Vec<String>,
    pub(super) group_picker: ListPicker,
    pub(super) branch_picker: ListPicker,
    /// Registered-project picker, opened from the workspace repos list with
    /// Ctrl+R; a selection appends its path.
    pub(super) projects_picker: ListPicker,
    /// Projects as of picker activation, parallel to its display list, to map
    /// the chosen name back to a path.
    pub(super) available_projects: Vec<crate::session::Project>,
    /// Ctrl+P on Path: recent session paths, then registered projects; Tab browses instead.
    pub(super) recent_picker: ListPicker,
    /// Project paths of the existing sessions, most recently used first.
    pub(super) recent_sessions: Vec<String>,
    /// The directory browser was opened from `recent_picker`, so Esc returns there.
    pub(super) browsing_from_recent: bool,
    pub(super) dir_picker: DirPicker,
    pub(super) error_message: Option<String>,
    /// Shown while the Daemon answers the companion extension offer.
    pub(super) waiting_message: Option<String>,
    /// The registry load failure shown in `error_message`, so a later successful load clears only it.
    registry_error: Option<String>,
    pub(super) show_help: bool,
    pub(super) path_invalid_flash_until: Option<Instant>,
    /// Ghost text completion for the path field (fish-shell style).
    path_ghost: Option<PathGhostCompletion>,
    /// Ghost text completion for the group field (fish-shell style).
    group_ghost: Option<GroupGhostCompletion>,
    /// Inline confirm for creating a missing directory; the bool is the
    /// Yes/No selection.
    pub(super) confirm_create_dir: Option<bool>,
    /// A Structured view fork runs on the host although this path's sessions start sandboxed.
    fork_leaves_sandbox: bool,
    /// The agent of the sandboxed session this fork copies, whose sandbox it keeps.
    fork_source_sandboxed: Option<String>,
    /// Inline confirm for that, with the Yes/No selection.
    pub(super) confirm_host_fork: Option<bool>,
    /// What would have launched when the user was last asked, or submitted.
    confirmed_launch: Option<EffectiveLaunch>,
    /// The plugin registry the form was last built from, which a reload replaces before the
    /// form hears of it.
    form_registry: Arc<PluginRegistry>,
    /// The ACP agent the Daemon gives a Structured fork from its source.
    fork_agent_name: Option<String>,
    /// The protections the user asked for or was shown: sandbox, worktree, Yolo off,
    /// Structured view. Only the user's own input lowers one.
    pub(super) wanted: [bool; 4],
    /// Of `wanted`, what the picked agent forces off and so is not asked about.
    accepted: [bool; 4],
    /// The picked agent a refresh no longer found: still listed, refused on submit.
    pub(super) unavailable_agent: Option<String>,
    /// The path at the last refresh, which may not reseed the agent.
    tool_held_path: Option<String>,
    /// Skips the path canonicalize/exists checks on submit: the server
    /// provisions the scratch directory. Mutually exclusive with worktree mode.
    pub(super) scratch: bool,
    pub(super) fork_seed: Option<crate::session::ForkSeed>,
    /// The title the dialog was opened with, which the user did not type.
    pub(super) suggested_title: String,
    /// First turn for the agent; `prompt_origin` is set only for a suggestion.
    prompt: Input,
    prompt_origin: Option<PromptOrigin>,
    /// The prompt editor overlay, opened by Ctrl+O; it shows `prompt_origin.source_text` above the prompt.
    pub(super) prompt_editor: bool,
    /// No project to open on, or a suggestion left it unresolved: submit waits for the user to
    /// pick one.
    path_required: bool,
    /// `(focused_field_index, rect)` per main-form field, repopulated every
    /// frame and empty while an overlay is up, so a click during one cannot
    /// snap focus to the field that used to sit there.
    pub(super) focusable_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Rects keyed by `sandbox_focused_field`, only while that overlay is up.
    pub(super) sandbox_config_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Rects keyed by `tool_config_focused_field`.
    pub(super) tool_config_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Rects keyed by `worktree_config_focused_field`.
    pub(super) worktree_config_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// Entry rows of the expanded, idle editable list in the open overlay,
    /// keyed by entry index.
    pub(super) list_entry_rects: Vec<(usize, ratatui::layout::Rect)>,
    /// `[y]es` / `[N]o` of the open inline confirm, keyed by the choice.
    pub(super) confirm_create_rects: Vec<(bool, ratatui::layout::Rect)>,
    /// Rows the pointer can highlight on the visible panel, rebuilt per frame.
    pub(super) hover_rects: Vec<ratatui::layout::Rect>,
    pub(super) hover: HoverState,
}

/// Editor state for the host-hook-only env list.
#[derive(Default)]
pub(super) struct HookEnvList {
    pub(super) entries: Vec<String>,
    pub(super) expanded: bool,
    pub(super) selected_index: usize,
    pub(super) editing_input: Option<Input>,
    pub(super) adding_new: bool,
}

/// Key handling shared by the editable lists.
fn handle_editable_list_key(
    key: KeyEvent,
    items: &mut Vec<String>,
    expanded: &mut bool,
    selected_index: &mut usize,
    editing_input: &mut Option<Input>,
    adding_new: &mut bool,
    validate: impl Fn(&str, &[String]) -> bool,
) -> DialogResult<NewSessionData> {
    if let Some(ref mut input) = editing_input {
        match key.code {
            KeyCode::Enter => {
                let value = input.value().trim().to_string();
                if validate(&value, items) {
                    if *adding_new {
                        items.push(value);
                        *selected_index = items.len().saturating_sub(1);
                    } else if *selected_index < items.len() {
                        items[*selected_index] = value;
                    }
                }
                *editing_input = None;
                *adding_new = false;
                return DialogResult::Continue;
            }
            KeyCode::Esc => {
                *editing_input = None;
                *adding_new = false;
                return DialogResult::Continue;
            }
            _ => {
                input.handle_event(&crossterm::event::Event::Key(key));
                return DialogResult::Continue;
            }
        }
    }

    match key.code {
        KeyCode::Esc => {
            *expanded = false;
            DialogResult::Continue
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if *selected_index > 0 {
                *selected_index -= 1;
            }
            DialogResult::Continue
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if *selected_index < items.len().saturating_sub(1) {
                *selected_index += 1;
            }
            DialogResult::Continue
        }
        KeyCode::Char('a') => {
            *editing_input = Some(Input::default());
            *adding_new = true;
            DialogResult::Continue
        }
        KeyCode::Char('d') => {
            if !items.is_empty() && *selected_index < items.len() {
                items.remove(*selected_index);
                if *selected_index > 0 && *selected_index >= items.len() {
                    *selected_index = items.len().saturating_sub(1);
                }
            }
            DialogResult::Continue
        }
        KeyCode::Enter => {
            if !items.is_empty() && *selected_index < items.len() {
                let current = items[*selected_index].clone();
                *editing_input = Some(Input::new(current));
                *adding_new = false;
            }
            DialogResult::Continue
        }
        _ => DialogResult::Continue,
    }
}

/// The registered project's overrides for a typed `path`; `~` is expanded the way submit does.
/// An unreadable registry is an error, so a broken file never reads as "no overrides".
fn project_overrides(
    profile: &str,
    path: &str,
) -> anyhow::Result<Option<crate::session::ProjectOverrides>> {
    let expanded = path_input::expand_tilde(path.trim());
    Ok(crate::session::projects::find_by_canonical_path_strict(
        profile,
        std::path::Path::new(&expanded),
    )?
    .map(|p| p.overrides))
}

/// Key identifying a typed path the way the registry lookup does.
fn path_key(path: &str) -> String {
    crate::session::projects::canonical_key(path_input::expand_tilde(path.trim()))
}

/// What the registry says about the form's project.
enum ProjectOverridesLookup {
    Known(Option<crate::session::ProjectOverrides>),
    /// The registry could not be read, so the project's overrides are not known.
    Unknown,
}

const OVERRIDES_UNRESOLVED_ERROR: &str = "Could not load this project's settings, so its sandbox and worktree defaults are unknown. Re-enter the path to retry.";

/// The view the TUI dialog opens on, where `acp.structured_view = auto` means
/// terminal view.
fn starts_structured_in_tui(config: &crate::session::Config, tool: &str) -> bool {
    use crate::session::config::AutoView;
    config.acp.starts_structured_for(tool, AutoView::Terminal)
}

/// Whether `tool` can back a structured-view (ACP) session, judged against
/// the resolved config.
fn compute_structured_capable(tool: &str, config: &crate::session::Config) -> bool {
    // Shared with `session_switch_view_target`.
    config.acp.structured_view.is_offered()
        && crate::session::builder::structured::tool_acp_capable(
            tool,
            config,
            &crate::acp::AgentRegistry::with_defaults(),
        )
}

/// Build label/value pairs for non-default inherited sandbox settings.
fn build_inherited_settings(sandbox: &SandboxConfig) -> Vec<(String, String)> {
    let mut settings = Vec::new();
    if sandbox.mount_ssh {
        settings.push(("Mount SSH".to_string(), "yes".to_string()));
    }
    if !sandbox.extra_volumes.is_empty() {
        settings.push((
            "Extra Volumes".to_string(),
            format!("{} items", sandbox.extra_volumes.len()),
        ));
    }
    if !sandbox.volume_ignores.is_empty() {
        settings.push((
            "Volume Ignores".to_string(),
            format!("{} items", sandbox.volume_ignores.len()),
        ));
    }
    if let Some(ref cpu) = sandbox.cpu_limit {
        settings.push(("CPU Limit".to_string(), cpu.clone()));
    }
    if let Some(ref mem) = sandbox.memory_limit {
        settings.push(("Memory Limit".to_string(), mem.clone()));
    }
    if sandbox.default_terminal_mode == DefaultTerminalMode::Container {
        settings.push(("Terminal Mode".to_string(), "container".to_string()));
    }
    settings
}

/// Saves the agent and project of a launch the Daemon accepted, for the next dialog to open on.
/// A scratch launch has an empty path and keeps the last project.
pub fn remember_launch(tool: &str, path: &str) {
    let result = update_app_state(|state| {
        state.new_session_last_tool = Some(tool.to_string());
        if let Some(path) = (!path.is_empty())
            .then(|| std::path::absolute(path).ok())
            .flatten()
        {
            state.new_session_last_path = Some(path);
        }
    });
    if let Err(e) = result {
        tracing::warn!(target: "tui.dialog", "Failed to save New Session choices: {e}");
    }
}

fn profile_default_tool(profile: &str) -> Option<String> {
    crate::session::load_profile_config(profile)
        .ok()?
        .default_tool()
        .map(str::to_string)
}

/// The first of `candidates` that is installed, else the first tool.
fn first_available(available: &[String], candidates: [Option<&str>; 4]) -> usize {
    candidates
        .into_iter()
        .flatten()
        .find_map(|tool| available.iter().position(|t| t == tool))
        .unwrap_or(0)
}

/// Row index per main-form field, resolved by
/// [`NewSessionDialog::field_indices`].
pub(super) struct FieldIndices {
    pub prompt: usize,
    pub path: usize,
    pub tool: usize,
    pub title: usize,
    pub issue_text: usize,
    pub more: usize,
    pub profile: usize,
    pub structured: usize,
    pub yolo: usize,
    pub mcp_access: usize,
    pub worktree: usize,
    pub sandbox: usize,
    pub group: usize,
    /// One past the last focusable row, where Tab wraps.
    pub count: usize,
}

impl FieldIndices {
    /// Stands in for a field the current layout hides.
    pub const ABSENT: usize = usize::MAX;

    /// Where the row at `index` in the `before` layout sits now, or `None` if it is hidden.
    fn follow(&self, before: &FieldIndices, index: usize) -> Option<usize> {
        [
            (before.prompt, self.prompt),
            (before.path, self.path),
            (before.tool, self.tool),
            (before.title, self.title),
            (before.issue_text, self.issue_text),
            (before.more, self.more),
            (before.profile, self.profile),
            (before.structured, self.structured),
            (before.yolo, self.yolo),
            (before.mcp_access, self.mcp_access),
            (before.worktree, self.worktree),
            (before.sandbox, self.sandbox),
            (before.group, self.group),
        ]
        .into_iter()
        .find(|(old, _)| *old == index)
        .map(|(_, new)| new)
        .filter(|new| *new != Self::ABSENT)
    }
}

/// The rows that offer the plugins for missing agents: whole offers only, up to `max_rows`.
pub(super) fn missing_agent_rows<'a>(
    offers: impl IntoIterator<Item = &'a crate::plugin::agent_integration::AgentPluginOffer>,
    width: usize,
    max_rows: usize,
) -> Vec<String> {
    let mut rows = Vec::new();
    for offer in offers {
        let wrapped = super::info::wrap_to_width(
            &format!("  {}: needs {}", offer.agent, offer.install_command),
            width,
        );
        if rows.len() + wrapped.len() > max_rows {
            break;
        }
        rows.extend(wrapped);
    }
    rows
}

pub(super) fn missing_plugin_agents() -> Vec<crate::plugin::agent_integration::AgentPluginOffer> {
    crate::plugin::featured::FeaturedIndex::load()
        .map(|featured| {
            crate::plugin::agent_integration::missing_plugin_agents(
                &crate::plugin::registry(),
                &featured,
            )
        })
        .unwrap_or_default()
}

impl NewSessionDialog {
    pub fn new(
        tools: AvailableTools,
        existing_groups: Vec<String>,
        profile: &str,
        available_profiles: Vec<String>,
    ) -> Self {
        // state.toml alone, so a broken config.toml does not drop the remembered choices.
        let app_state = crate::session::config::AppStateConfig::load().unwrap_or_default();
        let cwd = std::env::current_dir().unwrap_or_default();
        let last_path = app_state
            .new_session_last_path
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().to_string());
        let seeded = seed_path(
            cwd.to_string_lossy().to_string(),
            crate::git::is_in_work_tree(&cwd),
            last_path,
        );
        let path_required = seeded.is_none();
        let current_dir = seeded.unwrap_or_default();

        let docker_available = containers::get_container_runtime().is_available();

        let config = if path_required {
            resolve_config_or_warn(profile)
        } else {
            crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                profile,
                std::path::Path::new(&current_dir),
            )
        };

        let available_tools = tools.for_session(&config.session).into_list();

        let (initial_overrides, overrides_unresolved, overrides_resolved_for) = if path_required {
            (None, false, None)
        } else {
            match project_overrides(profile, &current_dir) {
                Ok(overrides) => (overrides, false, Some(path_key(&current_dir))),
                Err(e) => {
                    tracing::warn!("Failed to read the project registry: {e}");
                    (None, true, None)
                }
            }
        };
        let last_tool = app_state.new_session_last_tool;
        let tool_index = first_available(
            &available_tools,
            [
                initial_overrides
                    .as_ref()
                    .and_then(|o| o.default_tool.as_deref()),
                profile_default_tool(profile).as_deref(),
                last_tool.as_deref(),
                config.session.default_tool.as_deref(),
            ],
        );

        let sandbox_enabled = config.sandbox.required
            || docker_available
                && initial_overrides
                    .as_ref()
                    .and_then(|o| o.sandbox_enabled)
                    .unwrap_or(config.sandbox.enabled_by_default);
        let worktree_enabled = initial_overrides
            .and_then(|o| o.worktree_enabled)
            .unwrap_or(config.worktree.enabled);
        let yolo_mode = config.session.yolo_mode_default;

        let selected_tool = available_tools
            .get(tool_index)
            .map(|s| s.as_str())
            .unwrap_or("");
        let extra_args_value = config
            .session
            .agent_extra_args
            .get(selected_tool)
            .cloned()
            .unwrap_or_default();
        let command_override_value = config.session.resolve_tool_command(selected_tool);
        let structured_capable = compute_structured_capable(selected_tool, &config);
        let structured_default = starts_structured_in_tui(&config, selected_tool);

        let (extra_env, inherited_settings) = if sandbox_enabled {
            let inherited = build_inherited_settings(&config.sandbox);
            (config.sandbox.environment.clone(), inherited)
        } else {
            (Vec::new(), Vec::new())
        };

        let profile_index = available_profiles
            .iter()
            .position(|p| p == profile)
            .unwrap_or(0);

        // A corrupted profile config degrades to None rather than breaking
        // the picker.
        let profile_descriptions = available_profiles
            .iter()
            .map(|name| {
                crate::session::load_profile_config(name)
                    .ok()
                    .and_then(|c| c.description)
            })
            .collect();

        let mut dialog = Self {
            prefill: Prefill {
                command: command_override_value.clone(),
                extra_args: extra_args_value.clone(),
                image: config.sandbox.effective_image(),
                workspace: config.worktree.workspace_by_default,
            },
            profile: profile.to_string(),
            available_profiles,
            profile_descriptions,
            profile_index,
            title: Input::default(),
            path: Input::new(current_dir),
            group: Input::default(),
            tool_index,
            focused_field: 0,
            more_options: app_state.new_session_more_options.unwrap_or(false),
            more_options_choice: None,
            drawn_fields: None,
            last_tool,
            tools,
            available_tools,
            missing_plugin_agents: missing_plugin_agents(),
            existing_groups,
            group_picker: ListPicker::new("Select Group"),
            branch_picker: ListPicker::new("Select Branch"),
            projects_picker: ListPicker::new("Add registered project"),
            available_projects: Vec::new(),
            recent_picker: recent_picker(),
            recent_sessions: Vec::new(),
            browsing_from_recent: false,
            dir_picker: DirPicker::new(),
            worktree_enabled,
            workspace: config.worktree.workspace_by_default,
            tool_dirty: false,
            worktree_dirty: false,
            sandbox_dirty: false,
            overrides_unresolved,
            overrides_resolved_for,
            worktree_branch: Input::default(),
            create_new_branch: true,
            base_branch: Input::default(),
            workspace_repos: Vec::new(),
            workspace_repos_expanded: false,
            workspace_repo_selected_index: 0,
            workspace_repo_editing_input: None,
            workspace_repo_adding_new: false,
            workspace_repo_ghost: None,
            workspace_repo_dir_picker_active: false,
            worktree_config_mode: false,
            worktree_config_focused_field: 0,
            sandbox_enabled,
            sandbox_required: config.sandbox.required,
            sandbox_image: Input::new(config.sandbox.effective_image()),
            docker_available,
            yolo_mode,
            yolo_mode_default: yolo_mode,
            yolo_choice: None,
            mcp_access: aoe_daemon_client::McpAccess::Inherit,
            issue_text_enabled: false,
            structured_enabled: structured_capable && structured_default,
            structured_default,
            structured_choice: None,
            structured_capable,
            agent_acp_cmd: config.session.agent_acp_cmd.clone(),
            agent_detect_as: config.session.agent_detect_as.clone(),
            custom_agents: config.session.custom_agents.clone(),
            agent_command_override: config.session.agent_command_override.clone(),
            extra_env,
            extra_env_overridden: false,
            env_list_expanded: false,
            env_selected_index: 0,
            env_editing_input: None,
            env_adding_new: false,
            hook_env: HookEnvList::default(),
            inherited_settings,
            sandbox_config_mode: false,
            sandbox_focused_field: 0,
            tool_config_mode: false,
            tool_config_focused_field: 0,
            extra_args: Input::new(extra_args_value),
            command_override: Input::new(command_override_value),
            error_message: None,
            waiting_message: None,
            registry_error: None,
            show_help: false,
            path_invalid_flash_until: None,
            path_ghost: None,
            group_ghost: None,
            confirm_create_dir: None,
            fork_leaves_sandbox: false,
            fork_source_sandboxed: None,
            confirm_host_fork: None,
            confirmed_launch: None,
            form_registry: crate::plugin::registry(),
            fork_agent_name: None,
            wanted: Default::default(),
            accepted: Default::default(),
            unavailable_agent: None,
            tool_held_path: None,
            scratch: false,
            fork_seed: None,
            suggested_title: String::new(),
            prompt: Input::default(),
            prompt_origin: None,
            prompt_editor: false,
            path_required,
            focusable_rects: Vec::new(),
            sandbox_config_rects: Vec::new(),
            tool_config_rects: Vec::new(),
            worktree_config_rects: Vec::new(),
            list_entry_rects: Vec::new(),
            confirm_create_rects: Vec::new(),
            hover_rects: Vec::new(),
            hover: HoverState::default(),
        };
        if dialog.selected_tool_host_only() {
            dialog.set_sandbox_enabled(false);
            dialog.worktree_enabled = false;
        }
        dialog.apply_structured_default();
        dialog.reset_yolo();
        dialog.wanted = dialog.protections();
        dialog
    }

    pub fn set_path(&mut self, path: String) {
        self.path = Input::new(path);
        if !self.extra_env_overridden {
            self.reload_config_defaults();
        } else {
            let config = self.resolve_config_for_path(self.selected_profile());
            self.refresh_path_agent_config(&config);
        }
        self.wanted = self.protections();
    }

    /// Leaves the path empty and focused until the user picks a project.
    pub fn require_path(&mut self) {
        self.path = Input::new(String::new());
        self.path_required = true;
        self.focused_field = self.path_field();
    }

    pub fn set_group(&mut self, group: String) {
        self.group = Input::new(group);
    }

    #[cfg(test)]
    pub fn title_focused(&self) -> bool {
        self.focused_field == self.field_indices().title
    }

    pub fn focus_title(&mut self) {
        self.focused_field = self.field_indices().title;
    }

    pub fn set_title(&mut self, title: String) {
        self.title = Input::new(title.clone());
        self.suggested_title = title;
    }

    /// Applies a preset's rows, each only as far as this form allows. Call after `set_tool`.
    pub fn set_preset(
        &mut self,
        structured: Option<bool>,
        worktree: bool,
        sandbox: bool,
        yolo: bool,
    ) {
        if let Some(structured) = structured.filter(|_| self.structured_capable) {
            self.set_structured(structured);
        }
        if !self.selected_tool_host_only() {
            self.worktree_enabled = worktree;
            if sandbox && self.docker_available {
                self.set_sandbox_enabled(true);
                self.sandbox_dirty = true;
            }
        }
        if yolo {
            self.yolo_mode = true;
            self.yolo_choice = Some(true);
        }
        self.wanted = self.protections();
    }

    /// Prefill the extra repos of a worktree Session; they are sent only while worktree mode is on.
    pub fn set_extra_repos(&mut self, paths: Vec<String>) {
        self.workspace_repos_expanded = !paths.is_empty();
        self.workspace_repos = paths;
    }

    /// Set the first turn a plugin proposed, edited with Ctrl+O.
    pub fn set_suggestion(&mut self, prompt: String, origin: PromptOrigin) {
        self.prompt = Input::new(prompt);
        self.prompt_origin = Some(origin);
        // The Prompt row lands above Path, so a Path still to pick keeps the focus.
        if self.path_required && self.path.value().trim().is_empty() {
            self.focused_field = self.path_field();
        }
    }

    pub fn set_fork_from(&mut self, seed: crate::session::ForkSeed) {
        self.fork_seed = Some(seed);
        if self.terminal_fork() {
            self.structured_capable = false;
        } else {
            self.fork_leaves_sandbox = self.sandbox_enabled && !self.sandbox_required;
            self.set_sandbox_enabled(false);
            self.seed_defaults_for_path();
        }
        self.apply_structured_default();
        self.reset_yolo();
        self.wanted = self.protections();
    }

    /// Call after [`Self::set_fork_from`] for a sandboxed source whose sandbox the fork keeps.
    pub fn keep_fork_sandboxed(&mut self) {
        self.fork_source_sandboxed = Some(self.selected_tool().to_string());
        self.leave_worktree_off_for_terminal_fork();
        // Without a runtime the Sandbox row is hidden, so a Terminal view fork could never
        // be turned back to the host.
        if !self.terminal_fork() || self.docker_available {
            self.fork_leaves_sandbox = false;
            self.sandbox_dirty = true;
            self.set_sandbox_enabled(true);
        }
        self.wanted = self.protections();
    }

    pub fn set_fork_agent_name(&mut self, agent_name: Option<String>) {
        self.fork_agent_name = agent_name;
    }

    /// The conversation belongs to the source's folder, so the Daemon refuses this fork in a
    /// worktree, which the config may turn on.
    fn leave_worktree_off_for_terminal_fork(&mut self) {
        if self.terminal_fork() {
            self.worktree_enabled = false;
            self.worktree_dirty = true;
        }
    }

    /// The Daemon fills in the source's image and env here, and refuses a request with its own.
    fn takes_source_sandbox(&self) -> bool {
        self.terminal_fork()
            && self.sandbox_enabled
            && self.fork_source_sandboxed.as_deref() == Some(self.selected_tool())
    }

    /// A terminal fork resumes through the agent CLI; a structured child would
    /// ignore the seed and start empty, so the Structured field is hidden.
    fn terminal_fork(&self) -> bool {
        matches!(
            self.fork_seed,
            Some(crate::session::ForkSeed::Terminal { .. })
        )
    }

    /// A structured fork seeds the child through the ACP `session/fork` handshake; a
    /// terminal child would carry the parent's ACP id without that handshake, so the
    /// view follows the seed whatever the configured default.
    pub(super) fn structured_fork(&self) -> bool {
        matches!(
            self.fork_seed,
            Some(crate::session::ForkSeed::Structured { .. })
        )
    }

    /// Takes a fresh detection while open, keeping the picked agent and what was typed for it.
    /// True when what was last confirmed would now launch differently, so it is stale.
    pub(crate) fn refresh_available_tools(&mut self, tools: AvailableTools) -> bool {
        let shown = std::mem::replace(&mut self.form_registry, crate::plugin::registry());
        // The registry already changed, so only the drawn layout knows the focused row.
        let before = self.drawn_fields.take();
        let before = before.unwrap_or_else(|| self.field_indices());
        let selected = self.selected_tool().to_string();
        let profile = self.selected_profile().to_string();
        let config = self.resolve_config_for_path(&profile);
        let mut available = tools.for_session(&config.session).into_list();
        // A refresh never switches agent: a vanished one stays where it was.
        self.unavailable_agent =
            (!selected.is_empty() && !available.contains(&selected)).then(|| selected.clone());
        if let Some(gone) = &self.unavailable_agent {
            available.insert(self.tool_index.min(available.len()), gone.clone());
        }
        self.available_tools = available;
        self.tools = tools;
        self.missing_plugin_agents = missing_plugin_agents();
        if let Some(index) = self.available_tools.iter().position(|t| *t == selected) {
            self.tool_index = index;
            // Held only over a path already applied, or for a vanished agent.
            let path = path_key(self.path.value());
            let hold = self.unavailable_agent.is_some()
                || self.overrides_resolved_for.as_ref() == Some(&path);
            self.tool_held_path = hold.then_some(path);
            self.reload_tool_view(&config, &selected);
            if self.unavailable_agent.is_none() {
                let session = &config.session;
                let args = session.agent_extra_args.get(&selected).cloned();
                follow(
                    &mut self.extra_args,
                    &mut self.prefill.extra_args,
                    args.unwrap_or_default(),
                );
                follow(
                    &mut self.command_override,
                    &mut self.prefill.command,
                    session.resolve_tool_command(&selected),
                );
            }
        } else {
            // Nothing was picked yet.
            self.tool_index = 0;
            self.reload_tool_config();
            self.seed_defaults_for_path();
            self.drop_host_only_toggles();
        }
        follow(
            &mut self.sandbox_image,
            &mut self.prefill.image,
            config.sandbox.effective_image(),
        );
        if self.workspace == self.prefill.workspace {
            self.workspace = config.worktree.workspace_by_default;
            self.prefill.workspace = self.workspace;
        }
        self.yolo_mode_default = config.session.yolo_mode_default;
        self.reset_yolo();
        self.follow_focus(&before);
        self.restore_wanted_toggles();
        if self.wanted[2] && !self.selected_tool_always_yolo() {
            self.yolo_mode = false;
        }
        if self.wanted[3] && self.structured_capable {
            self.structured_enabled = true;
        }
        let forced = self.forced();
        self.accepted = std::array::from_fn(|i| self.accepted[i] && forced[i]);
        let changed = self.confirmed_launch.is_some() && self.unavailable_agent.is_some()
            || self.launch_moved(&shown);
        if changed {
            self.confirmed_launch = None;
            if self.confirm_create_dir.take().is_some() | self.confirm_host_fork.take().is_some() {
                self.interrupt_submit();
            }
        }
        changed
    }

    /// The protections of what would launch now, in the order of `wanted`.
    fn protections(&self) -> [bool; 4] {
        let host_only = self.selected_tool_host_only();
        [
            // A Terminal view fork's sandbox can be turned off; a Structured one's cannot.
            self.structured_fork() && self.fork_source_sandboxed.is_some()
                || self.sandbox_enabled && (!host_only || self.sandbox_required),
            self.worktree_enabled && !self.scratch && !host_only,
            !(self.effective_yolo() || self.selected_tool_always_yolo()),
            self.structured_enabled && self.structured_capable,
        ]
    }

    /// Where the launch protects less than the user asked for.
    pub(super) fn weaker(&self) -> [bool; 4] {
        let launch = self.protections();
        std::array::from_fn(|i| self.wanted[i] && !launch[i] && !self.accepted[i])
    }

    /// Opens the question for a weaker launch. Every submit passes here.
    fn asks_about_weaker(&mut self) -> bool {
        // Covers every prompt from here on, and whatever HomeView asks about the data.
        self.confirmed_launch = Some(self.effective_launch());
        let asks = self.weaker() != [false; 4];
        if asks {
            self.confirm_host_fork = Some(false);
        }
        asks
    }

    /// What the selected agent keeps off whatever the toggles say, in the order of `wanted`.
    fn forced(&self) -> [bool; 4] {
        let host_only = self.selected_tool_host_only();
        [
            host_only,
            host_only,
            self.selected_tool_always_yolo(),
            !self.structured_capable,
        ]
    }

    /// Records what the user's input changed. A change the agent forced is not theirs.
    fn note_input(&mut self, before: [bool; 4]) {
        let (after, forced) = (self.protections(), self.forced());
        self.wanted =
            std::array::from_fn(|i| after[i] || self.wanted[i] && (forced[i] || !before[i]));
    }

    /// Puts back a sandbox or worktree an agent had forced off.
    fn restore_wanted_toggles(&mut self) {
        if self.selected_tool_host_only() {
            return;
        }
        if self.wanted[0] && !self.sandbox_enabled && !self.structured_fork() {
            // A typed environment is still here, and loading the defaults would drop it.
            if self.extra_env_overridden {
                self.sandbox_enabled = true;
            } else {
                self.set_sandbox_enabled(true);
            }
        }
        self.worktree_enabled |= self.wanted[1] && !self.scratch;
    }

    /// Whether a create would now launch something the form did not show or the user did not
    /// accept. HomeView asks this where every creation passes.
    pub(crate) fn launch_is_stale(&self) -> bool {
        self.launch_moved(&self.form_registry)
    }

    /// `shown` is the registry the form was built from when the launch was accepted.
    fn launch_moved(&self, shown: &Arc<PluginRegistry>) -> bool {
        self.confirmed_launch.as_ref().is_some_and(|confirmed| {
            let now = crate::plugin::registry();
            let moved = !Arc::ptr_eq(shown, &now) && {
                let config = self.resolve_config_for_path(self.selected_profile());
                self.plugin_rows(&config, shown) != self.plugin_rows(&config, &now)
            };
            moved || *confirmed != self.effective_launch()
        })
    }

    /// The part of the launch that `plugins` decides.
    fn plugin_rows(
        &self,
        config: &crate::session::Config,
        plugins: &Arc<PluginRegistry>,
    ) -> (Option<Declared>, Option<Adapter>) {
        let structured = self.structured_enabled && self.structured_capable;
        // A sandbox container reads the declaration in either view.
        (
            (!structured || self.sandbox_enabled)
                .then(|| self.declared_rows(plugins))
                .flatten(),
            structured.then(|| self.adapter(config, plugins)),
        )
    }

    fn declared_rows(&self, plugins: &Arc<PluginRegistry>) -> Option<Declared> {
        let agent = self.declared_agent_in(plugins.clone())?;
        let entry = agent.contribution();
        Some((
            entry.command.clone(),
            entry.launch.clone(),
            entry.hooks.clone(),
            entry.trust.clone(),
            (self.sandbox_enabled
                && crate::session::config::container_config::sandbox_mounts_apply(entry))
            .then(|| entry.sandbox_mounts.clone()),
        ))
    }

    /// The structured view adapter `plugins` would spawn.
    fn adapter(&self, config: &crate::session::Config, plugins: &PluginRegistry) -> Adapter {
        let session = &config.session;
        let registry = crate::acp::agent_registry::AgentRegistry::with_snapshot(plugins);
        let picked = crate::acp::pick_acp_agent_name(
            &registry,
            session,
            &config.acp,
            self.selected_tool(),
            self.fork_agent_name.as_deref(),
        );
        let spec = registry
            .resolve_spec(&picked, session)
            .map(|spec| spec.map(|spec| spec.spec));
        let row = registry.launched_row(&picked, session).cloned();
        (picked, spec, row)
    }

    fn effective_launch(&self) -> EffectiveLaunch {
        let config = self.resolve_config_for_path(self.selected_profile());
        let session = &config.session;
        let tool = self.selected_tool().to_string();
        let structured = self.structured_enabled && self.structured_capable;
        let or = |typed: &Input, default: String| match typed.value().trim() {
            "" => default,
            typed => typed.to_string(),
        };
        let sandbox = self.sandbox_enabled.then(|| {
            let env = if self.extra_env_overridden {
                &self.extra_env
            } else {
                &config.sandbox.environment
            };
            (
                or(&self.sandbox_image, config.sandbox.effective_image()),
                env.clone(),
            )
        });
        let (declared, adapter) = self.plugin_rows(&config, &crate::plugin::registry());
        EffectiveLaunch {
            weaker: self.weaker(),
            toggles: [
                self.effective_yolo(),
                self.sandbox_enabled,
                self.fork_leaves_sandbox,
                self.worktree_enabled,
                self.worktree_enabled && self.workspace_effective(),
                structured,
            ],
            command: or(&self.command_override, session.launch_command_for(&tool)),
            args: or(
                &self.extra_args,
                session
                    .agent_extra_args
                    .get(&tool)
                    .cloned()
                    .unwrap_or_default(),
            ),
            sandbox,
            declared,
            adapter,
            tool,
        }
    }

    /// An agent refresh drops whatever waited on an answer, so it is asked again.
    pub(crate) fn interrupt_submit(&mut self) {
        let gone = self.unavailable_agent.as_deref() == Some(self.selected_tool());
        let retry = if gone {
            ""
        } else {
            " Press Enter to try again."
        };
        self.refuse_submit(format!(
            "The agent setup changed, so no session was created.{retry}"
        ));
    }

    /// Keep the entered values and allow another submit after the refusal.
    pub(crate) fn refuse_submit(&mut self, reason: impl Into<String>) {
        self.waiting_message = None;
        self.error_message = Some(reason.into());
    }

    /// Preselect a tool by name. No-op when the tool is not available.
    pub fn set_tool(&mut self, tool: &str) {
        if let Some(index) = self.available_tools.iter().position(|t| t == tool) {
            self.pick_tool(index);
        }
    }

    /// Opens a fork on its source agent. A missing one is listed and refused, never replaced.
    pub fn set_source_tool(&mut self, tool: &str) {
        if !self.available_tools.iter().any(|t| t == tool) {
            self.available_tools.push(tool.to_string());
            self.unavailable_agent = Some(tool.to_string());
        }
        self.set_tool(tool);
    }

    /// Choose a tool the caller owns, so later path picks leave it alone. Yolo starts over
    /// from the default for a different tool.
    fn pick_tool(&mut self, index: usize) {
        self.tool_dirty = true;
        let switches = self.switches_tool(index);
        if switches {
            self.yolo_choice = None;
        }
        self.select_tool_index(index);
        if switches {
            // Picking an agent accepts what it launches with. What it forces off stays
            // recorded, so passing through it does not lower the next one.
            let launch = self.protections();
            self.accepted = self.forced();
            self.wanted = std::array::from_fn(|i| launch[i] || self.wanted[i] && self.accepted[i]);
        }
    }

    /// Whether selecting `index` changes the tool. A structured fork runs its parent's agent:
    /// the daemon refuses another.
    fn switches_tool(&self, index: usize) -> bool {
        index != self.tool_index && !self.structured_fork()
    }

    /// Switch tools and reset the per-tool YOLO, sandbox and Ctrl+P fields; YOLO keeps a choice
    /// made on its row. Reselecting the current tool keeps the user's edits.
    fn select_tool_index(&mut self, index: usize) {
        if !self.switches_tool(index) {
            return;
        }
        self.tool_index = index;
        self.accepted = Default::default();
        self.drop_host_only_toggles();
        self.reload_tool_config();
        self.reset_yolo();
        self.restore_wanted_toggles();
    }

    /// A host-only agent hides the sandbox and worktree rows, so neither may stay on.
    fn drop_host_only_toggles(&mut self) {
        if self.selected_tool_host_only() {
            self.sandbox_enabled = self.sandbox_required;
            self.worktree_enabled = false;
            self.worktree_branch.reset();
        }
    }

    fn reset_yolo(&mut self) {
        self.yolo_mode = self.yolo_choice.unwrap_or(self.yolo_mode_default) || self.yolo_locked();
    }

    /// The agent always runs in Yolo mode in the chosen view.
    fn yolo_locked(&self) -> bool {
        self.selected_tool_always_yolo()
            && (self.structured_enabled || self.selected_declared_agent().is_none())
    }

    fn effective_yolo(&self) -> bool {
        self.yolo_mode || self.yolo_locked()
    }

    fn step_mcp_access(&mut self, forward: bool) {
        use aoe_daemon_client::McpAccess::{Full, Inherit, Profile, Tree};
        self.mcp_access = match (self.mcp_access, forward) {
            (Inherit, true) | (Profile, false) => Tree,
            (Tree, true) | (Full, false) => Profile,
            (Profile, true) => Full,
            (Full, true) | (Tree, false) => Inherit,
            (Inherit, false) => Full,
        };
    }

    fn toggle_yolo(&mut self) {
        self.yolo_mode = !self.yolo_mode;
        self.yolo_choice = Some(self.yolo_mode);
    }

    /// The Yolo choice resets only when the view moves the session onto or off an
    /// always-Yolo agent.
    fn set_structured(&mut self, enabled: bool) {
        if !enabled && self.structured_fork() {
            return;
        }
        let was_locked = self.selected_tool_always_yolo();
        self.structured_enabled = enabled;
        self.structured_choice = Some(enabled);
        if self.selected_tool_always_yolo() != was_locked {
            self.reset_yolo();
        }
    }

    /// Carry a session's agent, view and sandbox, each only as far as this form allows.
    /// Yolo stays a choice made for each new session.
    pub fn inherit_session(&mut self, source: &crate::session::Instance) {
        if !self.available_tools.contains(&source.tool) {
            return;
        }
        self.set_tool(&source.tool);
        self.inherit_modes(source.is_structured(), source.is_sandboxed());
    }

    fn inherit_modes(&mut self, structured: bool, sandboxed: bool) {
        if self.structured_capable {
            self.set_structured(structured);
        }
        if sandboxed && self.docker_available && !self.selected_tool_host_only() {
            self.set_sandbox_enabled(true);
            self.sandbox_dirty = true;
        }
        self.wanted = self.protections();
    }

    fn toggle_sandbox(&mut self) {
        if self.sandbox_required {
            self.error_message = Some("Required by sandbox.required in config.toml.".into());
            return;
        }
        self.set_sandbox_enabled(!self.sandbox_enabled);
        self.sandbox_dirty = true;
    }

    /// Switch the sandbox, loading or dropping the environment that goes with it.
    fn set_sandbox_enabled(&mut self, enabled: bool) {
        let enabled = enabled || (self.sandbox_required && !self.structured_fork());
        self.sandbox_enabled = enabled;
        if enabled {
            let config = self.resolve_config_for_path(&self.profile);
            self.extra_env = config.sandbox.environment.clone();
            self.inherited_settings = build_inherited_settings(&config.sandbox);
            self.extra_env_overridden = false;
        } else {
            self.extra_env.clear();
            self.extra_env_overridden = false;
            self.env_list_expanded = false;
            self.env_editing_input = None;
            self.hook_env = HookEnvList::default();
            self.inherited_settings.clear();
            self.sandbox_config_mode = false;
        }
    }

    #[cfg(test)]
    pub fn path_value(&self) -> &str {
        self.path.value()
    }

    #[cfg(test)]
    pub fn group_value(&self) -> &str {
        self.group.value()
    }

    #[cfg(test)]
    pub fn yolo_value(&self) -> bool {
        self.yolo_mode
    }

    /// The view the session would be created in.
    #[cfg(test)]
    pub fn structured_value(&self) -> bool {
        self.structured_enabled && self.structured_capable
    }

    #[cfg(test)]
    pub fn profile_value(&self) -> &str {
        self.selected_profile()
    }

    #[cfg(test)]
    pub fn fork_seed(&self) -> Option<&crate::session::ForkSeed> {
        self.fork_seed.as_ref()
    }

    /// Re-seed the Structured toggle after the selected tool changes: an
    /// incapable tool forces it off, and a capable one restores the user's
    /// choice or else the configured default.
    fn apply_structured_default(&mut self) {
        self.structured_enabled = self.structured_capable
            && (self.structured_fork()
                || self.structured_choice.unwrap_or(self.structured_default));
    }

    /// The test constructors skip config resolution, so capability is opted
    /// into per test.
    #[cfg(test)]
    pub(super) fn set_structured_capable(&mut self, capable: bool) {
        self.structured_capable = capable;
        if !capable {
            self.structured_enabled = false;
        }
    }

    /// Whether a typed prompt would go unsent: the Daemon types a first prompt only
    /// into a terminal agent that launches its own program, never a custom command,
    /// a shell or an override.
    pub(super) fn prompt_undeliverable(&self) -> bool {
        let issue_blank = self.sent_issue_text().is_none_or(|t| t.trim().is_empty());
        if (self.structured_enabled && self.structured_capable)
            || (self.prompt.value().trim().is_empty() && issue_blank)
        {
            return false;
        }
        // The dialog's config for its profile and path, not the probe's: no disk read per frame.
        let config = crate::session::config::SessionConfig {
            custom_agents: self.custom_agents.clone(),
            agent_command_override: self.agent_command_override.clone(),
            ..Default::default()
        };
        let mut probe = crate::session::Instance::new("", "/");
        probe.tool = self.selected_tool().to_string();
        // An empty field launches the configured command, as `apply_agent_launch_config` does.
        probe.command = match self.command_override.value().trim() {
            "" => config.resolve_tool_command(&probe.tool),
            set => set.to_string(),
        };
        let declared = probe.declared_agent_in(&config);
        probe.expects_shell_with(declared.as_ref())
            || !probe.launches_agent_itself_with(|| declared)
    }

    pub fn selected_tool(&self) -> &str {
        self.available_tools
            .get(self.tool_index)
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    /// Show or clear the waiting line while the Daemon answers the extension offer.
    pub(crate) fn set_waiting_message(&mut self, message: Option<&str>) {
        self.waiting_message = message.map(str::to_owned);
    }

    /// Advance dialog timers (spinner and transient highlights).
    /// Returns true when visual state changed and the UI should redraw.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some(until) = self.path_invalid_flash_until {
            if Instant::now() >= until {
                self.path_invalid_flash_until = None;
                changed = true;
            }
        }

        changed
    }

    pub(super) fn selected_profile(&self) -> &str {
        &self.available_profiles[self.profile_index]
    }

    /// Description of the selected profile, `None` when unset or the index is
    /// somehow out of bounds.
    pub(super) fn selected_profile_description(&self) -> Option<&str> {
        self.profile_descriptions
            .get(self.profile_index)
            .and_then(|d| d.as_deref())
    }

    pub(super) fn has_profile_selection(&self) -> bool {
        self.available_profiles.len() > 1
    }

    /// Only the tool, worktree and sandbox defaults follow a picked or typed path, so other edits
    /// survive. A direct choice keeps its value.
    fn seed_defaults_for_path(&mut self) {
        if self.scratch {
            return;
        }
        let profile = self.selected_profile().to_string();
        let config = self.resolve_config_for_path(&profile);
        self.refresh_path_agent_config(&config);
        // Unknown overrides leave the tool and toggles alone: a guess could pick the wrong agent
        // or disable a sandbox the project asks for.
        let ProjectOverridesLookup::Known(overrides) = self.resolve_overrides(&profile) else {
            return;
        };
        let path = path_key(self.path.value());
        self.tool_held_path.take_if(|held| *held != path);
        if !self.tool_dirty && self.tool_held_path.is_none() {
            // Falls back the way construction does, rather than keeping the agent of the project
            // this path replaced.
            let index = self.default_tool_index(
                overrides.as_ref().and_then(|o| o.default_tool.as_deref()),
                profile_default_tool(&profile).as_deref(),
                &config,
            );
            self.select_tool_index(index);
        }
        let host_only = self.selected_tool_host_only();
        if !self.worktree_dirty {
            let on = overrides
                .as_ref()
                .and_then(|o| o.worktree_enabled)
                .unwrap_or(config.worktree.enabled);
            self.worktree_enabled = on && !host_only;
        }
        self.seed_sandbox(&config, overrides.and_then(|o| o.sandbox_enabled));
    }

    /// The registered project's overrides for the form's path. An unreadable registry leaves them
    /// unknown: a resolution already held for this very path stands, any other path blocks
    /// submission until a lookup succeeds. A scratch session has no project.
    fn resolve_overrides(&mut self, profile: &str) -> ProjectOverridesLookup {
        if self.scratch || self.path.value().trim().is_empty() {
            return ProjectOverridesLookup::Known(None);
        }
        match project_overrides(profile, self.path.value()) {
            Ok(overrides) => {
                self.overrides_unresolved = false;
                self.overrides_resolved_for = Some(path_key(self.path.value()));
                ProjectOverridesLookup::Known(overrides)
            }
            Err(e) => {
                tracing::warn!("Failed to read the project registry: {e}");
                if self.overrides_resolved_for.as_deref()
                    != Some(path_key(self.path.value()).as_str())
                {
                    self.overrides_unresolved = true;
                }
                ProjectOverridesLookup::Unknown
            }
        }
    }

    /// Whether submission must wait because the project's defaults could not be resolved. Retries
    /// the lookup first, so fixing the registry and submitting again recovers.
    fn submission_blocked_by_unresolved_overrides(&mut self) -> bool {
        if self.scratch || !self.overrides_unresolved {
            return false;
        }
        self.seed_defaults_for_path();
        if self.overrides_unresolved {
            self.error_message = Some(OVERRIDES_UNRESOLVED_ERROR.to_string());
            return true;
        }
        false
    }

    /// Seeds the sandbox toggle unless the user, or an inherited session, already chose it. A scratch
    /// session belongs to no project, so it passes no override and takes the resolved default.
    fn seed_sandbox(&mut self, config: &crate::session::Config, overridden: Option<bool>) {
        self.sandbox_required = config.sandbox.required;
        if self.sandbox_dirty && !self.sandbox_required {
            return;
        }
        let on = self.sandbox_required
            || overridden.unwrap_or(config.sandbox.enabled_by_default)
                && self.docker_available
                && !self.selected_tool_host_only();
        if self.structured_fork() {
            // With the sandbox required, the Daemon refuses a host fork and names the setting.
            self.fork_leaves_sandbox =
                on && !self.sandbox_required && self.fork_source_sandboxed.is_none();
            return;
        }
        if on != self.sandbox_enabled {
            self.set_sandbox_enabled(on);
        }
    }

    fn resolve_config_for_path(&self, profile: &str) -> crate::session::Config {
        let path = if self.scratch {
            String::new()
        } else {
            path_input::expand_tilde(self.path.value().trim())
        };
        if path.is_empty() {
            resolve_config_or_warn(profile)
        } else {
            crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                profile,
                std::path::Path::new(&path),
            )
        }
    }

    /// A path's repo config changes the agent only through `agent_detect_as`. When it does,
    /// re-read whether the agent can run structured and re-check the Yolo lock.
    fn refresh_path_agent_config(&mut self, config: &crate::session::Config) {
        if config.session.agent_detect_as == self.agent_detect_as
            && config.session.custom_agents == self.custom_agents
            && config.session.agent_command_override == self.agent_command_override
        {
            return;
        }
        let was_locked = self.selected_tool_always_yolo();
        let before = self.field_indices();
        self.agent_detect_as = config.session.agent_detect_as.clone();
        self.custom_agents = config.session.custom_agents.clone();
        self.agent_command_override = config.session.agent_command_override.clone();
        self.structured_capable =
            !self.terminal_fork() && compute_structured_capable(self.selected_tool(), config);
        self.apply_structured_default();
        if self.selected_tool_always_yolo() != was_locked {
            self.reset_yolo();
        }
        self.follow_focus(&before);
    }

    /// Rows above focus can appear or vanish, so keep focus on its row, or its slot if hidden.
    fn follow_focus(&mut self, before: &FieldIndices) {
        let after = self.field_indices();
        self.focused_field = after
            .follow(before, self.focused_field)
            .unwrap_or(self.focused_field.min(after.count - 1));
    }

    fn refresh_inherited_sandbox_settings(&mut self) {
        if !self.sandbox_enabled || self.extra_env_overridden {
            return;
        }
        let config = self.resolve_config_for_path(&self.profile);
        self.extra_env = config.sandbox.environment.clone();
        self.inherited_settings = build_inherited_settings(&config.sandbox);
    }

    fn selected_tool_always_yolo(&self) -> bool {
        let view = if self.structured_enabled {
            crate::session::View::Structured
        } else {
            crate::session::View::Terminal
        };
        let agent = self.selected_declared_agent();
        crate::plugin::agent_integration::runs_always_yolo(
            agent
                .as_ref()
                .and_then(|agent| agent.contribution().launch.as_ref()),
            self.selected_tool(),
            view,
            &self.agent_acp_cmd,
            &self.agent_detect_as,
        )
    }

    fn selected_tool_host_only(&self) -> bool {
        let tool_name = self.selected_tool();
        crate::agents::get_agent(tool_name).is_some_and(|a| a.host_only)
            || self.selected_declared_agent().is_some_and(|agent| {
                agent
                    .contribution()
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.host_only)
            })
    }

    fn selected_declared_agent(&self) -> Option<crate::plugin::agent_integration::DeclaredAgent> {
        self.declared_agent_in(crate::plugin::registry())
    }

    fn declared_agent_in(
        &self,
        plugins: Arc<PluginRegistry>,
    ) -> Option<crate::plugin::agent_integration::DeclaredAgent> {
        let tool = self.selected_tool();
        if self
            .agent_command_override
            .get(tool)
            .is_some_and(|command| !command.trim().is_empty())
        {
            return None;
        }
        crate::plugin::agent_integration::declared_agent(
            plugins,
            tool,
            self.custom_agents
                .iter()
                .filter(|(_, command)| !command.trim().is_empty())
                .map(|(name, _)| name.as_str()),
        )
    }

    /// Which main-form row each field occupies. The layout is dynamic: folded More options
    /// hides every row after it, a lone profile or tool hides its cycler, a host-only agent
    /// drops the sandbox and worktree rows, and a non-ACP tool drops the structured toggle.
    /// Hidden fields get [`FieldIndices::ABSENT`], which no focus index can
    /// equal, so callers compare without special-casing.
    pub(super) fn field_indices(&self) -> FieldIndices {
        let is_host_only = self.selected_tool_host_only();
        let open = self.more_options;
        let mut next = 0;
        let mut take = |present: bool| {
            if !present {
                return FieldIndices::ABSENT;
            }
            let index = next;
            next += 1;
            index
        };
        FieldIndices {
            prompt: take(self.has_prompt()),
            path: take(true),
            profile: take(self.has_profile_selection()),
            tool: take(self.available_tools.len() > 1),
            title: take(true),
            issue_text: take(self.has_issue_text()),
            more: take(true),
            structured: take(open && self.structured_capable),
            yolo: take(open && !self.selected_tool_always_yolo()),
            mcp_access: take(open),
            worktree: take(open && !is_host_only),
            sandbox: take(
                open && !self.structured_fork()
                    && (self.sandbox_required || (self.docker_available && !is_host_only)),
            ),
            group: take(open),
            count: next,
        }
    }

    /// The agent the form starts on: the project's own, then the profile's own `default_tool`,
    /// then the one last launched here, then the configured default.
    fn default_tool_index(
        &self,
        project_tool: Option<&str>,
        profile_tool: Option<&str>,
        config: &crate::session::Config,
    ) -> usize {
        first_available(
            &self.available_tools,
            [
                project_tool,
                profile_tool,
                self.last_tool.as_deref(),
                config.session.default_tool.as_deref(),
            ],
        )
    }

    /// What the folded rows would launch with that a glance at the form would miss: the view
    /// when it differs from the configured one, and every option that is on or filled in.
    pub(super) fn folded_summary(&self) -> String {
        let group = self.group.value().trim();
        let view = (self.structured_capable && self.structured_enabled != self.structured_default)
            .then_some(if self.structured_enabled {
                "structured view"
            } else {
                "terminal view"
            });
        let host_only = self.selected_tool_host_only();
        [
            view.map(str::to_string),
            self.effective_yolo().then(|| "yolo on".to_string()),
            (self.worktree_enabled && !self.scratch && !host_only)
                .then(|| "worktree on".to_string()),
            (self.sandbox_enabled && !host_only).then(|| "sandbox on".to_string()),
            (!group.is_empty()).then(|| format!("group {group}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Fold or unfold More options as the user asked, remembered for the next dialog.
    fn set_more_options(&mut self, open: bool) {
        self.more_options = open;
        self.more_options_choice = Some(open);
    }

    /// Saves the fold picked here for the next dialog.
    pub fn remember_choices(&self) {
        let Some(open) = self.more_options_choice else {
            return;
        };
        if let Err(e) = update_app_state(|state| state.new_session_more_options = Some(open)) {
            tracing::warn!(target: "tui.dialog", "Failed to save New Session choices: {e}");
        }
    }

    /// Unfolds More options to show the row an error blames, without changing the remembered fold.
    fn reveal(&mut self, field: impl Fn(&FieldIndices) -> usize) {
        self.more_options = true;
        let index = field(&self.field_indices());
        if index != FieldIndices::ABSENT {
            self.focused_field = index;
        }
    }

    /// Only a suggestion brings a first prompt; a plain session takes its ask once running.
    pub(super) fn has_prompt(&self) -> bool {
        self.prompt_origin.is_some()
    }

    /// The issue text the launch sends: the suggestion's source text, when its row is on.
    fn sent_issue_text(&self) -> Option<&str> {
        self.prompt_origin
            .as_ref()
            .and_then(|origin| origin.source_text.as_deref())
            .filter(|_| self.issue_text_enabled)
    }

    /// The Issue text row exists only for a suggestion that carries source text.
    fn has_issue_text(&self) -> bool {
        self.prompt_origin
            .as_ref()
            .is_some_and(|origin| origin.source_text.is_some())
    }

    fn path_field(&self) -> usize {
        self.field_indices().path
    }

    /// Re-resolve defaults on a profile change, preserving what the user
    /// typed (title, path, group, worktree).
    fn reload_config_defaults(&mut self) {
        let before = self.field_indices();
        self.error_message = None;
        self.confirm_create_dir = None;
        self.unavailable_agent = None;
        self.tool_held_path = None;
        let profile = self.selected_profile().to_string();
        self.profile = profile.clone();
        let config = self.resolve_config_for_path(&profile);
        self.available_tools = self.tools.for_session(&config.session).into_list();
        self.agent_acp_cmd = config.session.agent_acp_cmd.clone();
        self.agent_detect_as = config.session.agent_detect_as.clone();
        self.custom_agents = config.session.custom_agents.clone();
        self.agent_command_override = config.session.agent_command_override.clone();

        // Each profile has its own registry, so an earlier resolution says nothing about this one. A
        // scratch session belongs to no project, so a retained path's overrides do not apply.
        self.overrides_resolved_for = None;
        let overrides = match self.resolve_overrides(&profile) {
            ProjectOverridesLookup::Known(overrides) => overrides,
            ProjectOverridesLookup::Unknown => None,
        };
        self.tool_index = self.default_tool_index(
            overrides.as_ref().and_then(|o| o.default_tool.as_deref()),
            profile_default_tool(&profile).as_deref(),
            &config,
        );

        self.yolo_mode_default = config.session.yolo_mode_default;
        self.yolo_mode = self.yolo_mode_default;
        self.yolo_choice = None;
        self.sandbox_required = config.sandbox.required;
        self.sandbox_enabled = self.sandbox_required
            || self.docker_available
                && overrides
                    .as_ref()
                    .and_then(|o| o.sandbox_enabled)
                    .unwrap_or(config.sandbox.enabled_by_default)
                && !self.selected_tool_host_only();
        self.worktree_enabled = overrides
            .and_then(|o| o.worktree_enabled)
            .unwrap_or(config.worktree.enabled)
            && !self.selected_tool_host_only();
        self.workspace = config.worktree.workspace_by_default;
        self.tool_dirty = false;
        self.worktree_dirty = false;
        self.sandbox_dirty = false;
        if self.fork_source_sandboxed.is_some() && !self.selected_tool_host_only() {
            if self.docker_available || !self.terminal_fork() {
                self.sandbox_enabled = true;
                self.sandbox_dirty = true;
            }
            self.leave_worktree_off_for_terminal_fork();
        }

        self.sandbox_image = Input::new(config.sandbox.effective_image());
        self.prefill.image = config.sandbox.effective_image();
        self.prefill.workspace = config.worktree.workspace_by_default;

        if self.sandbox_enabled {
            self.extra_env = config.sandbox.environment.clone();
            self.inherited_settings = build_inherited_settings(&config.sandbox);
        } else {
            self.extra_env.clear();
            self.inherited_settings.clear();
        }
        self.extra_env_overridden = false;

        let selected_tool = self.selected_tool().to_string();
        self.prefill_tool_config(&config, &selected_tool);
        self.structured_capable =
            !self.terminal_fork() && compute_structured_capable(&selected_tool, &config);
        // Each Agent can carry its own default view, so switch tools switches it.
        self.structured_default = starts_structured_in_tui(&config, &selected_tool);
        self.apply_structured_default();
        self.reset_yolo();
        self.tool_config_mode = false;
        self.tool_config_focused_field = 0;

        self.env_list_expanded = false;
        self.env_editing_input = None;
        self.hook_env = HookEnvList::default();
        self.sandbox_config_mode = false;
        self.sandbox_focused_field = 0;
        self.worktree_config_mode = false;
        self.worktree_config_focused_field = 0;

        self.follow_focus(&before);
    }

    #[cfg(test)]
    pub(super) fn new_with_config(tools: Vec<&str>, path: String, config: Config) -> Self {
        let listed = AvailableTools::with_tools(&tools);
        let tools: Vec<String> = tools.iter().map(|s| s.to_string()).collect();
        let tool_index = if let Some(ref default_tool) = config.session.default_tool {
            tools.iter().position(|t| t == default_tool).unwrap_or(0)
        } else {
            0
        };

        Self {
            profile: "default".to_string(),
            available_profiles: vec!["default".to_string()],
            profile_descriptions: vec![None],
            profile_index: 0,
            title: Input::default(),
            path: Input::new(path),
            group: Input::default(),
            tool_index,
            focused_field: 0,
            more_options: false,
            more_options_choice: None,
            drawn_fields: None,
            last_tool: None,
            tools: listed,
            available_tools: tools,
            missing_plugin_agents: Vec::new(),
            existing_groups: Vec::new(),
            group_picker: ListPicker::new("Select Group"),
            branch_picker: ListPicker::new("Select Branch"),
            projects_picker: ListPicker::new("Add registered project"),
            available_projects: Vec::new(),
            recent_picker: recent_picker(),
            recent_sessions: Vec::new(),
            browsing_from_recent: false,
            dir_picker: DirPicker::new(),
            worktree_enabled: config.worktree.enabled,
            workspace: config.worktree.workspace_by_default,
            tool_dirty: false,
            worktree_dirty: false,
            sandbox_dirty: false,
            overrides_unresolved: false,
            overrides_resolved_for: None,
            worktree_branch: Input::default(),
            create_new_branch: true,
            base_branch: Input::default(),
            workspace_repos: Vec::new(),
            workspace_repos_expanded: false,
            workspace_repo_selected_index: 0,
            workspace_repo_editing_input: None,
            workspace_repo_adding_new: false,
            workspace_repo_ghost: None,
            workspace_repo_dir_picker_active: false,
            worktree_config_mode: false,
            worktree_config_focused_field: 0,
            sandbox_enabled: config.sandbox.required,
            sandbox_required: config.sandbox.required,
            sandbox_image: Input::new(config.sandbox.effective_image()),
            docker_available: false,
            yolo_mode: false,
            yolo_mode_default: false,
            yolo_choice: None,
            mcp_access: aoe_daemon_client::McpAccess::Inherit,
            issue_text_enabled: false,
            structured_enabled: false,
            structured_default: false,
            structured_choice: None,
            structured_capable: false,
            agent_acp_cmd: config.session.agent_acp_cmd.clone(),
            agent_detect_as: config.session.agent_detect_as.clone(),
            custom_agents: config.session.custom_agents.clone(),
            agent_command_override: config.session.agent_command_override.clone(),
            extra_env: Vec::new(),
            extra_env_overridden: false,
            env_list_expanded: false,
            env_selected_index: 0,
            env_editing_input: None,
            env_adding_new: false,
            hook_env: HookEnvList::default(),
            inherited_settings: Vec::new(),
            sandbox_config_mode: false,
            sandbox_focused_field: 0,
            tool_config_mode: false,
            tool_config_focused_field: 0,
            extra_args: Input::default(),
            command_override: Input::default(),
            error_message: None,
            waiting_message: None,
            registry_error: None,
            show_help: false,
            path_invalid_flash_until: None,
            path_ghost: None,
            group_ghost: None,
            confirm_create_dir: None,
            fork_leaves_sandbox: false,
            fork_source_sandboxed: None,
            prefill: Prefill::default(),
            confirm_host_fork: None,
            confirmed_launch: None,
            form_registry: crate::plugin::registry(),
            fork_agent_name: None,
            wanted: Default::default(),
            accepted: Default::default(),
            unavailable_agent: None,
            tool_held_path: None,
            scratch: false,
            fork_seed: None,
            suggested_title: String::new(),
            prompt: Input::default(),
            prompt_origin: None,
            prompt_editor: false,
            path_required: false,
            focusable_rects: Vec::new(),
            sandbox_config_rects: Vec::new(),
            tool_config_rects: Vec::new(),
            worktree_config_rects: Vec::new(),
            list_entry_rects: Vec::new(),
            confirm_create_rects: Vec::new(),
            hover_rects: Vec::new(),
            hover: HoverState::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn new_with_tools(tools: Vec<&str>, path: String) -> Self {
        Self {
            profile: "default".to_string(),
            available_profiles: vec!["default".to_string()],
            profile_descriptions: vec![None],
            profile_index: 0,
            title: Input::default(),
            path: Input::new(path),
            group: Input::default(),
            tool_index: 0,
            focused_field: 0,
            more_options: false,
            more_options_choice: None,
            drawn_fields: None,
            last_tool: None,
            tools: AvailableTools::with_tools(&tools),
            available_tools: tools.iter().map(|s| s.to_string()).collect(),
            missing_plugin_agents: Vec::new(),
            existing_groups: Vec::new(),
            group_picker: ListPicker::new("Select Group"),
            branch_picker: ListPicker::new("Select Branch"),
            projects_picker: ListPicker::new("Add registered project"),
            available_projects: Vec::new(),
            recent_picker: recent_picker(),
            recent_sessions: Vec::new(),
            browsing_from_recent: false,
            dir_picker: DirPicker::new(),
            worktree_enabled: false,
            workspace: false,
            tool_dirty: false,
            worktree_dirty: false,
            sandbox_dirty: false,
            overrides_unresolved: false,
            overrides_resolved_for: None,
            worktree_branch: Input::default(),
            create_new_branch: true,
            base_branch: Input::default(),
            workspace_repos: Vec::new(),
            workspace_repos_expanded: false,
            workspace_repo_selected_index: 0,
            workspace_repo_editing_input: None,
            workspace_repo_adding_new: false,
            workspace_repo_ghost: None,
            workspace_repo_dir_picker_active: false,
            worktree_config_mode: false,
            worktree_config_focused_field: 0,
            sandbox_enabled: false,
            sandbox_required: false,
            sandbox_image: Input::new(SandboxConfig::default().effective_image()),
            docker_available: false,
            yolo_mode: false,
            yolo_mode_default: false,
            yolo_choice: None,
            mcp_access: aoe_daemon_client::McpAccess::Inherit,
            issue_text_enabled: false,
            structured_enabled: false,
            structured_default: false,
            structured_choice: None,
            structured_capable: false,
            agent_acp_cmd: Default::default(),
            agent_detect_as: Default::default(),
            custom_agents: Default::default(),
            agent_command_override: Default::default(),
            extra_env: Vec::new(),
            extra_env_overridden: false,
            env_list_expanded: false,
            env_selected_index: 0,
            env_editing_input: None,
            env_adding_new: false,
            hook_env: HookEnvList::default(),
            inherited_settings: Vec::new(),
            sandbox_config_mode: false,
            sandbox_focused_field: 0,
            tool_config_mode: false,
            tool_config_focused_field: 0,
            extra_args: Input::default(),
            command_override: Input::default(),
            error_message: None,
            waiting_message: None,
            registry_error: None,
            show_help: false,
            path_invalid_flash_until: None,
            path_ghost: None,
            group_ghost: None,
            confirm_create_dir: None,
            fork_leaves_sandbox: false,
            fork_source_sandboxed: None,
            prefill: Prefill::default(),
            confirm_host_fork: None,
            confirmed_launch: None,
            form_registry: crate::plugin::registry(),
            fork_agent_name: None,
            wanted: Default::default(),
            accepted: Default::default(),
            unavailable_agent: None,
            tool_held_path: None,
            scratch: false,
            fork_seed: None,
            suggested_title: String::new(),
            prompt: Input::default(),
            prompt_origin: None,
            prompt_editor: false,
            path_required: false,
            focusable_rects: Vec::new(),
            sandbox_config_rects: Vec::new(),
            tool_config_rects: Vec::new(),
            worktree_config_rects: Vec::new(),
            list_entry_rects: Vec::new(),
            confirm_create_rects: Vec::new(),
            hover_rects: Vec::new(),
            hover: HoverState::default(),
        }
    }
}

/// Picker label for a registered project. Carries the scope, since the merger
/// dedupes by path and the same name can exist in two scopes.
pub(crate) fn project_picker_label(p: &crate::session::Project) -> String {
    format!("{} [{}]  {}", p.name, p.scope.as_str(), p.path)
}

/// Key of the first rect containing `(col, row)`.
impl NewSessionDialog {
    /// Picker, then config overlay, then main form. Rows act as Space or Enter
    /// would; text fields only take focus. `None` when nothing was hit.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<NewSessionData>> {
        let (asked, before) = (self.asking(), self.protections());
        let result = self.click(col, row);
        if !asked && !self.asking() {
            self.note_input(before);
        }
        result
    }

    fn click(&mut self, col: u16, row: u16) -> Option<DialogResult<NewSessionData>> {
        if self.show_help {
            self.show_help = false;
            return Some(DialogResult::Continue);
        }
        if self.prompt_editor {
            self.prompt_editor = false;
            return Some(DialogResult::Continue);
        }

        // Pickers float over the main form and the config overlays alike, so
        // they route first or the overlay below swallows their clicks.
        if self.dir_picker.is_active() {
            let result = self.dir_picker.handle_click(col, row);
            self.apply_dir_picker_result(result);
            return Some(DialogResult::Continue);
        }
        if self.group_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.group_picker.handle_click(col, row) {
                self.group = Input::new(value);
                self.clear_group_ghost();
            }
            return Some(DialogResult::Continue);
        }
        if self.branch_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.branch_picker.handle_click(col, row) {
                self.apply_branch_selection(value);
            }
            return Some(DialogResult::Continue);
        }
        if self.projects_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.projects_picker.handle_click(col, row) {
                self.apply_picked_project(&value);
            }
            return Some(DialogResult::Continue);
        }
        if self.recent_picker.is_active() {
            let result = self.recent_picker.handle_click(col, row);
            self.apply_recent_picker_result(result);
            return Some(DialogResult::Continue);
        }

        // Config overlays win over the main form; their rects are populated
        // only while their mode is active.
        if self.sandbox_config_mode {
            self.click_sandbox_config(col, row);
            return Some(DialogResult::Continue);
        }
        if self.tool_config_mode {
            if let Some(field) = super::hit(&self.tool_config_rects, col, row) {
                self.tool_config_focused_field = field;
            }
            return Some(DialogResult::Continue);
        }
        if self.worktree_config_mode {
            self.click_worktree_config(col, row);
            return Some(DialogResult::Continue);
        }

        // The prompt's answers act like their `y` / `n` keys.
        if let Some(yes) = super::hit(&self.confirm_create_rects, col, row) {
            let key = if yes { 'y' } else { 'n' };
            return Some(self.handle_key(KeyEvent::from(KeyCode::Char(key))));
        }

        if self.asking() {
            return Some(DialogResult::Continue);
        }

        let mut hit_field = super::hit(&self.focusable_rects, col, row)?;
        if self.focused_field == self.path_field() && hit_field != self.focused_field {
            let before = self.field_indices();
            self.seed_defaults_for_path();
            // The refresh can show or hide rows, so act on the clicked row, not its old index.
            let Some(moved) = self.field_indices().follow(&before, hit_field) else {
                return Some(DialogResult::Continue);
            };
            hit_field = moved;
        }
        self.focused_field = hit_field;
        self.activate_focused_field();
        Some(DialogResult::Continue)
    }

    /// While an entry is being typed the list owns every key, so clicks wait
    /// for Enter or Esc rather than strand the edit.
    fn click_sandbox_config(&mut self, col: u16, row: u16) {
        if self.env_editing_input.is_some() || self.hook_env.editing_input.is_some() {
            return;
        }
        if let Some(entry) = super::hit(&self.list_entry_rects, col, row) {
            if self.hook_env.expanded {
                self.sandbox_focused_field = SANDBOX_HOOK_ENV_FIELD;
                self.hook_env.selected_index = entry;
            } else {
                self.sandbox_focused_field = SANDBOX_ENV_FIELD;
                self.env_selected_index = entry;
            }
        } else if let Some(field) = super::hit(&self.sandbox_config_rects, col, row) {
            if field != SANDBOX_ENV_FIELD {
                self.env_list_expanded = false;
            } else if !self.env_list_expanded {
                self.env_list_expanded = true;
                self.env_selected_index = 0;
            }
            if field != SANDBOX_HOOK_ENV_FIELD {
                self.hook_env.expanded = false;
            } else if !self.hook_env.expanded {
                self.hook_env.expanded = true;
                self.hook_env.selected_index = 0;
            }
            self.sandbox_focused_field = field;
        }
    }

    fn click_worktree_config(&mut self, col: u16, row: u16) {
        if self.workspace_repo_editing_input.is_some() {
            return;
        }
        if let Some(entry) = super::hit(&self.list_entry_rects, col, row) {
            self.worktree_config_focused_field = WT_EXTRA_REPOS_FIELD;
            self.workspace_repo_selected_index = entry;
        } else if let Some(field) = super::hit(&self.worktree_config_rects, col, row) {
            if field != WT_EXTRA_REPOS_FIELD {
                self.workspace_repos_expanded = false;
            } else if !self.workspace_repos_expanded {
                self.workspace_repos_expanded = true;
                self.workspace_repo_selected_index = 0;
            }
            match field {
                WT_NEW_BRANCH_FIELD => self.create_new_branch = !self.create_new_branch,
                WT_WORKSPACE_FIELD => self.toggle_workspace(),
                _ => {}
            }
            self.worktree_config_focused_field = field;
        }
    }

    /// Pickers move their highlight to the pointer; elsewhere hover only tints,
    /// so a drifting cursor never steals the field being typed into.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let picker_changed = if self.dir_picker.is_active() {
            Some(self.dir_picker.handle_hover(col, row))
        } else if self.group_picker.is_active() {
            Some(self.group_picker.handle_hover(col, row))
        } else if self.branch_picker.is_active() {
            Some(self.branch_picker.handle_hover(col, row))
        } else if self.projects_picker.is_active() {
            Some(self.projects_picker.handle_hover(col, row))
        } else if self.recent_picker.is_active() {
            Some(self.recent_picker.handle_hover(col, row))
        } else {
            None
        };
        match picker_changed {
            Some(changed) => self.hover.update(col, row, &[]) | changed,
            None => self.hover.update(col, row, &self.hover_rects),
        }
    }

    /// Toggle or cycle the focused field, mirroring `handle_key`'s Space /
    /// Left / Right branches so a click produces identical state. Text fields
    /// have no primary action.
    fn activate_focused_field(&mut self) {
        let fields = self.field_indices();

        if self.focused_field == fields.more {
            self.set_more_options(!self.more_options);
        } else if self.focused_field == fields.profile {
            if self.available_profiles.len() > 1 && !self.structured_fork() {
                self.profile_index = (self.profile_index + 1) % self.available_profiles.len();
                self.reload_config_defaults();
            }
        } else if self.focused_field == fields.tool {
            self.pick_tool((self.tool_index + 1) % self.available_tools.len());
        } else if self.focused_field == fields.structured {
            self.set_structured(!self.structured_enabled);
        } else if self.focused_field == fields.yolo {
            self.toggle_yolo();
        } else if self.focused_field == fields.issue_text {
            self.issue_text_enabled = !self.issue_text_enabled;
        } else if self.focused_field == fields.mcp_access {
            self.step_mcp_access(true);
        } else if self.focused_field == fields.worktree {
            // Worktree and scratch are mutually exclusive, so this surfaces
            // an inline hint rather than silently toggling.
            if self.scratch {
                self.error_message = Some(
                    "Worktree is disabled in scratch mode. Press Ctrl+T to leave scratch first."
                        .to_string(),
                );
            } else {
                self.worktree_enabled = !self.worktree_enabled;
                self.worktree_dirty = true;
                if !self.worktree_enabled {
                    self.worktree_config_mode = false;
                }
            }
        } else if self.focused_field == fields.sandbox {
            self.toggle_sandbox();
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        let (asked, before) = (self.asking(), self.protections());
        let result = self.key_press(key);
        // What a submit reseeds is not the user's, so a question's keys record nothing.
        if !asked && !self.asking() {
            self.note_input(before);
        }
        // Back on the form with nothing waiting, so no accepted launch is left to go stale.
        if matches!(result, DialogResult::Continue)
            && !self.asking()
            && self.waiting_message.is_none()
        {
            self.confirmed_launch = None;
        }
        result
    }

    fn asking(&self) -> bool {
        self.confirm_create_dir.is_some() || self.confirm_host_fork.is_some()
    }

    fn key_press(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        if self.show_help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.show_help = false;
            }
            return DialogResult::Continue;
        }

        if self.prompt_editor {
            let toggle =
                key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                _ if toggle => self.prompt_editor = false,
                KeyCode::Esc => self.prompt_editor = false,
                KeyCode::Enter => {
                    self.prompt
                        .handle(tui_input::InputRequest::InsertChar('\n'));
                }
                _ => {
                    self.prompt.handle_event(&crossterm::event::Event::Key(key));
                }
            }
            return DialogResult::Continue;
        }

        // The workspace-repo browser opens over the worktree overlay, so it
        // routes before the overlays.
        if self.dir_picker.is_active() {
            let result = self.dir_picker.handle_key(key);
            self.apply_dir_picker_result(result);
            return DialogResult::Continue;
        }

        if self.sandbox_config_mode {
            return self.handle_sandbox_config_key(key);
        }

        if self.tool_config_mode {
            return self.handle_tool_config_key(key);
        }

        if self.worktree_config_mode {
            return self.handle_worktree_config_key(key);
        }

        if self.confirm_create_dir.is_some() {
            return self.handle_confirm_create_dir_key(key);
        }
        if self.confirm_host_fork.is_some() {
            return match confirm_answer(&mut self.confirm_host_fork, key) {
                Some(true) if self.weaker() != [false; 4] => {
                    self.wanted = self.protections();
                    self.drop_host_only_toggles();
                    if self.structured_fork() && self.fork_leaves_sandbox {
                        self.confirm_host_fork = Some(false);
                        self.confirmed_launch = Some(self.effective_launch());
                        DialogResult::Continue
                    } else {
                        self.check_path_and_submit()
                    }
                }
                Some(true) => self.check_path_and_submit(),
                _ => DialogResult::Continue,
            };
        }

        if self.group_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.group_picker.handle_key(key) {
                self.group = Input::new(value);
                self.clear_group_ghost();
            }
            return DialogResult::Continue;
        }

        if self.branch_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.branch_picker.handle_key(key) {
                self.apply_branch_selection(value);
            }
            return DialogResult::Continue;
        }

        if self.recent_picker.is_active() {
            let result = self.recent_picker.handle_key(key);
            self.apply_recent_picker_result(result);
            return DialogResult::Continue;
        }

        // Scratch is mutually exclusive with worktrees and extra-repo
        // workspaces, so turning it on clears them.
        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.scratch = !self.scratch;
            if self.scratch {
                self.worktree_enabled = false;
                self.workspace_repos.clear();
                self.workspace_repos_expanded = false;
                // Scratch replaces the project's defaults, so the resolution no longer describes them.
                self.overrides_resolved_for = None;
                let profile = self.selected_profile().to_string();
                let config = self.resolve_config_for_path(&profile);
                self.refresh_path_agent_config(&config);
                // The project's agent leaves with the project; a hand-picked one stays.
                if !self.tool_dirty {
                    let index = self.default_tool_index(
                        None,
                        profile_default_tool(&profile).as_deref(),
                        &config,
                    );
                    self.select_tool_index(index);
                }
                self.seed_sandbox(&config, None);
            } else {
                self.seed_defaults_for_path();
            }
            self.error_message = None;
            return DialogResult::Continue;
        }

        let fields = self.field_indices();

        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.focused_field == self.path_field() {
                self.open_recent_picker();
                return DialogResult::Continue;
            }
            if self.focused_field == fields.tool {
                self.tool_config_mode = true;
                self.tool_config_focused_field = 0;
                return DialogResult::Continue;
            }
            if self.focused_field == fields.group && !self.existing_groups.is_empty() {
                self.group_picker.activate(self.existing_groups.clone());
                return DialogResult::Continue;
            }
            if self.focused_field == fields.worktree {
                self.worktree_config_mode = true;
                self.worktree_config_focused_field = 0;
                self.error_message = None;
                return DialogResult::Continue;
            }
            if self.focused_field == fields.sandbox
                && self.sandbox_enabled
                && !self.takes_source_sandbox()
            {
                self.refresh_inherited_sandbox_settings();
                self.sandbox_config_mode = true;
                self.sandbox_focused_field = 0;
                return DialogResult::Continue;
            }
        }

        if key.code == KeyCode::Char('o')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.has_prompt()
        {
            self.prompt_editor = true;
            return DialogResult::Continue;
        }

        if self.handle_path_shortcuts(key) {
            return DialogResult::Continue;
        }

        if self.handle_group_shortcuts(key, fields.group) {
            return DialogResult::Continue;
        }

        match key.code {
            // On the Prompt row `?` is text.
            KeyCode::Char('?') if self.focused_field != fields.prompt => {
                self.show_help = true;
                DialogResult::Continue
            }
            KeyCode::Esc => {
                self.error_message = None;
                DialogResult::Cancel
            }
            KeyCode::Enter | KeyCode::Char(' ') if self.focused_field == fields.more => {
                self.set_more_options(!self.more_options);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right if self.focused_field == fields.more => {
                self.set_more_options(key.code == KeyCode::Right);
                DialogResult::Continue
            }
            KeyCode::Enter => {
                self.error_message = None;
                if self.focused_field == self.path_field() {
                    let before = self.protections();
                    self.seed_defaults_for_path();
                    // What the project's own defaults lower is the user's pick of it.
                    self.note_input(before);
                }
                if self.refuses_agent() {
                    return DialogResult::Continue;
                }
                if self.path_required && !self.scratch && self.path.value().trim().is_empty() {
                    self.error_message = Some("Pick a project path before starting.".into());
                    self.focused_field = self.path_field();
                    return DialogResult::Continue;
                }
                if self.structured_fork() {
                    if self.submission_blocked_by_unresolved_overrides()
                        // Never a question whose yes is then refused.
                        || (self.fork_leaves_sandbox || self.weaker() != [false; 4])
                            && !self.validate_structured()
                    {
                        return DialogResult::Continue;
                    }
                    if self.fork_leaves_sandbox && self.weaker() == [false; 4] {
                        self.confirm_host_fork = Some(false);
                        self.confirmed_launch = Some(self.effective_launch());
                        return DialogResult::Continue;
                    }
                }
                self.check_path_and_submit()
            }
            KeyCode::Tab | KeyCode::Down => {
                if self.focused_field == self.path_field() {
                    self.clear_path_ghost();
                    self.seed_defaults_for_path();
                }
                if self.focused_field == fields.group {
                    self.clear_group_ghost();
                }
                self.focused_field = cycle_focus(self.focused_field, fields.count, false);
                if self.focused_field == self.path_field() {
                    self.recompute_path_ghost();
                }
                if self.focused_field == fields.group {
                    self.recompute_group_ghost();
                }
                DialogResult::Continue
            }
            KeyCode::BackTab | KeyCode::Up => {
                if self.focused_field == self.path_field() {
                    self.clear_path_ghost();
                    self.seed_defaults_for_path();
                }
                // The path refresh can show or hide rows, so wrap over the current layout.
                let fields = self.field_indices();
                if self.focused_field == fields.group {
                    self.clear_group_ghost();
                }
                self.focused_field = cycle_focus(self.focused_field, fields.count, true);
                if self.focused_field == self.path_field() {
                    self.recompute_path_ghost();
                }
                if self.focused_field == fields.group {
                    self.recompute_group_ghost();
                }
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.profile =>
            {
                // A structured fork stays in its parent's profile, where its
                // agent's command and store are defined: the daemon refuses another.
                if self.available_profiles.len() > 1 && !self.structured_fork() {
                    if key.code == KeyCode::Left {
                        self.profile_index = if self.profile_index == 0 {
                            self.available_profiles.len() - 1
                        } else {
                            self.profile_index - 1
                        };
                    } else {
                        self.profile_index =
                            (self.profile_index + 1) % self.available_profiles.len();
                    }
                    self.reload_config_defaults();
                }
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.tool =>
            {
                let len = self.available_tools.len();
                let index = if key.code == KeyCode::Left {
                    (self.tool_index + len - 1) % len
                } else {
                    (self.tool_index + 1) % len
                };
                self.pick_tool(index);
                DialogResult::Continue
            }
            KeyCode::Char(c @ '1'..='9')
                if self.focused_field == fields.tool && key.modifiers.is_empty() =>
            {
                let index = c as usize - '1' as usize;
                if index < self.available_tools.len() {
                    self.pick_tool(index);
                }
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.worktree =>
            {
                // Without this guard the user could turn scratch on, Space
                // worktree back on, and submit a payload the server rejects.
                if self.scratch {
                    self.error_message = Some(
                        "Worktree is disabled in scratch mode. Press Ctrl+T to leave scratch first.".to_string(),
                    );
                    return DialogResult::Continue;
                }
                self.worktree_enabled = !self.worktree_enabled;
                self.worktree_dirty = true;
                if !self.worktree_enabled {
                    self.worktree_config_mode = false;
                }
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.sandbox =>
            {
                self.toggle_sandbox();
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.yolo =>
            {
                self.toggle_yolo();
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.issue_text =>
            {
                self.issue_text_enabled = !self.issue_text_enabled;
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.mcp_access =>
            {
                self.step_mcp_access(key.code != KeyCode::Left);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.focused_field == fields.structured =>
            {
                self.set_structured(!self.structured_enabled);
                DialogResult::Continue
            }
            _ => {
                if let Some(input) = self.focused_text_input() {
                    input.handle_event(&crossterm::event::Event::Key(key));
                    self.error_message = None;
                    if self.focused_field == self.path_field() {
                        self.path_invalid_flash_until = None;
                        self.recompute_path_ghost();
                    }
                    if self.focused_field == fields.group {
                        self.recompute_group_ghost();
                    }
                }
                DialogResult::Continue
            }
        }
    }

    fn handle_sandbox_config_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        // Inherited settings are not focusable.
        const SANDBOX_MAX: usize = 3;

        if self.env_list_expanded && self.sandbox_focused_field == SANDBOX_ENV_FIELD {
            return self.handle_env_list_key(key);
        }
        if self.hook_env.expanded && self.sandbox_focused_field == SANDBOX_HOOK_ENV_FIELD {
            return self.handle_hook_env_list_key(key);
        }

        match key.code {
            KeyCode::Esc => {
                self.sandbox_config_mode = false;
                DialogResult::Continue
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                DialogResult::Continue
            }
            KeyCode::Enter if self.sandbox_focused_field == SANDBOX_ENV_FIELD => {
                self.env_list_expanded = true;
                self.env_selected_index = 0;
                DialogResult::Continue
            }
            KeyCode::Enter if self.sandbox_focused_field == SANDBOX_HOOK_ENV_FIELD => {
                self.hook_env.expanded = true;
                self.hook_env.selected_index = 0;
                DialogResult::Continue
            }
            KeyCode::Enter => {
                self.sandbox_config_mode = false;
                DialogResult::Continue
            }
            KeyCode::Tab | KeyCode::Down => {
                self.sandbox_focused_field =
                    cycle_focus(self.sandbox_focused_field, SANDBOX_MAX, false);
                DialogResult::Continue
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.sandbox_focused_field =
                    cycle_focus(self.sandbox_focused_field, SANDBOX_MAX, true);
                DialogResult::Continue
            }
            _ => {
                if self.sandbox_focused_field == SANDBOX_IMAGE_FIELD {
                    self.sandbox_image
                        .handle_event(&crossterm::event::Event::Key(key));
                }
                DialogResult::Continue
            }
        }
    }

    /// Tool configuration mode. `?` opens the help overlay; everything else
    /// goes to the shared tool-config component.
    fn handle_tool_config_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        if key.code == KeyCode::Char('?') {
            self.show_help = true;
            return DialogResult::Continue;
        }
        match crate::tui::components::handle_tool_config_key(
            key,
            &mut self.command_override,
            &mut self.extra_args,
            &mut self.tool_config_focused_field,
        ) {
            crate::tui::components::ToolConfigOutcome::Close => self.tool_config_mode = false,
            crate::tui::components::ToolConfigOutcome::Continue => {}
        }
        DialogResult::Continue
    }

    /// Land a directory browser result in the field that opened it.
    fn apply_dir_picker_result(&mut self, result: DirPickerResult) {
        match result {
            DirPickerResult::Selected(path) => {
                persist_last_browse_dir(&path);
                if self.workspace_repo_dir_picker_active {
                    self.workspace_repo_editing_input = Some(Input::new(path));
                    self.workspace_repo_ghost = self
                        .workspace_repo_editing_input
                        .as_ref()
                        .and_then(path_input::compute_path_ghost);
                    self.workspace_repo_dir_picker_active = false;
                } else {
                    self.path = Input::new(path);
                    self.seed_defaults_for_path();
                    self.recompute_path_ghost();
                }
                self.browsing_from_recent = false;
            }
            DirPickerResult::Cancelled => {
                self.workspace_repo_dir_picker_active = false;
                if std::mem::take(&mut self.browsing_from_recent) {
                    self.recent_picker.reopen();
                }
            }
            DirPickerResult::Continue => {}
        }
    }

    /// Append the picked project's path to the workspace repos list.
    fn apply_picked_project(&mut self, value: &str) {
        if let Some(project) = self
            .available_projects
            .iter()
            .find(|p| project_picker_label(p) == value)
        {
            if !self.workspace_repos.contains(&project.path) {
                self.workspace_repos.push(project.path.clone());
            }
            self.workspace_repos_expanded = true;
            self.workspace_repo_selected_index = self.workspace_repos.len().saturating_sub(1);
        }
    }

    /// Store a picked branch. The picker serves both Name and Base, so the
    /// focused field decides where it lands and every entry point must route
    /// through here or a Base selection overwrites Name.
    fn apply_branch_selection(&mut self, value: String) {
        if self.worktree_config_mode && self.worktree_config_focused_field == WT_BASE_BRANCH_FIELD {
            self.base_branch = Input::new(value);
        } else {
            self.worktree_branch = Input::new(value);
        }
    }

    /// Activate the branch picker. The path field holds raw input, so it needs
    /// the same tilde expansion submit does or `~/repo` never opens. Failures
    /// surface inline rather than being swallowed.
    fn open_branch_picker(&mut self) {
        let path_str = self.path.value().trim().to_string();
        if path_str.is_empty() {
            self.error_message = Some("Set the project path before picking a branch.".into());
            return;
        }
        let resolved = path_input::expand_tilde(&path_str);
        let resolved = std::path::Path::new(&resolved);
        // Attaching targets a branch that already has a worktree, so Name lists
        // only those; Base still lists every branch. A multi-repo workspace
        // creates a fresh worktree per repo, so it keeps the full list.
        let attach_name = !self.create_new_branch
            && self.workspace_repos.is_empty()
            && self.worktree_config_focused_field != WT_BASE_BRANCH_FIELD;
        let (what, listed) = if attach_name {
            let worktrees = crate::git::GitWorktree::list_branch_worktrees_at(resolved)
                .map(|wts| wts.into_iter().filter_map(|wt| wt.branch).collect())
                .map_err(|e| e.to_string());
            ("worktrees", worktrees)
        } else {
            let branches = crate::git::diff::list_branches(resolved).map_err(|e| e.to_string());
            ("branches", branches)
        };
        match listed {
            Ok(items) if !items.is_empty() => {
                self.error_message = None;
                self.branch_picker.activate(items);
            }
            Ok(_) => {
                self.error_message = Some(format!("No {what} found in {path_str}."));
            }
            Err(e) => {
                self.error_message = Some(format!("Cannot list {what} in {path_str}: {e}"));
            }
        }
    }

    /// Seeds the Path picker from [`Self::set_recent_sessions`] and the project registry; with
    /// neither, Ctrl+P browses directories as before.
    fn open_recent_picker(&mut self) {
        // A registry that cannot be read must not pass for one with no
        // projects; the picker still opens over the recent sessions, or browse.
        let projects = match crate::session::projects::load_merged(&self.profile) {
            Ok(projects) => {
                if let Some(shown) = self.registry_error.take() {
                    if self.error_message.as_ref() == Some(&shown) {
                        self.error_message = None;
                    }
                }
                projects
            }
            Err(error) => {
                let message = format!("Could not load registered Projects: {error}");
                self.error_message = Some(message.clone());
                self.registry_error = Some(message);
                Vec::new()
            }
        };
        let items = recent_projects(&self.recent_sessions, &projects);
        if items.is_empty() {
            self.open_path_browser();
        } else {
            self.recent_picker.activate(items);
        }
    }

    fn open_path_browser(&mut self) {
        let path_value = self.path.value().trim().to_string();
        let initial = if path_value.is_empty() {
            last_browse_dir().unwrap_or_default()
        } else {
            path_value
        };
        self.dir_picker.activate(&initial);
    }

    fn apply_recent_picker_result(&mut self, result: ListPickerResult) {
        match result {
            ListPickerResult::Selected(path) => {
                self.path = Input::new(path);
                self.seed_defaults_for_path();
                self.recompute_path_ghost();
            }
            ListPickerResult::Action => {
                self.browsing_from_recent = true;
                self.open_path_browser();
            }
            ListPickerResult::Continue | ListPickerResult::Cancelled => {}
        }
    }

    /// Lists `sessions` in the Path picker, most recently used first.
    pub fn set_recent_sessions<'a>(&mut self, sessions: impl IntoIterator<Item = &'a Instance>) {
        self.recent_sessions = recent_session_paths(sessions);
    }

    /// Activate the registered-projects picker, filtering out the primary repo
    /// and paths already listed, to stay clear of the builder's duplicate guard.
    fn open_projects_picker(&mut self) {
        let primary = self.path.value().trim().to_string();
        let merged = crate::session::projects::load_merged(&self.profile).unwrap_or_default();
        self.available_projects = merged
            .into_iter()
            .filter(|p| p.path != primary && !self.workspace_repos.contains(&p.path))
            .collect();
        if self.available_projects.is_empty() {
            self.error_message = Some(
                "No registered projects available. Add one with `aoe project add <path>`.".into(),
            );
        } else {
            let labels: Vec<String> = self
                .available_projects
                .iter()
                .map(project_picker_label)
                .collect();
            self.projects_picker.activate(labels);
        }
    }

    pub(super) fn workspace_forced(&self) -> bool {
        !self.workspace_repos.is_empty()
    }

    pub(super) fn workspace_effective(&self) -> bool {
        self.workspace_forced() || (self.workspace && self.create_new_branch)
    }

    fn toggle_workspace(&mut self) {
        if !self.workspace_forced() && self.create_new_branch {
            self.workspace = !self.workspace;
        }
    }

    fn handle_worktree_config_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        const WT_MAX: usize = 5;

        if self.branch_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.branch_picker.handle_key(key) {
                self.apply_branch_selection(value);
            }
            return DialogResult::Continue;
        }

        if self.projects_picker.is_active() {
            if let ListPickerResult::Selected(value) = self.projects_picker.handle_key(key) {
                self.apply_picked_project(&value);
            }
            return DialogResult::Continue;
        }

        if self.workspace_repos_expanded
            && self.worktree_config_focused_field == WT_EXTRA_REPOS_FIELD
        {
            return self.handle_workspace_repos_list_key(key);
        }

        match key.code {
            KeyCode::Esc => {
                self.worktree_config_mode = false;
                self.error_message = None;
                DialogResult::Continue
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                DialogResult::Continue
            }
            // The hint row advertises Ctrl+P for every field but extra-repos,
            // the checkbox included, so the guard has to cover it too.
            KeyCode::Char('p')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(
                        self.worktree_config_focused_field,
                        WT_NAME_FIELD | WT_NEW_BRANCH_FIELD | WT_BASE_BRANCH_FIELD
                    ) =>
            {
                self.open_branch_picker();
                DialogResult::Continue
            }
            KeyCode::Char('r')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.worktree_config_focused_field == WT_EXTRA_REPOS_FIELD =>
            {
                self.open_projects_picker();
                DialogResult::Continue
            }
            KeyCode::Enter if self.worktree_config_focused_field == WT_EXTRA_REPOS_FIELD => {
                self.workspace_repos_expanded = true;
                self.workspace_repo_selected_index = 0;
                DialogResult::Continue
            }
            KeyCode::Enter => {
                self.worktree_config_mode = false;
                self.error_message = None;
                DialogResult::Continue
            }
            KeyCode::Tab | KeyCode::Down => {
                self.worktree_config_focused_field =
                    cycle_focus(self.worktree_config_focused_field, WT_MAX, false);
                DialogResult::Continue
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.worktree_config_focused_field =
                    cycle_focus(self.worktree_config_focused_field, WT_MAX, true);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.worktree_config_focused_field == WT_NEW_BRANCH_FIELD =>
            {
                self.create_new_branch = !self.create_new_branch;
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.worktree_config_focused_field == WT_WORKSPACE_FIELD =>
            {
                self.toggle_workspace();
                DialogResult::Continue
            }
            _ if self.worktree_config_focused_field == WT_NAME_FIELD => {
                self.worktree_branch
                    .handle_event(&crossterm::event::Event::Key(key));
                DialogResult::Continue
            }
            _ if self.worktree_config_focused_field == WT_BASE_BRANCH_FIELD => {
                self.base_branch
                    .handle_event(&crossterm::event::Event::Key(key));
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    fn handle_env_list_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        let validate =
            |value: &str, list: &[String]| !value.is_empty() && !list.contains(&value.to_string());
        let snapshot: Vec<String> = self.extra_env.clone();
        let result = handle_editable_list_key(
            key,
            &mut self.extra_env,
            &mut self.env_list_expanded,
            &mut self.env_selected_index,
            &mut self.env_editing_input,
            &mut self.env_adding_new,
            validate,
        );

        if self.extra_env != snapshot {
            self.extra_env_overridden = true;
            self.error_message = self
                .extra_env
                .get(self.env_selected_index)
                .and_then(|entry| crate::session::validate_env_entry(entry));
        }

        result
    }

    fn handle_hook_env_list_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        let validate =
            |value: &str, list: &[String]| !value.is_empty() && !list.contains(&value.to_string());
        let list = &mut self.hook_env;
        let snapshot = list.entries.clone();
        let result = handle_editable_list_key(
            key,
            &mut list.entries,
            &mut list.expanded,
            &mut list.selected_index,
            &mut list.editing_input,
            &mut list.adding_new,
            validate,
        );
        if list.entries != snapshot {
            self.error_message = list
                .entries
                .get(list.selected_index)
                .and_then(|entry| crate::session::validate_env_entry(entry))
                .map(|w| w.replace("empty in the container", "skipped by the host hook"));
        }
        result
    }

    fn handle_workspace_repos_list_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        if self.workspace_repo_editing_input.is_some() {
            if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
                let initial = self
                    .workspace_repo_editing_input
                    .as_ref()
                    .map(|i| i.value().trim().to_string())
                    .unwrap_or_default();
                let initial = if initial.is_empty() {
                    last_browse_dir().unwrap_or_else(|| {
                        std::env::current_dir()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|_| ".".to_string())
                    })
                } else {
                    initial
                };
                self.workspace_repo_dir_picker_active = true;
                self.dir_picker.activate(&initial);
                return DialogResult::Continue;
            }

            if matches!(key.code, KeyCode::Right | KeyCode::End)
                && key.modifiers == KeyModifiers::NONE
            {
                if let Some(ref input) = self.workspace_repo_editing_input {
                    let cursor = input.cursor();
                    let char_len = input.value().chars().count();
                    if cursor >= char_len {
                        if let Some(ghost) = self.workspace_repo_ghost.take() {
                            if let Some(ref mut input) = self.workspace_repo_editing_input {
                                let value = input.value().to_string();
                                let cursor_char = input.cursor().min(value.chars().count());
                                if ghost.input_snapshot == value
                                    && ghost.cursor_snapshot == cursor_char
                                {
                                    let mut new_value = value;
                                    new_value.push_str(&ghost.ghost_text);
                                    *input = Input::new(new_value);
                                    self.workspace_repo_ghost =
                                        path_input::compute_path_ghost(input);
                                    return DialogResult::Continue;
                                }
                            }
                        }
                    }
                }
            }
        }

        // 'a' pre-populates with the expanded cwd, like the main path field.
        if self.workspace_repo_editing_input.is_none()
            && key.code == KeyCode::Char('a')
            && key.modifiers == KeyModifiers::NONE
        {
            let cwd = std::env::current_dir()
                .map(|p| {
                    let mut s = crate::util::collapse_tilde(&p.to_string_lossy());
                    if !s.ends_with('/') {
                        s.push('/');
                    }
                    s
                })
                .unwrap_or_default();
            self.workspace_repo_editing_input = Some(Input::new(cwd));
            self.workspace_repo_adding_new = true;
            self.workspace_repo_ghost = self
                .workspace_repo_editing_input
                .as_ref()
                .and_then(path_input::compute_path_ghost);
            return DialogResult::Continue;
        }

        let validate =
            |value: &str, list: &[String]| !value.is_empty() && !list.contains(&value.to_string());

        let had_input = self.workspace_repo_editing_input.is_some();
        let was_adding = self.workspace_repo_adding_new;
        let edit_index = self.workspace_repo_selected_index;
        let result = handle_editable_list_key(
            key,
            &mut self.workspace_repos,
            &mut self.workspace_repos_expanded,
            &mut self.workspace_repo_selected_index,
            &mut self.workspace_repo_editing_input,
            &mut self.workspace_repo_adding_new,
            validate,
        );

        if had_input && self.workspace_repo_editing_input.is_none() {
            let idx = if was_adding {
                self.workspace_repos.len().saturating_sub(1)
            } else {
                edit_index
            };
            if let Some(entry) = self.workspace_repos.get_mut(idx) {
                *entry = path_input::expand_tilde(entry);
            }
            self.workspace_repo_ghost = None;
        }

        if self.workspace_repo_editing_input.is_some() {
            self.workspace_repo_ghost = self
                .workspace_repo_editing_input
                .as_ref()
                .and_then(path_input::compute_path_ghost);
        } else {
            self.workspace_repo_ghost = None;
        }

        result
    }

    fn reload_tool_config(&mut self) {
        let profile = self.selected_profile().to_string();
        let config = self.resolve_config_for_path(&profile);
        let tool = self.selected_tool().to_string();
        self.prefill_tool_config(&config, &tool);
        self.reload_tool_view(&config, &tool);
    }

    fn prefill_tool_config(&mut self, config: &crate::session::Config, tool: &str) {
        let args = config.session.agent_extra_args.get(tool).cloned();
        self.prefill.extra_args = args.unwrap_or_default();
        self.prefill.command = config.session.resolve_tool_command(tool);
        self.extra_args = Input::new(self.prefill.extra_args.clone());
        self.command_override = Input::new(self.prefill.command.clone());
    }

    /// What follows from the agent alone, leaving the typed Ctrl+P fields.
    fn reload_tool_view(&mut self, config: &crate::session::Config, tool: &str) {
        self.structured_capable = !self.terminal_fork() && compute_structured_capable(tool, config);
        self.structured_default = starts_structured_in_tui(config, tool);
        self.agent_acp_cmd = config.session.agent_acp_cmd.clone();
        self.agent_detect_as = config.session.agent_detect_as.clone();
        self.custom_agents = config.session.custom_agents.clone();
        self.agent_command_override = config.session.agent_command_override.clone();
        self.apply_structured_default();
    }

    /// The main-form text row under focus, if focus is on one.
    fn focused_text_input(&mut self) -> Option<&mut Input> {
        let fields = self.field_indices();
        match self.focused_field {
            n if n == fields.prompt => Some(&mut self.prompt),
            n if n == fields.title => Some(&mut self.title),
            n if n == fields.path => Some(&mut self.path),
            n if n == fields.group => Some(&mut self.group),
            _ => None,
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.confirm_create_dir.is_some() || self.confirm_host_fork.is_some() {
            return;
        }
        // An open picker is on top and owns typing, so it owns a paste too.
        for picker in [
            &mut self.group_picker,
            &mut self.branch_picker,
            &mut self.recent_picker,
        ] {
            if picker.is_active() {
                picker.handle_paste(text);
                return;
            }
        }
        let main_form = !(self.tool_config_mode
            || self.worktree_config_mode
            || self.sandbox_config_mode
            || self.env_editing_input.is_some()
            || self.hook_env.editing_input.is_some()
            || self.workspace_repo_editing_input.is_some());
        // The prompt keeps a pasted text's line breaks, on its row as in the editor.
        if self.prompt_editor || (main_form && self.focused_field == self.field_indices().prompt) {
            for ch in text.replace("\r\n", "\n").replace('\r', "\n").chars() {
                self.prompt.handle(tui_input::InputRequest::InsertChar(ch));
            }
            return;
        }
        let target: &mut Input = if let Some(ref mut input) = self.env_editing_input {
            input
        } else if let Some(ref mut input) = self.hook_env.editing_input {
            input
        } else if let Some(ref mut input) = self.workspace_repo_editing_input {
            input
        } else if self.tool_config_mode {
            if self.tool_config_focused_field == 0 {
                &mut self.command_override
            } else {
                &mut self.extra_args
            }
        } else if self.worktree_config_mode && self.worktree_config_focused_field == 0 {
            &mut self.worktree_branch
        } else if self.sandbox_config_mode && self.sandbox_focused_field == 0 {
            &mut self.sandbox_image
        } else {
            let Some(input) = self.focused_text_input() else {
                return;
            };
            input
        };
        super::paste_into_input(target, text);
    }

    /// Check the structured-view choice still holds (adapter installed, tool
    /// capable), surfacing a refusal inline. Runs before any worktree, scratch
    /// or container work, so a refusal cannot orphan resources.
    fn validate_structured(&mut self) -> bool {
        if self.structured_fork() && !self.structured_capable {
            self.error_message = Some(format!(
                "This fork continues a structured view conversation, but '{}' cannot run in the structured view here.",
                self.selected_tool()
            ));
            return false;
        }
        if !(self.structured_enabled && self.structured_capable) {
            return true;
        }
        let profile = self.selected_profile().to_string();
        let config = self.resolve_config_for_path(&profile);
        let path = path_input::expand_tilde(self.path.value().trim());
        let registry = crate::acp::AgentRegistry::with_snapshot(&self.form_registry);
        let choice = crate::session::builder::structured::StructuredChoice {
            tool: self.selected_tool(),
            plugins: &self.form_registry,
            agent_name: self.fork_agent_name.as_deref(),
            command_override: self.command_override.value(),
            sandboxed: self.sandbox_enabled,
            // A worktree or scratch session launches in a directory created later.
            project_path: (!self.scratch && !self.worktree_enabled)
                .then(|| std::path::Path::new(&path)),
            // The dialog asks for hook trust itself, so an unapproved hook still counts here.
            preparation_hooks: &|| {
                crate::session::builder::structured::preparation_hooks_apply(
                    &crate::session::config::profile_config::resolve_config_or_warn(&profile).hooks,
                    std::path::Path::new(&path),
                    self.scratch,
                    None,
                    false,
                )
            },
        };
        if let Err(e) = crate::session::builder::structured::validate_structured_choice(
            &choice, &config, &registry,
        ) {
            self.error_message = Some(e.to_string());
            self.reveal(|fields| fields.structured);
            return false;
        }
        true
    }

    /// Refuses a form with no agent, or whose picked agent a refresh no longer found.
    fn refuses_agent(&mut self) -> bool {
        let gone = self.unavailable_agent.as_deref() == Some(self.selected_tool());
        if !gone && !self.available_tools.is_empty() {
            return false;
        }
        let others = self.available_tools.len() > 1 && self.fork_seed.is_none();
        self.error_message = Some(if gone {
            let next = if others {
                "Pick another agent, or set it up again."
            } else {
                "Set it up again to create the session."
            };
            format!("{} is not available any more. {next}", self.selected_tool())
        } else {
            super::no_agent_error(self.selected_profile())
        });
        let fields = self.field_indices();
        let row = if gone && others {
            fields.tool
        } else {
            fields.profile
        };
        if row != FieldIndices::ABSENT {
            self.focused_field = row;
        }
        true
    }

    fn build_submit_result(&self) -> DialogResult<NewSessionData> {
        let title_value = self.title.value().trim();
        let final_title = title_value.to_string();
        let title_typed = !title_value.is_empty() && title_value != self.suggested_title.trim();
        let worktree_value = self.worktree_branch.value().trim();
        let worktree_branch = if self.worktree_enabled && !worktree_value.is_empty() {
            Some(worktree_value.to_string())
        } else {
            None
        };
        let base_value = self.base_branch.value().trim();
        let base_branch =
            if self.worktree_enabled && self.create_new_branch && !base_value.is_empty() {
                Some(base_value.to_string())
            } else {
                None
            };
        let takes_source_sandbox = self.takes_source_sandbox();
        let own_sandbox = self.sandbox_enabled && !takes_source_sandbox;
        DialogResult::Submit(NewSessionData {
            plugin_revision: None,
            profile: self.selected_profile().to_string(),
            title: final_title,
            title_typed,
            // Scratch sends an empty path; the server provisions the dir.
            path: if self.scratch {
                String::new()
            } else {
                path_input::expand_tilde(self.path.value().trim())
            },
            group: self.group.value().trim().to_string(),
            tool: self.selected_tool().to_string(),
            worktree_enabled: !self.scratch && self.worktree_enabled,
            worktree_branch,
            create_new_branch: self.create_new_branch,
            base_branch,
            extra_repo_paths: if !self.scratch && self.worktree_enabled {
                self.workspace_repos.clone()
            } else {
                Vec::new()
            },
            workspace: !self.scratch && self.worktree_enabled && self.workspace_effective(),
            sandbox: self.sandbox_enabled,
            sandbox_image: if takes_source_sandbox {
                String::new()
            } else {
                self.sandbox_image.value().trim().to_string()
            },
            yolo_mode: self.effective_yolo(),
            mcp_access: self.mcp_access,
            extra_env: if own_sandbox && self.extra_env_overridden {
                self.extra_env.clone()
            } else {
                Vec::new()
            },
            hook_env: if own_sandbox {
                self.hook_env.entries.clone()
            } else {
                Vec::new()
            },
            extra_args: self.extra_args.value().trim().to_string(),
            command_override: self.command_override.value().trim().to_string(),
            scratch: self.scratch,
            fork_seed: self.fork_seed.clone(),
            structured: self.structured_enabled && self.structured_capable,
            initial_prompt: (!self.prompt.value().trim().is_empty())
                .then(|| self.prompt.value().to_string()),
            issue_text: self.sent_issue_text().map(str::to_owned),
            suggestion: self
                .prompt_origin
                .as_ref()
                .and_then(|origin| origin.suggestion.clone()),
        })
    }

    fn check_path_and_submit(&mut self) -> DialogResult<NewSessionData> {
        // Before the question: a retried lookup can reseed the toggles.
        if self.submission_blocked_by_unresolved_overrides() || self.asks_about_weaker() {
            return DialogResult::Continue;
        }
        // The server provisions the scratch dir, so no path check.
        if !self.scratch {
            let path_str = self.path.value().trim().to_string();
            let resolved = path_input::expand_tilde(&path_str);
            if !std::path::Path::new(&resolved).exists() {
                self.confirm_create_dir = Some(false);
                return DialogResult::Continue;
            }
        }
        if !self.validate_structured() {
            return DialogResult::Continue;
        }
        self.build_submit_result()
    }

    fn handle_confirm_create_dir_key(&mut self, key: KeyEvent) -> DialogResult<NewSessionData> {
        match confirm_answer(&mut self.confirm_create_dir, key) {
            Some(true) => self.try_create_dir_and_submit(),
            Some(false) => {
                self.focused_field = self.path_field();
                DialogResult::Continue
            }
            None => DialogResult::Continue,
        }
    }

    fn try_create_dir_and_submit(&mut self) -> DialogResult<NewSessionData> {
        if self.refuses_agent()
            || !self.validate_structured()
            || self.submission_blocked_by_unresolved_overrides()
            || self.asks_about_weaker()
        {
            return DialogResult::Continue;
        }
        let path_str = self.path.value().trim().to_string();
        let resolved = path_input::expand_tilde(&path_str);
        match std::fs::create_dir_all(&resolved) {
            Ok(()) => self.build_submit_result(),
            Err(e) => {
                self.error_message = Some(format!("Failed to create directory: {}", e));
                self.focused_field = self.path_field();
                DialogResult::Continue
            }
        }
    }
}

/// Feeds `key` to an open inline confirm, closing it once answered.
fn confirm_answer(confirm: &mut Option<bool>, key: KeyEvent) -> Option<bool> {
    let selected = confirm.as_mut()?;
    let answer = match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => true,
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => false,
        KeyCode::Enter => *selected,
        KeyCode::Left | KeyCode::Char('h') => {
            *selected = true;
            return None;
        }
        KeyCode::Right | KeyCode::Char('l') => {
            *selected = false;
            return None;
        }
        KeyCode::Tab => {
            *selected = !*selected;
            return None;
        }
        _ => return None,
    };
    *confirm = None;
    Some(answer)
}

fn recent_picker() -> ListPicker {
    ListPicker::new("Recent projects").with_action("Tab", "browse", KeyCode::Tab)
}

/// The path New Session opens on: the working directory when it is in a git repo,
/// otherwise the last launched project. With neither, the user picks one.
fn seed_path(cwd: String, cwd_in_repo: bool, last_path: Option<String>) -> Option<String> {
    if cwd_in_repo {
        Some(cwd)
    } else {
        last_path
    }
}

/// Project paths of `sessions`, most recently used first, once each. A worktree
/// session counts as its main repo and a workspace as its repos; scratch sessions
/// have no project.
fn recent_session_paths<'a>(sessions: impl IntoIterator<Item = &'a Instance>) -> Vec<String> {
    let mut sessions: Vec<&Instance> = sessions.into_iter().filter(|i| !i.scratch).collect();
    sessions.sort_by_key(|i| std::cmp::Reverse(i.last_accessed_at.unwrap_or(i.created_at)));
    let mut paths: Vec<String> = Vec::new();
    for inst in sessions {
        let session_paths: Vec<&String> = match (&inst.workspace_info, &inst.worktree_info) {
            (Some(ws), _) => ws
                .repos
                .iter()
                .map(|repo| {
                    if repo.main_repo_path.is_empty() {
                        &repo.source_path
                    } else {
                        &repo.main_repo_path
                    }
                })
                .collect(),
            (None, Some(wt)) => vec![&wt.main_repo_path],
            (None, None) => vec![&inst.project_path],
        };
        for path in session_paths {
            if !path.is_empty() && !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }
    paths
}

/// Recent session paths, then registered projects not already listed.
fn recent_projects(session_paths: &[String], projects: &[crate::session::Project]) -> Vec<String> {
    let mut items = session_paths.to_vec();
    for project in projects {
        if !items.contains(&project.path) {
            items.push(project.path.clone());
        }
    }
    items
}

fn last_browse_dir() -> Option<String> {
    let cfg = load_config().ok().flatten()?;
    let path = cfg.app_state.last_browse_dir?;
    if path.is_dir() {
        Some(path.to_string_lossy().to_string())
    } else {
        None
    }
}

fn persist_last_browse_dir(selected: &str) {
    let path = std::path::PathBuf::from(selected);
    let dir = if path.is_dir() {
        path
    } else if let Some(parent) = path.parent() {
        parent.to_path_buf()
    } else {
        return;
    };
    let result = update_app_state(|state| {
        state.last_browse_dir = Some(dir);
    });
    if let Err(e) = result {
        tracing::warn!(target: "tui.dialog", "Failed to save last_browse_dir: {}", e);
    }
}
