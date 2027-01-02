//! Daemon-side selection for CLI creation requests.

use anyhow::{bail, Context, Result};
use aoe_daemon_client::lookup_session;

use crate::daemon::CreateSessionBody;
use crate::session::Instance;

pub(crate) fn resolve_cli_session<'a>(
    rows: &'a [Instance],
    profile: &str,
    selector: &str,
) -> Result<&'a Instance> {
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.effective_profile() == profile)
        .collect();
    lookup_session(selector, rows.iter().copied().enumerate())
        .map(|(_, row)| row)
        .map_err(|error| anyhow::anyhow!("{}", error.display_for(selector)))
}

/// A tool this Daemon cannot run: its featured plugin is missing, or `--remote` holds its dev plugin.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AgentUnavailable(String);

/// A configured default naming no agent this Daemon can launch, refused with its fix.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct DefaultAgentUnresolved(String);

/// A `--parent` HTTP's create would refuse, with HTTP's code for it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliParentRefused {
    /// Missing, or trashed: HTTP answers both `parent_not_found`.
    #[error("{0}")]
    NotFound(String),
    /// A sandboxed parent takes only sandboxed children.
    #[error("{0}")]
    Sandboxed(String),
}

impl CliParentRefused {
    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "parent_not_found",
            Self::Sandboxed(_) => "parent_sandboxed",
        }
    }
}

/// Resolves and checks a `--parent`. Runs while the request is resolved, before anything is
/// provisioned, so a refusal leaves no worktree, branch or workspace behind.
pub(crate) fn resolve_cli_parent<'a>(
    rows: &'a [Instance],
    profile: &str,
    selector: &str,
    sandboxed: Option<bool>,
) -> std::result::Result<&'a Instance, CliParentRefused> {
    let parent = resolve_cli_session(rows, profile, selector)
        .map_err(|error| CliParentRefused::NotFound(error.to_string()))?;
    if parent.is_trashed() {
        return Err(CliParentRefused::NotFound(format!(
            "Session '{}' is in the trash, so it can't be a parent. Restore it first.",
            parent.title
        )));
    }
    if parent.is_sandboxed() && sandboxed == Some(false) {
        return Err(CliParentRefused::Sandboxed(format!(
            "Session '{}' is sandboxed, so a session under it must be sandboxed too. Pass --sandbox.",
            parent.title
        )));
    }
    Ok(parent)
}

/// `custom_agents` are the runnable ones: those with a command.
pub(crate) fn unknown_agent_message<'a>(
    description: &str,
    registry: &'a crate::plugin::PluginRegistry,
    custom_agents: impl Iterator<Item = &'a str> + Clone,
) -> String {
    let mut names = crate::agents::agent_names();
    names.extend(
        crate::plugin::agent_integration::catalog(
            registry,
            crate::agents::builtin_tool_names(),
            custom_agents.clone(),
        )
        .iter()
        .map(|agent| agent.tool),
    );
    names.extend(custom_agents);
    names.sort_unstable();
    names.dedup();
    format!("{description}\nSupported agents: {}", names.join(", "))
}

/// What a fork of a sandboxed session takes from it.
pub(super) struct InheritedSandbox {
    pub(super) image: String,
    pub(super) extra_env: Vec<String>,
    pub(super) hook_env: Vec<String>,
}

impl From<&crate::session::Instance> for InheritedSandbox {
    fn from(source: &crate::session::Instance) -> Self {
        let info = source.sandbox_info.as_ref();
        Self {
            image: info.map(|i| i.image.clone()).unwrap_or_default(),
            extra_env: info.and_then(|i| i.extra_env.clone()).unwrap_or_default(),
            hook_env: info
                .map(|i| i.before_start_hook_env.clone())
                .unwrap_or_default(),
        }
    }
}

pub(super) async fn resolve_cli_creation(
    state: &super::AppState,
    mut body: CreateSessionBody,
    default_profile: &str,
) -> Result<(CreateSessionBody, Vec<String>)> {
    let Some(mut options) = body.cli.take() else {
        return Ok((body, Vec::new()));
    };
    anyhow::ensure!(
        !state.cityhall_mode,
        "CityHall does not permit CLI creation"
    );
    body.agent_effort = body
        .agent_effort
        .take()
        .map(|effort| effort.trim().to_owned());
    let profile = body.profile.as_deref().unwrap_or(default_profile);
    let mut inherited_tool = None;
    let mut inherited_sandbox: Option<Option<InheritedSandbox>> = None;
    if let Some(selector) = options.fork_source.as_deref() {
        anyhow::ensure!(
            body.view != Some(crate::session::View::Structured) && body.agent_name.is_none(),
            "--fork-from cannot be combined with --agent"
        );
        anyhow::ensure!(
            !body.scratch
                && !body.worktree_enabled
                && body.worktree_branch.is_none()
                && !body.create_new_branch
                && body.sandbox != Some(true)
                && !options.no_sandbox
                && body.extra_env.is_empty()
                && body.hook_env.is_empty()
                && body.command_override.is_empty(),
            "--fork-from cannot use scratch, worktrees, sandbox or --cmd-override"
        );
        let rows = state.instances.read().await;
        let source = resolve_cli_session(&rows, profile, selector)?;
        body.path = source.project_path.clone();
        body.fork_session_id = Some(source.id.clone());
        inherited_tool = Some(source.tool.clone());
        inherited_sandbox = Some(
            source
                .is_sandboxed()
                .then(|| InheritedSandbox::from(source)),
        );
    }
    if let Some(selector) = options.parent.as_deref() {
        let rows = state.instances.read().await;
        let parent = resolve_cli_parent(&rows, profile, selector, None)?;
        body.group = parent.group_path.clone();
        options.parent = Some(parent.id.clone());
    }
    let default_profile = if body.profile.is_none() {
        default_profile.to_owned()
    } else {
        String::new()
    };
    let profile = profile.to_owned();
    let parent = options.parent.clone();
    let (body, warnings) = tokio::task::spawn_blocking(move || {
        resolve_host_creation(
            body,
            options,
            inherited_tool,
            inherited_sandbox,
            &default_profile,
        )
    })
    .await
    .map_err(|error| {
        anyhow::Error::new(crate::server::session_spawn::SessionBuildPanicked(
            error.to_string(),
        ))
    })??;
    if let Some(parent) = parent.as_deref() {
        let rows = state.instances.read().await;
        resolve_cli_parent(&rows, &profile, parent, body.sandbox)?;
    }
    Ok((body, warnings))
}

/// The refusal for a retired bundled agent name that no custom or plugin
/// agent supplies.
fn retired_agent_refusal(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "the bundled agent '{}' was retired; pick another agent, for example with --tool pi",
        name.trim()
    )
}

/// Whether `name` is a configured exact launch identity: a custom agent with a
/// command or a valid `[session.agent_acp_cmd]` adapter. Detection metadata
/// alone does not shadow a built-in alias.
fn configured_agent_name(config: &crate::session::Config, name: &str) -> bool {
    let named = |command: &String| !command.trim().is_empty();
    config.session.custom_agents.get(name).is_some_and(named)
        || config
            .session
            .agent_acp_cmd
            .get(name)
            .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(name, cmd).is_ok())
}

/// Whether the resolved config defines a custom tool under the retired name.
/// Such a choice stays valid for terminal and structured launches.
pub(crate) fn custom_agent_named_retired(config: &crate::session::Config) -> bool {
    configured_agent_name(config, crate::acp::agent_registry::RETIRED_BUNDLED_AGENT)
}

/// Whether `command` launches the retired bundled agent, by its program's
/// file name after any `NAME=value` prefix. Matches `agents::launched_agent`
/// so arguments or a path cannot hide the name from the refusal.
fn is_retired_agent_command(command: &str) -> bool {
    let is_assignment = |word: &str| {
        word.split_once('=').is_some_and(|(key, _)| {
            let mut chars = key.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let Ok(words) = shell_words::split(command) else {
        return command.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT;
    };
    words
        .iter()
        .find(|word| !is_assignment(word))
        .and_then(|program| std::path::Path::new(program).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT)
}

/// The canonical tool the creation path would launch for this selection.
pub(crate) fn resolve_offer_tool(
    explicit_tool: &str,
    inherited_tool: Option<&str>,
    config: &crate::session::Config,
) -> Result<String> {
    let normalize_tool = |name: &str| crate::agents::resolve_tool_name(name).map(str::to_owned);
    let plugin_registry = crate::plugin::registry();
    let configured_custom_agents: Vec<&str> = config
        .session
        .custom_agents
        .iter()
        .filter(|(_, command)| !command.trim().is_empty())
        .map(|(name, _)| name.as_str())
        .collect();
    let plugin_tool = |command: &str| {
        crate::plugin::agent_integration::resolve_declared_tool(
            &plugin_registry,
            command,
            configured_custom_agents.iter().copied(),
        )
    };
    let plugin_name = |name: &str| {
        crate::plugin::agent_integration::resolve_declared_name(
            &plugin_registry,
            name,
            configured_custom_agents.iter().copied(),
        )
    };
    let explicit = explicit_tool.trim();
    if !explicit.is_empty() {
        if explicit == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT
            && !configured_agent_name(config, explicit)
        {
            return match plugin_tool(explicit) {
                Ok(tool) => Ok(tool),
                Err(_) => Err(retired_agent_refusal(explicit)),
            };
        }
        let resolved = if configured_agent_name(config, explicit) {
            explicit.to_owned()
        } else if let Some(tool) = normalize_tool(explicit) {
            tool
        } else if let Ok(tool) = plugin_tool(explicit) {
            tool
        } else {
            explicit.to_owned()
        };
        return Ok(resolved);
    }
    let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config.session);
    let defaults = available.implicit_default_list(config);
    let resolved = match inherited_tool {
        Some(tool) => crate::agents::resolve_inherited_tool(
            &config.session,
            tool.to_owned(),
            available.available_list(),
        )?,
        None => match crate::agents::resolve_session_default(&config.session, &defaults) {
            Ok(tool) => tool,
            Err(crate::agents::DefaultToolError::Unresolved { name, .. }) => name,
            Err(crate::agents::DefaultToolError::NoneAvailable(error)) => return Err(error),
        },
    };
    if resolved.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT
        && !configured_agent_name(config, resolved.trim())
    {
        return match plugin_name(&resolved) {
            Ok(tool) => Ok(tool),
            Err(_) => Err(retired_agent_refusal(&resolved)),
        };
    }
    Ok(resolved)
}

/// Whether a session in `path` is sandboxed when its caller did not say: the project's own
/// setting, then the configured default, given an available runtime.
pub(crate) fn default_sandbox(profile: &str, path: &std::path::Path) -> Result<bool> {
    let config = crate::session::config::repo_config::resolve_config_with_repo(profile, path)?;
    if config.sandbox.required {
        return Ok(true);
    }
    let enabled = crate::session::projects::find_by_canonical_path_strict(profile, path)?
        .and_then(|project| project.overrides.sandbox_enabled)
        .unwrap_or(config.sandbox.enabled_by_default);
    Ok(enabled && crate::containers::get_container_runtime().is_available())
}

fn resolve_host_creation(
    mut body: CreateSessionBody,
    options: crate::daemon::CliCreationOptions,
    inherited_tool: Option<String>,
    inherited_sandbox: Option<Option<InheritedSandbox>>,
    default_profile: &str,
) -> Result<(CreateSessionBody, Vec<String>)> {
    let profile = body.profile.as_deref().unwrap_or(default_profile);
    let mut warnings = Vec::new();
    let mut original_repos = if body.create_new_branch && !body.repo_bases.is_empty() {
        vec![std::path::PathBuf::from(&body.path)]
    } else {
        Vec::new()
    };
    if !body.scratch {
        let path = std::path::Path::new(&body.path)
            .canonicalize()
            .with_context(|| format!("Failed to resolve Daemon host path: {}", body.path))?;
        anyhow::ensure!(path.is_dir(), "Path is not a directory: {}", path.display());
        crate::session::builder::ensure_not_purging(&path)?;
        body.path = path.to_string_lossy().into_owned();
    }
    let mut config = if body.scratch {
        crate::session::config::profile_config::resolve_config(profile)?
    } else {
        crate::session::config::repo_config::resolve_config_with_repo(
            profile,
            std::path::Path::new(&body.path),
        )?
    };
    // Skipped when the agent and sandbox are already decided, so an unreadable registry
    // cannot refuse the request. Forks inherit their source's agent and sandbox decision.
    let needs_project_agent = body.tool.trim().is_empty() && options.command.is_none();
    let needs_project_sandbox = !(body.sandbox == Some(true) || options.no_sandbox);
    let mut default_source = "session.default_tool".to_owned();
    if !body.scratch && inherited_tool.is_none() && (needs_project_agent || needs_project_sandbox) {
        if let Some(project) = crate::session::projects::find_by_canonical_path_strict(
            profile,
            std::path::Path::new(&body.path),
        )? {
            if let Some(tool) = project.overrides.default_tool {
                if tool.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT
                    && !custom_agent_named_retired(&config)
                {
                    warnings.push(format!(
                        "The default_tool of project '{}' names the retired agent 'aoe-agent'; \
                         using the profile default instead.",
                        project.name
                    ));
                } else {
                    config.session.default_tool = Some(tool);
                    default_source = format!("The default_tool of project '{}'", project.name);
                }
            }
            if let Some(enabled) = project.overrides.sandbox_enabled {
                config.sandbox.enabled_by_default = enabled;
            }
        }
    }
    if !options.projects.is_empty() {
        body.extra_repo_paths.extend(
            crate::session::projects::resolve_names(profile, &options.projects)?
                .into_iter()
                .map(|project| project.path),
        );
    }
    body.workspace = wants_workspace(
        options.workspace,
        options.generated_name,
        body.worktree_branch
            .as_deref()
            .is_some_and(|b| !b.trim().is_empty()),
        body.create_new_branch,
        config.worktree.workspace_by_default,
    );
    if !original_repos.is_empty() {
        original_repos.extend(body.extra_repo_paths.iter().map(std::path::PathBuf::from));
        let mut pairs: Vec<_> = std::mem::take(&mut body.repo_bases)
            .into_iter()
            .map(|pair| (pair.repo, pair.base_branch))
            .collect();
        let mono_repo = body.extra_repo_paths.is_empty();
        if mono_repo {
            let main = crate::git::GitWorktree::find_main_repo(std::path::Path::new(&body.path))?
                .canonicalize()
                .context("Failed to resolve the principal repository on the Daemon host")?;
            let alias = &original_repos[0];
            for (selector, _) in &mut pairs {
                let selected = selector.trim();
                if alias.as_os_str() == selected
                    || alias
                        .file_name()
                        .is_some_and(|name| name == std::ffi::OsStr::new(selected))
                {
                    *selector = main.to_string_lossy().into_owned();
                }
            }
            original_repos[0] = main;
        }
        body.repo_bases =
            crate::session::builder::resolve_repo_base_selectors(&original_repos, &pairs)?
                .into_iter()
                .map(|(path, base_branch)| {
                    // A workspace plans from the launch path, which may be a linked worktree.
                    let path = if mono_repo && body.workspace {
                        std::path::PathBuf::from(&body.path)
                    } else if mono_repo {
                        path
                    } else {
                        path.canonicalize().context(
                            "Failed to resolve a repository base selector on the Daemon host",
                        )?
                    };
                    Ok(crate::daemon::RepoBaseInput {
                        repo: path.to_string_lossy().into_owned(),
                        base_branch,
                    })
                })
                .collect::<Result<_>>()?;
    }
    for path in &mut body.extra_repo_paths {
        if !std::path::Path::new(path).is_dir() {
            return Err(anyhow::Error::new(
                crate::session::builder::BuildRefusal::WorkingDirMissing(path.clone()),
            )
            .context(format!(
                "Repository path does not exist or is not a directory: {path}"
            )));
        }
        *path = std::path::Path::new(path)
            .canonicalize()
            .context("Failed to resolve an additional repository on the Daemon host")?
            .to_string_lossy()
            .into_owned();
    }
    anyhow::ensure!(
        body.extra_repo_paths.is_empty()
            || body
                .worktree_branch
                .as_deref()
                .is_some_and(|b| !b.trim().is_empty()),
        "--repo/--project requires --worktree to specify a branch"
    );
    anyhow::ensure!(
        !options.generated_name || body.extra_repo_paths.is_empty(),
        "--generated-name does not apply to multi-repo workspaces"
    );
    anyhow::ensure!(
        !options.generated_name || options.workspace != Some(true),
        "--generated-name does not apply to a workspace"
    );
    let configured_custom_agents: Vec<&str> = config
        .session
        .custom_agents
        .iter()
        .filter(|(_, command)| !command.trim().is_empty())
        .map(|(name, _)| name.as_str())
        .collect();
    let plugin_registry = crate::plugin::registry();
    let unknown_tool = |description: &str| {
        unknown_agent_message(
            description,
            &plugin_registry,
            configured_custom_agents.iter().copied(),
        )
    };
    let plugin_tool = |command: &str| {
        crate::plugin::agent_integration::resolve_declared_tool(
            &plugin_registry,
            command,
            configured_custom_agents.iter().copied(),
        )
    };
    // Only `-t` and `--cmd` take a command, so a configured default is looked up as a name.
    let missing_plugin = |name: &str, command: bool| {
        let executable = command
            .then(|| crate::plugin::agent_integration::command_executable(name))
            .flatten();
        super::create::missing_plugin_message(
            &plugin_registry,
            executable.as_deref().unwrap_or(name),
        )
    };
    let default_fix = format!("\n{default_source} names it: change it, or pass --tool <tool>.");
    // `from_default` names the configured default the name came from, and the fix.
    let unresolved_tool = |name: &str, from_default: bool| {
        let fix = if from_default {
            default_fix.as_str()
        } else {
            ""
        };
        let message = if name.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT
            && !configured_agent_name(&config, name.trim())
        {
            format!(
                "the bundled agent '{}' was retired; pick another agent{fix}",
                name.trim()
            )
        } else if config.session.custom_agents.contains_key(name) {
            format!("custom agent '{name}' has an empty command{fix}")
        } else if let Some(message) = missing_plugin(name, !from_default) {
            return anyhow::Error::new(AgentUnavailable(format!("{message}{fix}")));
        } else if let Some(message) =
            crate::plugin::agent_integration::inactive_provider_message(&plugin_registry, name)
        {
            format!("{message}{fix}")
        } else {
            unknown_tool(&format!("Unknown tool: {name}{fix}"))
        };
        if from_default {
            anyhow::Error::new(DefaultAgentUnresolved(message))
        } else {
            anyhow::Error::msg(message)
        }
    };
    let plugin_owned = |name: &str| {
        if config
            .session
            .agent_command_override
            .get(name)
            .is_some_and(|command| !command.trim().is_empty())
        {
            return false;
        }
        crate::plugin::agent_integration::declared_agent(
            plugin_registry.clone(),
            name,
            configured_custom_agents.iter().copied(),
        )
        .is_some()
    };
    // The bundled agent is not a registered tool, so the substring match below would
    // turn its name into the agent that owns its alias. Name it exactly first.
    let normalize_tool = |name: &str| crate::agents::resolve_tool_name(name).map(str::to_owned);
    let explicit_tool = !body.tool.trim().is_empty() || options.command.is_some();
    if let Some(command) = options.command.as_deref() {
        if config
            .session
            .custom_agents
            .get(command.trim())
            .is_some_and(|configured| !configured.trim().is_empty())
            || configured_agent_name(&config, command.trim())
        {
            body.tool = command.trim().to_owned();
        } else if is_retired_agent_command(command) {
            body.tool = match plugin_tool(command) {
                Ok(tool) => tool,
                Err(Some(held)) => return Err(anyhow::Error::new(AgentUnavailable(held))),
                Err(None) => return Err(retired_agent_refusal(command)),
            };
        } else {
            body.tool = match normalize_tool(command) {
                Some(tool) => tool,
                None => plugin_tool(command).map_err(|held| match held {
                    Some(held) => anyhow::Error::new(AgentUnavailable(held)),
                    None => missing_plugin(command, true)
                        .map(|message| anyhow::Error::new(AgentUnavailable(message)))
                        .unwrap_or_else(|| {
                            anyhow::Error::msg(unknown_tool(&format!(
                                "Unknown tool in command: {command}"
                            )))
                        }),
                })?,
            };
        }
        if command.trim().contains(' ')
            && body.command_override.is_empty()
            && config.session.resolve_tool_command(&body.tool).is_empty()
        {
            body.command_override = command.to_owned();
        }
    } else if !body.tool.trim().is_empty() {
        let name = body.tool.trim();
        if config
            .session
            .custom_agents
            .get(name)
            .is_some_and(|command| !command.trim().is_empty())
        {
            anyhow::ensure!(
                body.command_override.is_empty(),
                "--cmd-override cannot be used with configured custom agent --tool selections"
            );
            if let Some(detect_as) = config
                .session
                .agent_detect_as
                .get(name)
                .filter(|name| !name.trim().is_empty())
            {
                anyhow::ensure!(
                    crate::agents::native_definition(detect_as).is_some(),
                    "Unknown agent_detect_as for custom agent '{name}'"
                );
            }
            body.tool = name.to_owned();
        } else if configured_agent_name(&config, name) {
            body.tool = name.to_owned();
        } else if name == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT {
            body.tool = match plugin_tool(name) {
                Ok(tool) => tool,
                Err(Some(held)) => return Err(anyhow::Error::new(AgentUnavailable(held))),
                Err(None) => return Err(retired_agent_refusal(name)),
            };
        } else if let Some(tool) = normalize_tool(name) {
            body.tool = tool;
        } else {
            body.tool = match plugin_tool(name) {
                Ok(tool) => tool,
                Err(Some(held)) => return Err(anyhow::Error::new(AgentUnavailable(held))),
                Err(None) => return Err(unresolved_tool(name, false)),
            };
        }
    } else {
        let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config.session);
        let defaults = available.implicit_default_list(&config);
        body.tool = match inherited_tool {
            Some(tool) => crate::agents::resolve_inherited_tool(
                &config.session,
                tool,
                available.available_list(),
            )?,
            None => crate::agents::resolve_session_default(&config.session, &defaults).map_err(
                |error| match error {
                    crate::agents::DefaultToolError::Unresolved {
                        held: Some(held), ..
                    } => anyhow::Error::new(DefaultAgentUnresolved(format!("{held}{default_fix}"))),
                    crate::agents::DefaultToolError::Unresolved { name, held: None } => {
                        unresolved_tool(&name, true)
                    }
                    crate::agents::DefaultToolError::NoneAvailable(error) => error,
                },
            )?,
        };
    }
    // Every selection path lands here with its canonical tool, so this one check
    // rejects the override for explicit and implicit plugin selections alike.
    if !body.command_override.is_empty() && plugin_owned(&body.tool) {
        anyhow::bail!("--cmd-override cannot be used with a plugin-provided agent");
    }
    if explicit_tool {
        let configured = config.session.resolve_tool_command(&body.tool);
        if options.command.is_some() && !configured.is_empty() {
            let binary = aoe_plugin_api::agent_integration::launch_prefix(&configured)
                .and_then(|(prefix, _)| prefix.last().map(|word| (*word).to_owned()))
                .or_else(|| shell_words::split(&configured).ok()?.into_iter().next())
                .context("Configured agent command is empty")?;
            anyhow::ensure!(
                crate::tmux::is_binary_on_path(&binary),
                "Configured agent binary is unavailable on the Daemon host: {binary}"
            );
        } else if let Some(agent) = crate::agents::get_agent(&body.tool).filter(|_| {
            !config
                .session
                .custom_agents
                .get(&body.tool)
                .is_some_and(|command| !command.trim().is_empty())
        }) {
            anyhow::ensure!(
                crate::tmux::is_agent_available(agent),
                "Agent '{}' is not installed on the Daemon host. Install with: {}",
                agent.binary,
                agent.install_hint
            );
        }
    }
    body.yolo_mode |= config.session.yolo_mode_default;
    if let Some(source_sandbox) = inherited_sandbox {
        match source_sandbox {
            Some(inherited) => {
                body.sandbox = Some(true);
                let explicit =
                    (!inherited.image.trim().is_empty()).then_some(inherited.image.as_str());
                body.sandbox_image = Some(config.sandbox.resolve_image(explicit));
                body.extra_env = inherited.extra_env;
                body.hook_env = inherited.hook_env;
            }
            None => {
                body.sandbox = Some(false);
                body.sandbox_image = None;
            }
        }
    } else {
        let sandbox = body.sandbox == Some(true)
            || !options.no_sandbox
                && (config.sandbox.required
                    || config.sandbox.enabled_by_default
                        && crate::containers::get_container_runtime().is_available());
        body.sandbox = Some(sandbox);
        if sandbox {
            body.sandbox_image = Some(
                config
                    .sandbox
                    .resolve_image(body.sandbox_image.take().as_deref()),
            );
        }
    }
    if body.view == Some(crate::session::View::Structured) {
        use crate::session::builder::structured::{
            preparation_hooks_apply, validate_structured_choice, StructuredChoice,
        };
        let profile_hooks = crate::session::config::profile_config::resolve_config(profile)?.hooks;
        let choice = StructuredChoice {
            tool: &body.tool,
            agent_name: body.agent_name.as_deref(),
            command_override: &body.command_override,
            sandboxed: body.sandbox == Some(true),
            project_path: (!(body.scratch
                || body.worktree_enabled
                || !body.extra_repo_paths.is_empty()))
            .then(|| std::path::Path::new(&body.path)),
            preparation_hooks: &|| {
                preparation_hooks_apply(
                    &profile_hooks,
                    std::path::Path::new(&body.path),
                    body.scratch,
                    body.trust_hooks,
                    body.skip_on_create,
                )
            },
        };
        if let Err(error) = validate_structured_choice(&choice, &config) {
            if matches!(
                error,
                crate::session::builder::structured::StructuredChoiceError::NotCapable(_)
            ) || body.agent_name.is_some()
                || body.agent_effort.is_some()
                || !crate::session::builder::structured::has_terminal_command(
                    &body.tool,
                    &body.command_override,
                    &config,
                )
            {
                bail!("{error}");
            }
            warnings.push(format!("{error}; using terminal view"));
            body.view = Some(crate::session::View::Terminal);
        }
    }
    if body
        .agent_effort
        .as_deref()
        .is_some_and(|effort| effort.trim().is_empty())
    {
        bail!("--effort cannot be empty");
    }
    // An omitted view takes the Agent's configured default, so `--effort` is judged against
    // the view the Session will open in rather than the one the caller left unset.
    let starts_structured = match body.view {
        Some(view) => view == crate::session::View::Structured,
        // A fork keeps the terminal view an omitted view has always meant.
        None => {
            let agent = body
                .agent_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&body.tool);
            !super::names_a_fork_source(&body)
                && config.acp.structured_view.is_offered()
                && crate::session::builder::structured::tool_acp_capable(agent, &config)
                && crate::acp::agent_policy::AgentPolicy::load().allows(agent)
                && (body.command_override.trim().is_empty()
                    && config
                        .session
                        .launch_command_for(&body.tool)
                        .trim()
                        .is_empty()
                    || config
                        .acp
                        .starts_structured_for(agent, crate::session::config::AutoView::Terminal))
        }
    };
    if body.agent_effort.is_some() && !starts_structured {
        bail!("--effort needs the structured view; pass --agent");
    }
    if let Some(effort) = body.agent_effort.as_deref() {
        let agent = body
            .agent_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&body.tool);
        let choices = crate::acp::option_catalog::thought_level_choices(agent);
        if choices.is_empty() {
            warnings.push(format!("no known effort choices for ACP agent `{agent}`; passing `{effort}` through unchecked"));
        } else {
            anyhow::ensure!(
                choices.iter().any(|choice| choice == effort),
                "effort `{effort}` is not offered by ACP agent `{agent}`. Valid values: {}",
                choices.join(", ")
            );
        }
    }
    body.cli = Some(options);
    Ok((body, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn an_unknown_agent_lists_only_the_plugin_agents_that_can_run() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir();
        for (id, tool) in [("acme.on", "helper-on"), ("acme.off", "helper-off")] {
            let manifest = format!(
                "id = \"{id}\"\nname = \"Helper\"\nversion = \"1.0.0\"\napi_version = 19\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}\"\n"
            );
            crate::session::test_support::install_agent_plugin(id, &manifest);
        }
        crate::session::update_config(|config| {
            config.plugins.get_mut("acme.off").unwrap().enabled = false;
        })
        .unwrap();
        crate::plugin::reload_registry();

        let message = unknown_agent_message(
            "Unknown tool: nope",
            &crate::plugin::registry(),
            ["mine"].into_iter(),
        );
        let (_, listed) = message.split_once("Supported agents: ").unwrap();
        let listed: Vec<_> = listed.split(", ").collect();
        for (name, times) in [
            ("claude", 1),
            ("mine", 1),
            ("helper-on", 1),
            ("helper-off", 0),
        ] {
            assert_eq!(
                listed.iter().filter(|n| **n == name).count(),
                times,
                "{name}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn plugin_owned_override_follows_the_configured_command() {
        let home = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.path()),
            ("XDG_CONFIG_HOME", home.path()),
            ("USERPROFILE", home.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let manifest = r#"id = "acme.cli-override"
name = "CLI override"
version = "1.0.0"
api_version = 19
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "plugin-helper"
command = "true"
provider_versions = ["^18"]
"#;
        let dir = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.cli-override");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.cli-override".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: vec!["session.integration".into()],
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
            config.session.default_tool = Some("plugin-helper".into());
        })
        .unwrap();
        crate::plugin::reload_registry();

        for configured in ["", "   ", "true"] {
            crate::session::update_config(|config| {
                config
                    .session
                    .agent_command_override
                    .insert("plugin-helper".into(), configured.into());
            })
            .unwrap();
            for tool in ["plugin-helper", ""] {
                let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
                    "path": home.path(), "tool": tool, "command_override": "false"
                }))
                .unwrap();
                let result = resolve_host_creation(body, Default::default(), None, None, "default");
                if configured.trim().is_empty() {
                    assert!(result
                        .err()
                        .expect("plugin-owned override must be rejected")
                        .to_string()
                        .contains("--cmd-override cannot be used"));
                } else {
                    let (body, _) = result.unwrap();
                    assert_eq!(body.tool, "plugin-helper");
                    assert_eq!(body.command_override, "false");
                }
            }
        }
    }

    /// A registered project's agent outranks the profile's default, and a path
    /// outside the registry keeps the profile's.
    #[test]
    #[serial_test::serial]
    fn a_project_agent_outranks_the_profile_default_for_cli_creation() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::session::update_config(|config| {
            for name in ["profile-agent", "project-agent"] {
                config
                    .session
                    .custom_agents
                    .insert(name.into(), "true".into());
            }
            config.session.default_tool = Some("profile-agent".into());
        })
        .unwrap();
        let scope = crate::session::ProjectScope::Global;
        let mut project = crate::session::Project::new("repo", repo.to_string_lossy(), scope);
        project.overrides.default_tool = Some("project-agent".into());
        crate::session::projects::add("default", scope, project, false).unwrap();

        let created = |path: &std::path::Path| {
            let body: CreateSessionBody =
                serde_json::from_value(serde_json::json!({ "path": path, "tool": "" })).unwrap();
            resolve_host_creation(body, Default::default(), None, None, "default")
                .expect("an implicit tool creation resolves")
                .0
                .tool
        };
        assert_eq!(created(&repo), "project-agent");
        assert_eq!(created(home.path()), "profile-agent");
    }

    /// A configured default that only contains an agent's name or alias is kept as typed.
    #[test]
    #[serial_test::serial]
    fn a_default_that_only_contains_an_agent_name_is_kept_as_typed() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        for (default, tool) in [
            ("retired-agent", "retired-agent"),
            ("lenovo-claude", "lenovo-claude"),
        ] {
            let mut config = crate::session::Config::default();
            config.session.default_tool = Some(default.into());
            let resolved = resolve_offer_tool("", None, &config).unwrap();
            assert_eq!(resolved, tool, "{default}");
        }
    }

    /// The retired bundled agent name must not fall through to Cursor's
    /// `agent` alias, and must be refused for tool, command and default paths.
    #[test]
    #[serial_test::serial]
    fn retired_bundled_agent_is_refused_instead_of_matching_cursor() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let config = crate::session::Config::default();
        let err = resolve_offer_tool("aoe-agent", None, &config).unwrap_err();
        assert!(err.to_string().contains("retired"), "{err}");

        let body: CreateSessionBody =
            serde_json::from_value(serde_json::json!({ "path": home.path(), "tool": "aoe-agent" }))
                .unwrap();
        let err = resolve_host_creation(body, Default::default(), None, None, "default")
            .err()
            .expect("retired tool is refused");
        assert!(err.to_string().contains("retired"), "{err}");

        for command in [
            "aoe-agent",
            "aoe-agent --flag",
            "/usr/local/bin/aoe-agent",
            "FOO=1 aoe-agent --flag",
        ] {
            let body: CreateSessionBody =
                serde_json::from_value(serde_json::json!({ "path": home.path(), "tool": "" }))
                    .unwrap();
            let options = crate::daemon::CliCreationOptions {
                command: Some(command.into()),
                ..Default::default()
            };
            let err = resolve_host_creation(body, options, None, None, "default")
                .err()
                .expect("retired command is refused");
            assert!(err.to_string().contains("retired"), "{command}: {err}");
        }
    }

    /// A valid exact ACP identity named like the retired bundled agent stays
    /// selectable on the offer, `--tool` and `--cmd` paths; a name with no
    /// configured identity is still refused.
    #[test]
    #[serial_test::serial]
    fn a_configured_retired_name_is_kept_on_every_tool_path() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config
                .session
                .agent_acp_cmd
                .insert("aoe-agent".into(), "my-acp --stdio".into());
        })
        .unwrap();
        let config =
            crate::session::config::repo_config::resolve_config_with_repo("default", home.path())
                .unwrap();
        assert_eq!(
            resolve_offer_tool("aoe-agent", None, &config).unwrap(),
            "aoe-agent"
        );
        let body: CreateSessionBody =
            serde_json::from_value(serde_json::json!({ "path": home.path(), "tool": "aoe-agent" }))
                .unwrap();
        let (resolved, _) = resolve_host_creation(body, Default::default(), None, None, "default")
            .expect("exact ACP identity resolves");
        assert_eq!(resolved.tool, "aoe-agent");
        let command_body: CreateSessionBody =
            serde_json::from_value(serde_json::json!({ "path": home.path(), "tool": "" })).unwrap();
        let options = crate::daemon::CliCreationOptions {
            command: Some("aoe-agent".into()),
            ..Default::default()
        };
        let (resolved, _) = resolve_host_creation(command_body, options, None, None, "default")
            .expect("exact ACP command resolves");
        assert_eq!(resolved.tool, "aoe-agent");
    }

    /// Detection metadata alone must not shadow a built-in alias on any tool path.
    #[test]
    #[serial_test::serial]
    fn detection_metadata_does_not_shadow_a_builtin_alias() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config
                .session
                .agent_detect_as
                .insert("open-code".into(), "opencode".into());
            config
                .session
                .custom_agents
                .insert("opencode".into(), "/bin/true".into());
        })
        .unwrap();
        let config =
            crate::session::config::repo_config::resolve_config_with_repo("default", home.path())
                .unwrap();
        assert_eq!(
            resolve_offer_tool("open-code", None, &config).unwrap(),
            "opencode"
        );
        let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "path": home.path(), "tool": "open-code"
        }))
        .unwrap();
        let (resolved, _) = resolve_host_creation(body, Default::default(), None, None, "default")
            .expect("the alias resolves to its built-in");
        assert_eq!(resolved.tool, "opencode");
    }

    /// An exact ACP-only tool name must not be matched as a substring of a built-in agent name.
    #[test]
    #[serial_test::serial]
    fn an_exact_acp_only_tool_wins_over_a_substring_match() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config
                .session
                .agent_acp_cmd
                .insert("claude-review".into(), "claude-agent-acp".into());
        })
        .unwrap();
        let config =
            crate::session::config::repo_config::resolve_config_with_repo("default", home.path())
                .unwrap();
        assert_eq!(
            resolve_offer_tool("claude-review", None, &config).unwrap(),
            "claude-review"
        );
        let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "path": home.path(), "tool": "claude-review"
        }))
        .unwrap();
        let resolved = resolve_host_creation(body, Default::default(), None, None, "default")
            .expect("an ACP-only tool resolves")
            .0;
        assert_eq!(resolved.tool, "claude-review");
    }

    /// Sets the sandbox default and registers `repo` with a project setting.
    #[cfg(unix)]
    fn project_with_sandbox(
        home: &std::path::Path,
        default: bool,
        setting: Option<bool>,
    ) -> std::path::PathBuf {
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::session::update_config(|config| config.sandbox.enabled_by_default = default)
            .unwrap();
        let scope = crate::session::ProjectScope::Global;
        let mut project = crate::session::Project::new("repo", repo.to_string_lossy(), scope);
        project.overrides.sandbox_enabled = setting;
        crate::session::projects::add("default", scope, project, false).unwrap();
        repo
    }

    #[cfg(unix)]
    fn resolve_sandbox(mut request: serde_json::Value, no_sandbox: bool) -> Result<bool> {
        if request["tool"].is_null() {
            request["tool"] = "".into();
        }
        let options = crate::daemon::CliCreationOptions {
            no_sandbox,
            ..Default::default()
        };
        let body = serde_json::from_value(request).unwrap();
        resolve_host_creation(body, options, None, None, "default")
            .map(|(body, _)| body.sandbox == Some(true))
    }

    /// Everything but a plain session in the project itself keeps the default.
    #[cfg(unix)]
    fn assert_the_project_setting_replaces_the_default(default: bool) {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _runtime = crate::session::test_support::probing_container_runtime(home.path());
        let repo = project_with_sandbox(home.path(), default, Some(!default));
        for (case, request, expected) in [
            ("no project", json!({ "path": home.path() }), default),
            ("scratch", json!({ "path": repo, "scratch": true }), default),
            ("project", json!({ "path": repo }), !default),
        ] {
            let sandboxed = resolve_sandbox(request, false).unwrap();
            assert_eq!(sandboxed, expected, "{case}");
        }
        crate::session::projects::update_overrides(
            "default",
            crate::session::ProjectScope::Global,
            "repo",
            |overrides| overrides.sandbox_enabled = None,
        )
        .unwrap();
        let sandboxed = resolve_sandbox(json!({ "path": repo }), false).unwrap();
        assert_eq!(sandboxed, default, "project without a setting");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_project_with_the_sandbox_off_creates_a_host_session_when_the_default_is_on() {
        assert_the_project_setting_replaces_the_default(true);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_project_with_the_sandbox_on_creates_a_sandboxed_session_when_the_default_is_off() {
        assert_the_project_setting_replaces_the_default(false);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_sandbox_flag_wins_over_the_project_setting() {
        use serde_json::json;
        for (flag, request, no_sandbox, expected) in [
            ("-s", json!({ "sandbox": true }), false, true),
            (
                "--sandbox-image",
                json!({ "sandbox": true, "sandbox_image": "img" }),
                false,
                true,
            ),
            ("--no-sandbox", json!({}), true, false),
        ] {
            let home = tempfile::tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(home.path());
            let _runtime = crate::session::test_support::probing_container_runtime(home.path());
            let mut request = request;
            request["path"] = json!(project_with_sandbox(
                home.path(),
                !expected,
                Some(!expected)
            ));
            let sandboxed = resolve_sandbox(request, no_sandbox).unwrap();
            assert_eq!(sandboxed, expected, "{flag}");
        }
    }

    /// The project decides the sandbox when no flag does, so an explicit tool alone
    /// does not skip the registry. No runtime is available: the refusal must not
    /// depend on one.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_unreadable_project_registry_refuses_a_request_without_a_sandbox_flag() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _runtime = crate::session::test_support::failing_container_runtime(home.path());
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("explicit-agent".into(), "true".into());
        })
        .unwrap();
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("projects.json"),
            "{ not json",
        )
        .unwrap();

        let request = json!({ "path": repo, "tool": "explicit-agent" });
        let boxed = json!({ "path": repo, "tool": "explicit-agent", "sandbox": true });
        assert!(resolve_sandbox(boxed, false).unwrap(), "-s");
        assert!(
            !resolve_sandbox(request.clone(), true).unwrap(),
            "--no-sandbox"
        );
        let refused = resolve_sandbox(request, false).expect_err("no sandbox flag");
        assert!(
            format!("{refused:#}").contains("projects.json"),
            "{refused:#}"
        );
    }
}

/// An explicit flag wins over the setting. The setting only applies to a
/// worktree session creating its branch: attaching reuses the branch's existing
/// checkout, which a workspace cannot. `--generated-name` opts out because a
/// workspace directory ignores the title.
fn wants_workspace(
    flag: Option<bool>,
    generated_name: bool,
    has_worktree: bool,
    create_new_branch: bool,
    workspace_by_default: bool,
) -> bool {
    flag.unwrap_or(workspace_by_default && has_worktree && create_new_branch && !generated_name)
}

#[cfg(test)]
mod parent_sandbox_tests {
    use super::*;

    #[test]
    fn cli_parent_ambiguity_lists_only_candidates_in_the_selected_profile() {
        let row = |id: &str, title: &str, profile: &str| {
            let mut row = Instance::new(title, "/repo");
            row.id = id.into();
            row.source_profile = profile.into();
            row
        };
        let rows = [
            row("pick-z", "last", "work"),
            row("pick-a", "fi\x1brst", "work"),
            row("fallback", "pick", "work"),
            row("pick", "private", "other"),
        ];

        let refused = resolve_cli_parent(&rows, "work", "pick", None).unwrap_err();
        assert_eq!(refused.code(), "parent_not_found");
        assert_eq!(
            refused.to_string(),
            "Ambiguous session identifier \"pick\" matches 2 sessions:\n  pick-a (first)\n  pick-z (last)\nUse a longer prefix or the full ID."
        );
    }

    #[test]
    fn a_sandboxed_parent_is_refused_only_for_a_known_host_child() {
        let mut boxed = Instance::new("boxed", "/repo");
        boxed.id = "boxed-id".into();
        boxed.source_profile = "work".into();
        boxed.sandbox_info = Some(
            serde_json::from_value(
                serde_json::json!({"enabled": true, "image": "img", "container_name": "boxed"}),
            )
            .unwrap(),
        );
        let rows = [boxed];
        let resolve = |sandboxed| resolve_cli_parent(&rows, "work", "boxed-id", sandboxed);
        assert!(
            resolve(None).is_ok(),
            "the child's sandbox is not resolved yet"
        );
        assert!(resolve(Some(true)).is_ok());
        assert!(matches!(
            resolve(Some(false)),
            Err(CliParentRefused::Sandboxed(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn cli_fork_inherits_source_sandbox_over_project_and_profile_defaults() {
        use serde_json::json;
        for source_sandboxed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(home.path());
            let _runtime = crate::session::test_support::probing_container_runtime(home.path());
            let repo = home.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            crate::session::update_config(|config| {
                config.sandbox.enabled_by_default = !source_sandboxed;
                config
                    .session
                    .custom_agents
                    .insert("fork-agent".into(), "claude".into());
            })
            .unwrap();
            let scope = crate::session::ProjectScope::Global;
            let mut project = crate::session::Project::new("repo", repo.to_string_lossy(), scope);
            project.overrides.sandbox_enabled = Some(!source_sandboxed);
            crate::session::projects::add("default", scope, project, false).unwrap();

            let mut source = Instance::new("source", repo.to_str().unwrap());
            source.id = "source-id".into();
            source.source_profile = "default".into();
            source.tool = "fork-agent".into();
            if source_sandboxed {
                source.sandbox_info = Some(
                    serde_json::from_value(json!({
                        "enabled": true,
                        "image": "source-image:1",
                        "container_name": "source",
                    }))
                    .unwrap(),
                );
            }
            let state = crate::server::test_support::build_test_app_state(vec![source]);
            let plain: CreateSessionBody = serde_json::from_value(json!({
                "path": repo,
                "tool": "fork-agent",
                "cli": {},
            }))
            .unwrap();
            let (plain, _) = resolve_cli_creation(&state, plain, "default")
                .await
                .unwrap();
            assert_eq!(plain.sandbox == Some(true), !source_sandboxed);

            let fork: CreateSessionBody = serde_json::from_value(json!({
                "path": repo,
                "tool": "",
                "cli": { "fork_source": "source-id" },
            }))
            .unwrap();
            let (fork, _) = resolve_cli_creation(&state, fork, "default").await.unwrap();
            assert_eq!(fork.fork_session_id.as_deref(), Some("source-id"));
            assert_eq!(fork.tool, "fork-agent");
            assert_eq!(fork.sandbox == Some(true), source_sandboxed);
            assert_eq!(
                fork.sandbox_image.as_deref(),
                source_sandboxed.then_some("source-image:1")
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cli_fork_inherits_sandbox_image_extra_env_and_hook_env() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("claude-personal".into(), "claude".into());
        })
        .unwrap();

        let mut sandboxed = Instance::new("boxed-src", project.path().to_str().unwrap());
        sandboxed.id = "boxed-src-session".into();
        sandboxed.source_profile = "test".into();
        sandboxed.tool = "claude-personal".into();
        sandboxed.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true,
                "image": "custom-fork-img:1",
                "container_name": "boxed-src",
                "extra_env": ["EXTRA_VAR=from_parent"],
                "before_start_hook_env": ["HOOK_VAR=from_parent"],
            }))
            .unwrap(),
        );
        let mut other_profile = Instance::new("other", project.path().to_str().unwrap());
        other_profile.id = "boxed-src".into();
        other_profile.source_profile = "other".into();
        let state =
            crate::server::test_support::build_test_app_state(vec![other_profile, sandboxed]);
        let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "path": project.path(),
            "tool": "",
            "profile": "test",
            "cli": { "fork_source": "boxed-src" },
        }))
        .unwrap();

        let (resolved, _) = resolve_cli_creation(&state, body, "test").await.unwrap();
        assert_eq!(
            resolved.fork_session_id.as_deref(),
            Some("boxed-src-session")
        );
        assert_eq!(resolved.sandbox, Some(true));
        assert_eq!(resolved.sandbox_image.as_deref(), Some("custom-fork-img:1"));
        assert_eq!(resolved.extra_env, vec!["EXTRA_VAR=from_parent"]);
        assert_eq!(resolved.hook_env, vec!["HOOK_VAR=from_parent"]);
    }
}
