//! Daemon-side selection for CLI creation requests.

use anyhow::{bail, Context, Result};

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
    Ok(*crate::cli::resolve_session(selector, &rows)?)
}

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

pub(crate) fn unknown_agent_message<'a>(
    description: &str,
    custom_agents: impl Iterator<Item = &'a str>,
) -> String {
    let mut names = crate::agents::agent_names();
    names.extend(custom_agents);
    names.sort_unstable();
    names.dedup();
    format!(
        "{description}\nSupported built-in and configured custom agents: {}",
        names.join(", ")
    )
}

struct InheritedSandbox {
    image: String,
    extra_env: Vec<String>,
    hook_env: Vec<String>,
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
            "--fork-from cannot be combined with --structured-view or --agent"
        );
        anyhow::ensure!(
            !body.scratch
                && !body.worktree_enabled
                && body.worktree_branch.is_none()
                && !body.create_new_branch
                && !body.sandbox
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
        inherited_sandbox = Some(if source.is_sandboxed() {
            let info = source.sandbox_info.as_ref();
            Some(InheritedSandbox {
                image: info.map(|i| i.image.clone()).unwrap_or_default(),
                extra_env: info.and_then(|i| i.extra_env.clone()).unwrap_or_default(),
                hook_env: info
                    .map(|i| i.before_start_hook_env.clone())
                    .unwrap_or_default(),
            })
        } else {
            None
        });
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
        resolve_cli_parent(&rows, &profile, parent, Some(body.sandbox))?;
    }
    Ok((body, warnings))
}

/// The canonical tool the creation path would launch for this selection.
pub(crate) fn resolve_offer_tool(
    explicit_tool: &str,
    inherited_tool: Option<&str>,
    config: &crate::session::Config,
) -> String {
    let bundled_tool = |name: &str| name.trim() == crate::acp::quickstart::BUNDLED_AGENT;
    let normalize_tool = |name: &str| {
        if bundled_tool(name) {
            Some(crate::acp::quickstart::BUNDLED_AGENT.to_string())
        } else {
            crate::agents::resolve_tool_name(name).map(str::to_owned)
        }
    };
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
    let explicit = explicit_tool.trim();
    if !explicit.is_empty() {
        let resolved = if config
            .session
            .custom_agents
            .get(explicit)
            .is_some_and(|command| !command.trim().is_empty())
        {
            explicit.to_owned()
        } else if let Some(tool) = normalize_tool(explicit) {
            tool
        } else if let Ok(tool) = plugin_tool(explicit) {
            tool
        } else {
            explicit.to_owned()
        };
        return resolved;
    }
    let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config.session);
    let mut resolved = inherited_tool
        .map(str::to_owned)
        .or_else(|| {
            config.session.default_tool.as_deref().and_then(|name| {
                if config
                    .session
                    .custom_agents
                    .get(name)
                    .is_some_and(|command| !command.trim().is_empty())
                    || available.available_list().iter().any(|tool| tool == name)
                {
                    Some(name.to_owned())
                } else {
                    normalize_tool(name).or_else(|| plugin_tool(name).ok())
                }
            })
        })
        .or_else(|| available.available_list().first().cloned())
        .unwrap_or_else(|| "claude".to_owned());
    if !config.session.custom_agents.contains_key(&resolved) {
        if let Some(name) = normalize_tool(&resolved) {
            resolved = name;
        }
    }
    resolved
}

/// Whether a session in `path` is sandboxed when its caller did not say: the project's own
/// setting, then the configured default, given an available runtime.
pub(crate) fn default_sandbox(profile: &str, path: &std::path::Path) -> Result<bool> {
    let config = crate::session::config::repo_config::resolve_config_with_repo(profile, path)?;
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
    // cannot refuse the request. Forks keep their source's agent and the profile's sandbox default.
    let needs_project_agent = body.tool.trim().is_empty() && options.command.is_none();
    let needs_project_sandbox = !(body.sandbox || options.no_sandbox);
    if !body.scratch && inherited_tool.is_none() && (needs_project_agent || needs_project_sandbox) {
        if let Some(project) = crate::session::projects::find_by_canonical_path_strict(
            profile,
            std::path::Path::new(&body.path),
        )? {
            if let Some(tool) = project.overrides.default_tool {
                config.session.default_tool = Some(tool);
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
            config.session.custom_agents.keys().map(String::as_str),
        )
    };
    let plugin_tool = |command: &str| {
        crate::plugin::agent_integration::resolve_declared_tool(
            &plugin_registry,
            command,
            configured_custom_agents.iter().copied(),
        )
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
    let bundled_tool = |name: &str| name.trim() == crate::acp::quickstart::BUNDLED_AGENT;
    let normalize_tool = |name: &str| {
        if bundled_tool(name) {
            Some(crate::acp::quickstart::BUNDLED_AGENT.to_string())
        } else {
            crate::agents::resolve_tool_name(name).map(str::to_owned)
        }
    };
    let explicit_tool = !body.tool.trim().is_empty() || options.command.is_some();
    if let Some(command) = options.command.as_deref() {
        body.tool = match normalize_tool(command) {
            Some(tool) => tool,
            None => plugin_tool(command).map_err(|held| {
                anyhow::Error::msg(held.unwrap_or_else(|| {
                    unknown_tool(&format!("Unknown tool in command: {command}"))
                }))
            })?,
        };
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
        } else if let Some(tool) = normalize_tool(name) {
            body.tool = tool;
        } else {
            body.tool = match plugin_tool(name) {
                Ok(tool) => tool,
                Err(Some(held)) => bail!(held),
                Err(None) => {
                    anyhow::ensure!(
                        !config.session.custom_agents.contains_key(name),
                        "custom agent '{name}' has an empty command"
                    );
                    bail!(unknown_tool(&format!("Unknown tool: {name}")))
                }
            };
        }
    } else {
        let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config.session);
        body.tool = inherited_tool
            .or_else(|| {
                config.session.default_tool.as_deref().and_then(|name| {
                    if config
                        .session
                        .custom_agents
                        .get(name)
                        .is_some_and(|command| !command.trim().is_empty())
                        || available.available_list().iter().any(|tool| tool == name)
                    {
                        Some(name.to_owned())
                    } else {
                        normalize_tool(name).or_else(|| plugin_tool(name).ok())
                    }
                })
            })
            .or_else(|| available.available_list().first().cloned())
            .unwrap_or_else(|| "claude".to_owned());
        if !config.session.custom_agents.contains_key(&body.tool) {
            if let Some(name) = normalize_tool(&body.tool) {
                body.tool = name;
            }
        }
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
    let bundled_identity =
        super::session_tool_identity(&body.tool, profile, std::path::Path::new(&body.path))
            == Some(super::ToolIdentity::Bundled);
    if bundled_identity {
        if body.view.is_none() {
            body.view = Some(crate::session::View::Structured);
        } else {
            anyhow::ensure!(
                body.view == Some(crate::session::View::Structured),
                "{} runs only in Structured view",
                body.tool
            );
        }
    }
    body.yolo_mode |= config.session.yolo_mode_default;
    if let Some(source_sandbox) = inherited_sandbox {
        match source_sandbox {
            Some(inherited) => {
                body.sandbox = true;
                let explicit =
                    (!inherited.image.trim().is_empty()).then_some(inherited.image.as_str());
                body.sandbox_image = Some(config.sandbox.resolve_image(explicit));
                body.extra_env = inherited.extra_env;
                body.hook_env = inherited.hook_env;
            }
            None => {
                body.sandbox = false;
                body.sandbox_image = None;
            }
        }
    } else {
        body.sandbox |= !options.no_sandbox
            && config.sandbox.enabled_by_default
            && crate::containers::get_container_runtime().is_available();
        if body.sandbox {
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
            sandboxed: body.sandbox,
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
            {
                bail!("{error}");
            }
            warnings.push(format!("{error}; using terminal view"));
            if !bundled_identity {
                body.view = Some(crate::session::View::Terminal);
            }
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
                && config
                    .acp
                    .starts_structured_for(agent, crate::session::config::AutoView::Terminal)
                && crate::session::builder::structured::tool_acp_capable(agent, &config)
        }
    };
    if body.agent_effort.is_some() && !starts_structured {
        bail!("--effort needs the structured view; pass --agent or --structured-view");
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

    /// A dev plugin's agent, which `aoe serve --remote` keeps inactive, is refused with that
    /// cause rather than as an unknown tool, and resolves once the exposure ends. A name that
    /// would stay ambiguous without the exposure is unknown either way.
    #[test]
    #[serial_test::serial]
    fn a_dev_plugin_agent_held_by_remote_exposure_names_the_cause() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::session::test_support::install_overlapping_agent_plugins();
        // An empty command declares no custom agent, so the plugin's keeps the name.
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("zzdev".into(), " ".into());
        })
        .unwrap();
        let create = |tool: &str, command: Option<&str>| {
            let body: CreateSessionBody =
                serde_json::from_value(serde_json::json!({ "path": repo, "tool": tool })).unwrap();
            let options = crate::daemon::CliCreationOptions {
                command: command.map(str::to_owned),
                ..Default::default()
            };
            resolve_host_creation(body, options, None, None, "default")
                .map(|(body, _)| body.tool)
                .map_err(|error| format!("{error:#}"))
        };
        let grok = "zzgrok-cli comes from dev plugin agent-of-empires.zzgrok,";
        {
            let _remote = crate::plugin::RemoteExposureGuard::new();
            for (tool, command, prefix) in [
                ("zzgrok-cli", None, grok),
                ("zzgrok", None, grok),
                ("", Some("zzgrok --flag"), grok),
                (
                    "zzdev",
                    None,
                    "zzdev comes from dev plugin agent-of-empires.zzdev,",
                ),
                ("zzshared", None, "Unknown tool: zzshared\n"),
                (
                    "",
                    Some("zzshared --flag"),
                    "Unknown tool in command: zzshared --flag\n",
                ),
            ] {
                let refused = create(tool, command).expect_err("refused under exposure");
                assert!(
                    refused.starts_with(prefix),
                    "{tool:?} {command:?}: {refused}"
                );
            }
        }
        for tool in ["zzgrok-cli", "zzgrok"] {
            assert_eq!(create(tool, None), Ok("zzgrok-cli".to_string()));
        }
        assert!(create("zzshared", None).is_err());
    }

    /// A project default of the bundled agent stays that agent, not the agent
    /// that owns a substring of its name, and an explicit unknown tool is refused.
    #[test]
    #[serial_test::serial]
    fn a_project_default_of_the_bundled_agent_creates_structured_not_cursor() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::session::update_config(|config| {
            config.session.default_tool = Some("claude".into());
            config.acp.structured_view = crate::session::config::StructuredView::Terminal;
        })
        .unwrap();
        let scope = crate::session::ProjectScope::Global;
        let mut project = crate::session::Project::new("repo", repo.to_string_lossy(), scope);
        project.overrides.default_tool = Some(crate::acp::quickstart::BUNDLED_AGENT.into());
        crate::session::projects::add("default", scope, project, false).unwrap();

        let body: CreateSessionBody =
            serde_json::from_value(serde_json::json!({ "path": repo, "tool": "" })).unwrap();
        let (body, _) = resolve_host_creation(body, Default::default(), None, None, "default")
            .expect("a project default of the bundled agent resolves");
        assert_eq!(body.tool, crate::acp::quickstart::BUNDLED_AGENT);
        assert_eq!(body.view, Some(crate::session::View::Structured));

        let body: CreateSessionBody = serde_json::from_value(
            serde_json::json!({ "path": repo, "tool": crate::acp::quickstart::BUNDLED_AGENT }),
        )
        .unwrap();
        let (body, _) = resolve_host_creation(body, Default::default(), None, None, "default")
            .expect("an explicit bundled agent resolves");
        assert_eq!(body.tool, crate::acp::quickstart::BUNDLED_AGENT);
        assert_eq!(body.view, Some(crate::session::View::Structured));

        let body: CreateSessionBody = serde_json::from_value(
            serde_json::json!({ "path": repo, "tool": "definitely-unknown-tool" }),
        )
        .unwrap();
        let refused = match resolve_host_creation(body, Default::default(), None, None, "default") {
            Ok(_) => panic!("an unknown tool is refused"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            refused.contains("Unknown tool: definitely-unknown-tool"),
            "{refused}"
        );
        assert!(
            refused.contains("Supported built-in and configured custom agents:"),
            "{refused}"
        );
    }

    /// A built-in name stays built-in when a plugin command runs the same binary.
    #[test]
    #[serial_test::serial]
    fn a_built_in_name_stays_built_in_when_a_plugin_command_runs_it() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        crate::session::test_support::write_stub_adapter(bin.path(), "claude");
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf()).chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .unwrap();
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);
        crate::tmux::invalidate_agent_availability();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config.acp.structured_view = crate::session::config::StructuredView::Terminal;
        })
        .unwrap();
        let manifest = r#"id = "aoe.tui"
name = "Acme TUI"
version = "1.0.0"
api_version = 44
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "acme-tui"
command = "claude --settings acme.json"
provider_versions = [">=1.0.0"]
"#;
        crate::session::test_support::install_agent_plugin("aoe.tui", manifest);
        let resolve = |tool: &str, command: Option<&str>| {
            let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
                "path": home.path(),
                "tool": tool,
                "cli": { "command": command },
            }))
            .unwrap();
            resolve_host_creation(body, Default::default(), None, None, "default")
                .expect("tool resolves")
                .0
                .tool
        };
        assert_eq!(resolve("claude", None), "claude");
        assert_eq!(resolve("", Some("claude --settings acme.json")), "claude");
        assert_eq!(resolve("acme-tui", None), "acme-tui");
        let config = crate::session::config::Config::default();
        assert_eq!(resolve_offer_tool("claude", None, &config), "claude");
        assert_eq!(resolve_offer_tool("acme-tui", None, &config), "acme-tui");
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
    fn resolve_sandbox(
        mut request: serde_json::Value,
        no_sandbox: bool,
        inherited_tool: Option<&str>,
    ) -> Result<bool> {
        if request["tool"].is_null() {
            request["tool"] = "".into();
        }
        let options = crate::daemon::CliCreationOptions {
            no_sandbox,
            ..Default::default()
        };
        let body = serde_json::from_value(request).unwrap();
        resolve_host_creation(
            body,
            options,
            inherited_tool.map(str::to_owned),
            None,
            "default",
        )
        .map(|(body, _)| body.sandbox)
    }

    /// Everything but a plain session in the project itself keeps the default.
    #[cfg(unix)]
    fn assert_the_project_setting_replaces_the_default(default: bool) {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _runtime = crate::session::test_support::probing_container_runtime(home.path());
        let repo = project_with_sandbox(home.path(), default, Some(!default));
        for (case, request, inherited_tool, expected) in [
            ("no project", json!({ "path": home.path() }), None, default),
            (
                "scratch",
                json!({ "path": repo, "scratch": true }),
                None,
                default,
            ),
            ("fork", json!({ "path": repo }), Some("claude"), default),
            ("project", json!({ "path": repo }), None, !default),
        ] {
            let sandboxed = resolve_sandbox(request, false, inherited_tool).unwrap();
            assert_eq!(sandboxed, expected, "{case}");
        }
        crate::session::projects::update_overrides(
            "default",
            crate::session::ProjectScope::Global,
            "repo",
            |overrides| overrides.sandbox_enabled = None,
        )
        .unwrap();
        let sandboxed = resolve_sandbox(json!({ "path": repo }), false, None).unwrap();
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
    fn a_project_with_the_sandbox_on_creates_a_host_session_without_a_container_runtime() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _runtime = crate::session::test_support::failing_container_runtime(home.path());
        let repo = project_with_sandbox(home.path(), false, Some(true));
        assert!(!resolve_sandbox(serde_json::json!({ "path": repo }), false, None).unwrap());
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
            let sandboxed = resolve_sandbox(request, no_sandbox, None).unwrap();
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
        assert!(resolve_sandbox(boxed, false, None).unwrap(), "-s");
        assert!(
            !resolve_sandbox(request.clone(), true, None).unwrap(),
            "--no-sandbox"
        );
        let refused = resolve_sandbox(request, false, None).expect_err("no sandbox flag");
        assert!(
            format!("{refused:#}").contains("projects.json"),
            "{refused:#}"
        );
    }

    /// A reserved takeover of a bundled fallback is plugin-owned, so a one-off
    /// command override is refused unless the tool configures its own override.
    #[test]
    #[serial_test::serial]
    fn a_takeover_of_a_fallback_refuses_a_command_override_like_any_plugin_agent() {
        let home = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        for tool in ["claude", "omp"] {
            let manifest = format!(
                "id = \"aoe.cli-{tool}\"\nname = \"Takeover\"\nversion = \"1.0.0\"\napi_version = 21\n\n[[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n[agent_integrations.launch]\noneshot_flag = \"-p\"\n"
            );
            crate::session::test_support::install_agent_plugin(
                &format!("aoe.cli-{tool}"),
                &manifest,
            );
            assert!(crate::agents::get_agent(tool).is_none());
            let resolve = |override_command: &str| {
                let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
                    "path": home.path(), "scratch": true, "tool": tool,
                    "command_override": override_command
                }))
                .unwrap();
                resolve_host_creation(body, Default::default(), None, None, "default")
            };

            let refused = match resolve("false") {
                Ok(_) => panic!("a plugin-owned {tool} must refuse an override"),
                Err(error) => error.to_string(),
            };
            assert!(
                refused.contains("--cmd-override cannot be used"),
                "{refused}"
            );

            crate::session::update_config(|config| {
                config
                    .session
                    .agent_command_override
                    .insert(tool.into(), "true".into());
            })
            .unwrap();
            assert_eq!(resolve("false").unwrap().0.tool, tool);

            crate::session::update_config(|config| {
                config.session.agent_command_override.clear();
            })
            .unwrap();
            std::fs::remove_dir_all(
                crate::plugin::plugins_dir()
                    .unwrap()
                    .join(format!("aoe.cli-{tool}")),
            )
            .unwrap();
            crate::session::update_config(|config| {
                config.plugins.remove(&format!("aoe.cli-{tool}"));
            })
            .unwrap();
            crate::plugin::reload_registry();
            // The fallback is back, so the override is no longer plugin-owned; the
            // host either has the binary or refuses for its absence.
            assert!(crate::agents::get_agent(tool).is_some());
            match resolve("false") {
                Ok((body, _)) => assert_eq!(body.tool, tool),
                Err(error) => assert!(
                    error
                        .to_string()
                        .contains("is not installed on the Daemon host"),
                    "{error}"
                ),
            }
        }
    }

    /// A takeover hides `omp` from listings, but a configured wrapper detected
    /// as `omp` still names a real identity, so `--tool` must accept it.
    #[test]
    #[serial_test::serial]
    fn a_takeover_keeps_a_configured_wrapper_detectable_as_omp() {
        let home = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("work-omp".into(), "omp --verbose".into());
            config
                .session
                .agent_detect_as
                .insert("work-omp".into(), "omp".into());
        })
        .unwrap();
        let resolve = || {
            let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
                "path": home.path(), "scratch": true, "tool": "work-omp"
            }))
            .unwrap();
            resolve_host_creation(body, Default::default(), None, None, "default")
        };
        let accepted = || {
            resolve()
                .expect("a wrapper detected as omp is a known agent")
                .0
                .tool
        };

        assert_eq!(accepted(), "work-omp");

        crate::session::test_support::install_omp_takeover("omp-next");
        assert!(crate::agents::get_agent("omp").is_none());
        assert_eq!(accepted(), "work-omp");

        crate::session::update_config(|config| {
            config
                .session
                .agent_detect_as
                .insert("work-omp".into(), "no-such-agent".into());
        })
        .unwrap();
        let refused = match resolve() {
            Ok(_) => panic!("an unknown alias stays unknown"),
            Err(error) => format!("{error:#}"),
        };
        assert!(refused.contains("Unknown agent_detect_as"), "{refused}");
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
mod workspace_tests {
    use super::wants_workspace;

    #[test]
    fn workspace_flag_overrides_the_setting() {
        let cases = [
            (None, false, true, true, false, false),
            (None, false, true, true, true, true),
            (None, false, true, false, true, false),
            (None, false, false, true, true, false),
            (None, true, true, true, true, false),
            (Some(true), false, true, true, false, true),
            (Some(true), false, true, false, false, true),
            (Some(false), false, true, true, true, false),
        ];
        for (flag, generated, worktree, new_branch, default, want) in cases {
            assert_eq!(
                wants_workspace(flag, generated, worktree, new_branch, default),
                want,
                "{flag:?} generated={generated} worktree={worktree} new_branch={new_branch} default={default}"
            );
        }
    }
}

#[cfg(test)]
mod parent_sandbox_tests {
    use super::*;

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
        let state = crate::server::test_support::build_test_app_state(vec![sandboxed.clone()]);
        let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "path": project.path(),
            "tool": "",
            "profile": "test",
            "cli": { "fork_source": sandboxed.id },
        }))
        .unwrap();

        let (resolved, _) = resolve_cli_creation(&state, body, "test").await.unwrap();
        assert!(resolved.sandbox);
        assert_eq!(resolved.sandbox_image.as_deref(), Some("custom-fork-img:1"));
        assert_eq!(resolved.extra_env, vec!["EXTRA_VAR=from_parent"]);
        assert_eq!(resolved.hook_env, vec!["HOOK_VAR=from_parent"]);
    }
}
