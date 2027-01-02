//! Installing and running agent hooks around a launch.

use super::*;
use crate::session::SessionStore;
use anyhow::bail;

#[derive(Debug, thiserror::Error)]
#[error("agent hook paths have not been approved; run `aoe hooks approve` on the Daemon host before launching this host session")]
pub struct HostHookApprovalRequired;

pub(super) fn require_available_recorded_store(root: &Path, sid: &str) -> Result<()> {
    std::fs::read_dir(root).map(|_| ()).with_context(|| {
        format!("recorded conversation store {} is unavailable; restore access before launching conversation {sid}", root.display())
    }).context(ManagedResumeRefused(ManagedResumeCause::ExecutionContextUnattested))
}

/// `program` is the basename of the executable the launch runs. A bare-token wrapper such as
/// `company-codex` can be the agent itself under another name (a symlink or copy), so the identity
/// hook's ancestor walk must count that name too: otherwise a nested `codex exec` is the only
/// process named like the agent and passes as the pane's own.
pub(super) fn host_launch_env_prefix(
    profile: &str,
    instance_id: &str,
    agent: Option<&crate::agents::AgentDef>,
    program: Option<&str>,
) -> String {
    let has_hooks = agent.is_some_and(|a| a.hook_config.is_some() || a.sidecar_hooks.is_some());

    if has_hooks {
        let hook_bin = std::env::current_exe()
            .expect("current executable is required for host identity hooks");
        let agent_bin = agent.map_or("", |agent| agent.binary);
        let program = program
            .filter(|name| !name.is_empty() && *name != agent_bin)
            .map_or_else(String::new, |name| {
                format!("AOE_AGENT_PROGRAM={} ", shell_escape(name))
            });
        // `$$` is the launch shell, which `exec`s into the agent.
        format!(
            "AOE_PROFILE={} AOE_INSTANCE_ID={} AOE_HOOK_BIN={} AOE_AGENT_PID=$$ AOE_AGENT_BIN={} {program}",
            shell_escape(profile),
            shell_escape(instance_id),
            shell_escape(&hook_bin.to_string_lossy()),
            shell_escape(agent_bin)
        )
    } else {
        String::new()
    }
}

pub(crate) fn generic_host_config_path_for(
    tool_name: &str,
    hook_cfg: &crate::agents::AgentHookConfig<'_>,
    home: &Path,
    session_cfg: &crate::session::config::SessionConfig,
    host_environment: &[String],
) -> std::path::PathBuf {
    if let Some(root) = session_cfg.agent_config_dir_for(tool_name, home) {
        if let Some(file) = Path::new(hook_cfg.settings_rel_path).file_name() {
            return root.join(file);
        }
    }
    match hook_cfg.format {
        crate::agents::HookFormat::CodexJson => {
            crate::hooks::codex_hooks_json_path_in(home, host_environment)
        }
        crate::agents::HookFormat::JsonSettings | crate::agents::HookFormat::JsonNamedGroups => {
            crate::hooks::agent_settings_path_in(home, hook_cfg, host_environment)
        }
    }
}

pub fn sidecar_host_config_path_for(
    tool_name: &str,
    agent: &crate::agents::AgentDef,
    sidecar: &crate::agents::SidecarHooks,
    home: &Path,
    session_cfg: &crate::session::config::SessionConfig,
    host_environment: &[String],
) -> std::path::PathBuf {
    let relative: std::path::PathBuf = Path::new(sidecar.host_config_subpath)
        .components()
        .skip(1)
        .collect();
    if let Some(root) = session_cfg.agent_config_dir_for(tool_name, home) {
        return root.join(relative);
    }
    if agent.name == "cursor" {
        if let Some(root) = crate::session::environment::resolve_host_environment_value(
            host_environment,
            "CURSOR_CONFIG_DIR",
        )
        .filter(|root| !root.is_empty())
        {
            return std::path::PathBuf::from(root).join(relative);
        }
    }
    home.join(sidecar.host_config_subpath)
}

/// What a launch would write into one agent's own host config, and what each
/// hook does. Shared by the TUI approval dialog and `aoe hooks approve`, so
/// both describe the same install from the same resolution.
pub struct HostHookDisclosure {
    pub settings_paths: Vec<String>,
    /// Plugin-declared trust files a launch may write when
    /// `session.pre_trust_agent_folders` is on.
    pub trust_paths: Vec<String>,
    pub hook_commands: Vec<(String, String)>,
    pub needs_codex_trust_note: bool,
    /// Files the installer writes beside `settings_paths`, as
    /// `(what it holds, path)`. A consent covers a write, so a file the
    /// installer creates belongs here even when no event lands in it.
    pub extra_settings_paths: Vec<(String, String)>,

    /// False when the resolved events carry no status, which is what
    /// `agent_hooks = false` leaves behind, and what an agent that
    /// declares no status event leaves behind too.
    pub reports_status: bool,
    /// The agent's own config that turns its hooks off, naming it so the
    /// the disclosure can say which file decides.
    pub disabled_by_agent: Option<std::path::PathBuf>,
}

/// The built-in agent a launch resolves for `tool_name` running `command`.
/// Delegates to `execution_agent_for` rather than repeating its precedence,
/// which matches the command's first word against the built-in binaries
/// before it reads `agent_execution_as`; a copy that cannot see the command
/// misses that. The fallbacks are `Instance::status_agent`'s, and the last of
/// them reads the session's stored alias, which can have drifted from the
/// config this reads.
pub fn host_hook_agent(
    tool_name: &str,
    command: &str,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    Instance::execution_agent_for(tool_name, command, session)
        .ok()
        .or_else(|| crate::agents::get_agent(tool_name))
        .or_else(|| {
            session
                .agent_detect_as
                .get(tool_name)
                .and_then(|alias| crate::agents::get_agent(alias))
        })
}

/// The active plugin declaration that runs `tool` as `command`. It outranks the
/// built-in a command's first word names, as at launch (`Instance::resolved_agent`),
/// so what is disclosed is what is installed.
pub fn host_hook_declared_agent(
    tool_name: &str,
    command: &str,
    session: &crate::session::config::SessionConfig,
) -> Option<crate::plugin::agent_integration::DeclaredAgent> {
    if crate::agents::get_agent(tool_name).is_some()
        || session
            .agent_command_override
            .get(tool_name)
            .is_some_and(|command| !command.trim().is_empty())
    {
        return None;
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        tool_name,
        session
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str()),
    )
    .filter(|agent| agent.contribution().command.as_deref() == Some(command))
}

/// The repo-merged config the creation dialog's disclosure must read. A repo
/// can move `agent_detect_as`, which is where the launcher's agent comes from;
/// the other fields the disclosure reads are repo-denied, so merging costs
/// the paths nothing. `aoe hooks status` has no project and cannot use this.
pub fn host_hook_disclosure_config_with_repo(
    profile: &str,
    project_path: &Path,
) -> crate::session::config::Config {
    crate::session::resolve_config_with_repo_or_warn(profile, project_path)
}

/// The one place a launch's host hook target is chosen: sidecar first, then
/// the agent's own settings file. The disclosure, the pre-launch guard and the
/// installer all select through here, so no caller can name a file the others
/// do not write.
///
/// `routed_root` is the store the launch pins for this session's agent (see
/// `Instance::routed_hook_root`). It replaces the whole config directory, as
/// the agent's config-dir variable does, and outranks both the declared
/// `session.agent_config_dir` and the profile environment; the recorded store
/// is what the launch exports to the agent, so it is what the agent reads.
fn host_hook_config_path(
    tool_name: &str,
    agent: &crate::agents::AgentDef,
    home: &std::path::Path,
    session_config: &crate::session::config::SessionConfig,
    host_environment: &[String],
    routed_root: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if let Some(sidecar) = agent.sidecar_hooks.as_ref() {
        Some(sidecar_host_config_path_for(
            tool_name,
            agent,
            sidecar,
            home,
            session_config,
            host_environment,
        ))
    } else {
        let hook_cfg = agent.hook_config.as_ref()?;
        Some(
            routed_settings_path(routed_root, hook_cfg).unwrap_or_else(|| {
                generic_host_config_path_for(
                    tool_name,
                    hook_cfg,
                    home,
                    session_config,
                    host_environment,
                )
            }),
        )
    }
}

/// The settings file inside a routed store: a config directory replaces the
/// whole `~/.claude`-style directory, so the file keeps only its own name.
fn routed_settings_path(
    routed_root: Option<&std::path::Path>,
    hook_cfg: &crate::agents::AgentHookConfig<'_>,
) -> Option<std::path::PathBuf> {
    Some(routed_root?.join(Path::new(hook_cfg.settings_rel_path).file_name()?))
}

/// The directory `agent` reads its trust file from, `declared` unless its store's variable moves
/// that file: then the store the launch routes, or home when it leaves the variable unset.
fn trust_config_dir(
    agent: &crate::agents::AgentDef,
    home: &Path,
    environment: &[String],
    declared: Option<PathBuf>,
    recorded: Option<(&Path, Option<bool>)>,
) -> Option<PathBuf> {
    use crate::session::capture::store::{resolve, StoreInputs};
    let variable = agent
        .trust
        .and_then(|trust| trust.config_dir_env_var.as_ref());
    let Some(store) = agent
        .native_store
        .filter(|store| variable == Some(&store.config_dir_env))
    else {
        return declared;
    };
    let ambient = crate::hooks::resolve_config_dir_override(&store.config_dir_env, environment)
        .map(PathBuf::from);
    let inputs = StoreInputs {
        recorded,
        declared: declared.as_deref(),
        ambient: ambient.as_deref(),
        home: Some(home),
        container: false,
    };
    let route = resolve(store, &inputs, |path| Ok(path.to_path_buf())).ok()?;
    Some(if route.export {
        route.dir
    } else {
        home.to_path_buf()
    })
}

/// Resolve the disclosure for `tool_name`, which a launch runs as `agent`.
/// `config` is the profile-merged config whose environment and session config
/// decide the paths.
pub fn host_hook_disclosure(
    tool_name: &str,
    agent: &crate::agents::AgentDef,
    config: &crate::session::config::Config,
) -> HostHookDisclosure {
    let mut disclosure = HostHookDisclosure {
        settings_paths: Vec::new(),
        trust_paths: Vec::new(),
        hook_commands: Vec::new(),
        needs_codex_trust_note: false,
        reports_status: false,
        disabled_by_agent: None,
        extra_settings_paths: Vec::new(),
    };
    let host_env = config.environment.as_slice();
    let home = host_home(host_env).unwrap_or_else(|| std::path::PathBuf::from("~"));
    let session_config = &config.session;

    if let Some(trust) = agent.trust {
        disclosure.trust_paths.push(
            crate::hooks::declared_trust_path(
                trust,
                &home,
                host_env,
                trust_config_dir(
                    agent,
                    &home,
                    host_env,
                    session_config.agent_config_dir_for(tool_name, &home),
                    None,
                )
                .as_deref(),
            )
            .to_string_lossy()
            .into_owned(),
        );
    }

    // No session is in scope here, so there is no routed store to apply: the
    // dialog and `aoe hooks approve` name what a launch on the profile's own
    // configuration writes. A session that routes elsewhere is checked against
    // that approval by `ensure_disclosed_host_hook_path`, which carries the
    // routed store into the comparison it approves.
    let Some(path) = host_hook_config_path(tool_name, agent, &home, session_config, host_env, None)
    else {
        return disclosure;
    };
    let is_codex_json = agent
        .hook_config
        .as_ref()
        .is_some_and(|hook_cfg| hook_cfg.format == crate::agents::HookFormat::CodexJson);
    disclosure.needs_codex_trust_note = is_codex_json;
    disclosure
        .settings_paths
        .push(path.to_string_lossy().into_owned());
    // An installer can write more than its config: Hermes pre-approves its
    // shell hooks in a sibling allowlist under the same lock. Resolved from
    // the same path, so a rerouted HOME or a declared config dir moves both.
    if let (Some(sidecar), Some(dir)) = (agent.sidecar_hooks.as_ref(), path.parent()) {
        disclosure
            .extra_settings_paths
            .extend(sidecar.sibling_settings.iter().map(|extra| {
                (
                    extra.label.to_string(),
                    dir.join(extra.file).to_string_lossy().into_owned(),
                )
            }));
    }
    // Only Codex reads a feature flag, and only beside its hooks.json. Kimi
    // names its own `config.toml` but installs its hooks whatever it says, so
    // probing it would drop events a launch still writes.
    disclosure.disabled_by_agent = is_codex_json
        .then(|| crate::hooks::codex_hooks_disabled_at(&path))
        .flatten();

    // Resolved through the installer's own resolver, so status_map overrides
    // apply and the status events drop out with the setting. An event can
    // install both an identity extractor and a status writer, so both effects
    // are disclosed; an event with neither installs nothing and is not listed.
    let mut status_events = 0;
    // A Codex that turned its hooks off installs none, so none is listed; the
    // target stays because the installer still opens the file.
    if disclosure.disabled_by_agent.is_none() {
        for event in
            resolved_host_hook_events(agent, config, config.session.agent_hooks).unwrap_or_default()
        {
            let mut effects = Vec::new();
            if let Some(field) = event.identity_field {
                effects.push(format!(
                    "runs aoe __extract-session-id --field {}{}",
                    crate::hooks::identity_field_name(field),
                    crate::hooks::identity_publisher_arg(event.publisher.as_deref()),
                ));
            }
            if let Some(status) = event.status {
                status_events += 1;
                effects.push(format!("writes \"{status}\""));
            }
            if !effects.is_empty() {
                // The matcher is part of what the installed entry contains, and
                // it is what separates two entries sharing an event name.
                let label = match &event.matcher {
                    Some(matcher) => format!("{} ({matcher})", event.name),
                    None => event.name.clone(),
                };
                disclosure
                    .hook_commands
                    .push((label, effects.join(", and ")));
            }
        }
    }
    // What survives the setting is what this install runs, and that is what
    // both surfaces say.
    disclosure.reports_status = status_events > 0;
    disclosure
}

/// Every agent in the registry whose post-install hook changes something the
/// consent has to name. Registry-wide rather than per-agent: the approval is
/// install-wide, so accepting while creating a Claude session already covers a
/// later Kiro one. Reads no agent config and runs no process, because the binary
/// and the current setting can change between the approval and that launch, so
/// the surfaces state what is permitted rather than what happened today.
pub fn host_hook_post_install_notes() -> Vec<(String, &'static str)> {
    crate::agents::native_agents()
        .filter_map(|agent| {
            let note = agent.sidecar_hooks.as_ref()?.post_install_note?;
            Some((agent.name.to_string(), note))
        })
        .collect()
}

impl Instance {
    /// Run the pre-launch hooks. `progress` selects live streamed output for a
    /// caller that displays it (the daemon create path); without one the hooks
    /// keep their terminal attached and their output captured, so a CLI user
    /// can still answer an interactive prompt. `cancel` stops the sandbox's
    /// container setup, and kills its image pull.
    pub fn run_pre_launch_hooks(
        &mut self,
        skip_on_launch: bool,
        store: &dyn SessionStore,
        progress: Option<&dyn Fn(crate::session::config::repo_config::HookProgress)>,
        launch_generation: Option<u64>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let config = store.configuration(Some(store.storage().profile()))?;
        self.mint_host_session_env(&config)?;
        self.run_launch_hooks(skip_on_launch, store, progress, launch_generation, cancel)
    }

    /// [`Self::run_pre_launch_hooks`] for a launch of the agent: a sandboxed session first
    /// needs its sandbox login (see [`Self::ensure_sandbox_launchable`]), refused before any
    /// hook runs or any container comes up. The creation of a session runs the hooks without
    /// that admission: it launches no agent, and its first launch is admitted on its own.
    pub fn run_agent_launch_hooks(
        &mut self,
        skip_on_launch: bool,
        store: &dyn SessionStore,
        progress: Option<&dyn Fn(crate::session::config::repo_config::HookProgress)>,
        launch_generation: Option<u64>,
    ) -> Result<()> {
        if let Some(generation) = launch_generation {
            self.set_launch_owner(store, generation, None)?;
        }
        if self.is_sandboxed() {
            self.ensure_sandbox_launchable(store)?;
        }
        self.run_pre_launch_hooks(
            skip_on_launch,
            store,
            progress,
            launch_generation,
            &tokio_util::sync::CancellationToken::new(),
        )
    }

    fn run_launch_hooks(
        &mut self,
        skip_on_launch: bool,
        store: &dyn SessionStore,
        progress: Option<&dyn Fn(crate::session::config::repo_config::HookProgress)>,
        launch_generation: Option<u64>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        if self.tool == "omp" && !self.has_command_override() {
            reject_omp_secret_args(&crate::session::config::quote_model_value_in_args(
                &self.extra_args,
            ))?;
        }
        self.with_hook_agent(|this, agent| {
            // A Default target may be cleared by the launch policy after hooks.
            // Its resolved execution is checked at preflight and again at pane birth.
            this.ensure_disclosed_host_hook_path(agent)?;
            if this.is_sandboxed() {
                this.install_agent_hooks(agent, None);
            }
            this.ensure_host_folder_trust(agent);
            Ok::<(), anyhow::Error>(())
        })?;
        self.propagate_managed_skills();
        let on_launch_hooks = if skip_on_launch {
            None
        } else {
            self.resolve_on_launch_hooks(
                store
                    .configuration(Some(store.storage().profile()))?
                    .hooks
                    .on_launch,
            )
        };

        if self.is_sandboxed() {
            self.ensure_container_with_hook_in(
                store,
                cancel,
                launch_generation,
                Self::mint_before_start_env,
            )?;
            if let Some(generation) = launch_generation {
                self.set_launch_owner(store, generation, None)?;
            }
            if let (Some((hook_cmds, from_repo)), Some(sandbox)) =
                (on_launch_hooks.as_ref(), self.sandbox_info.as_ref())
            {
                let hook_env = crate::session::config::repo_config::lifecycle_env_vars(self);
                let workdir = self.hook_container_workdir(*from_repo);
                let result = match progress {
                    Some(progress) => {
                        crate::session::config::repo_config::execute_hooks_in_container_streamed(
                            hook_cmds,
                            &sandbox.container_name,
                            &workdir,
                            Some(progress),
                            &hook_env,
                        )
                    }
                    None => crate::session::config::repo_config::execute_hooks_in_container(
                        hook_cmds,
                        &sandbox.container_name,
                        &workdir,
                        &hook_env,
                    ),
                };
                if let Err(error) = result {
                    if error.chain().any(|cause| {
                        cause
                            .downcast_ref::<crate::session::config::repo_config::HookTimeout>()
                            .is_some()
                    }) {
                        return Err(error);
                    }
                    tracing::warn!(
                        target: "session.store",
                        "on_launch hook failed in container: {}",
                        error
                    );
                }
            }
        } else if let Some((hook_cmds, from_repo)) = on_launch_hooks.as_ref() {
            let hook_env = crate::session::config::repo_config::lifecycle_env_vars(self);
            let hook_path = self.hook_workdir(*from_repo);
            let result = match progress {
                Some(progress) => crate::session::config::repo_config::execute_hooks_streamed(
                    hook_cmds,
                    hook_path,
                    Some(progress),
                    &hook_env,
                ),
                None => crate::session::config::repo_config::execute_hooks(
                    hook_cmds, hook_path, &hook_env,
                ),
            };
            if let Err(error) = result {
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<crate::session::config::repo_config::HookTimeout>()
                        .is_some()
                }) {
                    return Err(error);
                }
                tracing::warn!(target: "session.store", "on_launch hook failed: {}", error);
            }
        }
        Ok(())
    }

    /// A workspace directory holds no repo config, so a workspace reads it from the
    /// launch repo's checkout, which stays first as projects are added.
    pub fn repo_config_path(&self) -> &Path {
        let launch_repo = self.workspace_info.as_ref().and_then(|w| w.repos.first());
        Path::new(launch_repo.map_or(&self.project_path, |repo| &repo.worktree_path))
    }

    /// The path a registered Project is keyed by: the launch repo's main checkout for a
    /// workspace, else [`Self::repo_path`].
    pub fn project_registry_path(&self) -> &str {
        match self.workspace_info.as_ref().and_then(|w| w.repos.first()) {
            Some(repo) => &repo.main_repo_path,
            None => self.repo_path(),
        }
    }

    /// Repo hooks run where their config lives; global and profile hooks run in the
    /// session directory.
    pub fn hook_workdir(&self, from_repo: bool) -> &Path {
        if from_repo {
            self.repo_config_path()
        } else {
            Path::new(&self.project_path)
        }
    }

    pub fn hook_container_workdir(&self, from_repo: bool) -> String {
        let workdir = self.container_workdir();
        let relative = self
            .workspace_info
            .as_ref()
            .filter(|_| from_repo)
            .and_then(|w| self.repo_config_path().strip_prefix(&w.workspace_dir).ok());
        match relative {
            Some(relative) => Path::new(&workdir)
                .join(relative)
                .to_string_lossy()
                .into_owned(),
            None => workdir,
        }
    }

    /// Trusted repository hooks can replace the selected global/profile hooks; the flag
    /// reports whether they did.
    pub(crate) fn resolve_on_launch_hooks(
        &self,
        mut resolved_on_launch: Vec<String>,
    ) -> Option<(Vec<String>, bool)> {
        let mut from_repo = false;
        match crate::session::config::repo_config::check_repo_trust(self.repo_config_path()) {
            Ok(trust) => {
                if let Some(hooks) = trust.hooks.trusted() {
                    if !hooks.on_launch.is_empty() {
                        resolved_on_launch = hooks.on_launch;
                        from_repo = true;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(target: "hooks.guard", session = %self.id, %error,
                    "repo trust check failed; using global on_launch hooks"
                );
            }
        }

        if resolved_on_launch.is_empty() {
            None
        } else {
            Some((resolved_on_launch, from_repo))
        }
    }

    /// Make AoE-managed skills available to the agent this session launches, by
    /// reconciling the managed store into that agent's own skills directory
    /// (#3053). Skills reach an agent only as files on disk, so there is nothing
    /// to forward over a protocol; the copy is the mechanism.
    ///
    /// Off unless the user opted in, because it writes into their real agent
    /// config dirs. Best-effort: a root that is missing, read-only, or holds a
    /// conflicting skill is logged and never blocks the launch. A sandboxed
    /// session gets its own copy from `build_container_config`, which reconciles
    /// into the sandbox dir rather than relying on this host pass.
    pub(super) fn propagate_managed_skills(&self) {
        // Read the global config, not the profile chain.
        let config = crate::session::config::Config::load_or_warn();
        if !config.skills.auto_propagate {
            return;
        }
        let (Some(home), Ok(app_dir)) = (dirs::home_dir(), crate::session::get_app_dir()) else {
            tracing::warn!(target: "session.skills", "skipping skill propagation: no home or app dir");
            return;
        };
        // Auto-propagation uses the agent's default skills directory, not the
        // recorded route. Never create its ancestors while that route is pending.
        let protect_recorded = !self.is_sandboxed()
            && self.resume_intent != ResumeIntent::Cleared
            && self
                .conversation_target()
                .and_then(|(_, binding, _)| binding)
                .is_some_and(|binding| {
                    binding.execution.as_ref().is_some_and(|execution| {
                        execution.filesystem == "host"
                            && crate::session::capture::store::declared_store(&execution.agent)
                                .as_ref()
                                .and_then(crate::session::capture::store::pinned_transcript_layout)
                                .is_some()
                    }) && self.recorded_store_decides(binding)
                });
        let outcomes = if protect_recorded {
            crate::session::skills_model::sync_for_agent_with_parent_policy(
                &home, &app_dir, &self.tool, false,
            )
        } else {
            crate::session::skills_model::sync_for_agent(&home, &app_dir, &self.tool)
        };
        let Some(outcomes) = outcomes else {
            tracing::debug!(target: "session.skills", agent = %self.tool, "no skills location known for agent");
            return;
        };
        crate::session::skills_model::log_sync_outcomes(&self.tool, &outcomes);
    }

    /// Runs `use_agent` with the agent this launch's hooks and trust belong to: the
    /// session's active plugin declaration, else a built-in or bundled one.
    pub(super) fn with_hook_agent<R>(
        &mut self,
        use_agent: impl FnOnce(&mut Self, Option<&crate::agents::AgentDef<'_>>) -> R,
    ) -> R {
        let Some(declared) = self.declared_agent() else {
            let agent = self.status_agent();
            return use_agent(self, agent);
        };
        let mut use_agent = Some(use_agent);
        let result = declared
            .with_definition(|agent| (use_agent.take().expect("called once"))(self, Some(agent)));
        match result {
            Some(result) => result,
            None => {
                let agent = self.status_agent();
                (use_agent.take().expect("declaration yielded no agent"))(self, agent)
            }
        }
    }

    /// The approval half of `ensure_disclosed_host_hook_path`, which a create checks before
    /// it persists the row so the refusal reaches the form instead of the Session.
    pub fn require_host_hook_approval(&mut self) -> Result<()> {
        self.with_hook_agent(|this, agent| {
            let Some(agent) = agent else {
                return Ok(());
            };
            let config = crate::session::config::profile_config::resolve_config_or_warn(
                &this.effective_profile(),
            );
            this.host_hook_approval_check(agent, &config).map(|_| ())
        })
    }

    /// `Ok(false)` when this launch installs no host hooks.
    fn host_hook_approval_check(
        &self,
        agent: &crate::agents::AgentDef<'_>,
        config: &crate::session::config::Config,
    ) -> Result<bool> {
        if self.is_sandboxed()
            || !crate::agents::hook_install_required(agent, config.session.agent_hooks)
        {
            return Ok(false);
        }
        if !host_hooks_acknowledged() {
            return Err(HostHookApprovalRequired.into());
        }
        Ok(true)
    }

    /// The profile config this launch's hooks and folder trust follow. A conversation recorded
    /// before its agent declared a store, or loaded from a looked-up route, launches without
    /// `agent_config_dir`, so they do too.
    fn launch_config(&self, agent: &crate::agents::AgentDef<'_>) -> crate::session::config::Config {
        let mut config = crate::session::config::profile_config::resolve_config_or_warn(
            &self.effective_profile(),
        );
        if self.resumes_unrouted(agent) || (self.is_structured() && self.loads_looked_up_route()) {
            config.session.agent_config_dir.remove(&self.tool);
        }
        // As a terminal launch does with every agent's setting, before it follows symlinks.
        if !self.is_structured() {
            if let Some(dir) = config.session.agent_config_dir.get_mut(&self.tool) {
                let (home, rest) = match dir.strip_prefix("~/") {
                    Some(rest) => ("~/", rest),
                    None => ("", dir.as_str()),
                };
                let rest = crate::git::template::lexical_normalize(Path::new(rest));
                if !rest.starts_with("..") {
                    *dir = format!("{home}{}", rest.display());
                }
            }
        }
        config
    }

    /// The variable of `agent`'s store when the launch collapses `..` in that path before it
    /// follows symlinks. A terminal launch does; a structured one passes the path on as written.
    fn normalized_store_variable<'a>(
        &self,
        agent: &'a crate::agents::AgentDef<'_>,
    ) -> Option<&'a str> {
        if self.is_structured() {
            return None;
        }
        match agent.name {
            "codex" => Some("CODEX_HOME"),
            "cursor" => Some("CURSOR_CONFIG_DIR"),
            _ => agent
                .native_store
                .map(|store| store.config_dir_env.as_str()),
        }
    }

    /// `environment` with each config-dir variable as the agent reads it: a relative one starts at
    /// the agent's working directory, not at the daemon's.
    fn launch_paths(
        &self,
        agent: &crate::agents::AgentDef<'_>,
        mut environment: Vec<String>,
    ) -> Vec<String> {
        let cwd = std::fs::canonicalize(&self.project_path)
            .unwrap_or_else(|_| PathBuf::from(&self.project_path));
        let own = [
            agent
                .hook_config
                .as_ref()
                .and_then(|hooks| hooks.config_dir_env_var),
            agent
                .trust
                .and_then(|trust| trust.config_dir_env_var.as_deref()),
            agent
                .native_store
                .map(|store| store.config_dir_env.as_str()),
        ];
        // The built-in agents' variables, which the other-agent guards read too.
        let builtin = [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "CURSOR_CONFIG_DIR",
            "GEMINI_CLI_TRUSTED_FOLDERS_PATH",
        ];
        let normalized = self.normalized_store_variable(agent);
        for variable in own.into_iter().flatten().chain(builtin) {
            let value = crate::hooks::resolve_config_dir_override(variable, &environment);
            if let Some(value) = value {
                let mut path = cwd.join(value);
                if normalized == Some(variable) {
                    path = crate::git::template::lexical_normalize(&path);
                }
                environment.push(format!("{variable}={}", path.display()));
            }
        }
        environment
    }

    /// Checks again after preparation, which can move the binding (account carry, unwritten
    /// fork), and trusts the folder in the store it moved to. The earlier result stays if this finds no store, fails, or `before_session` moved
    /// the environment's hook path: no check has compared that redirect. Nothing is refused.
    pub(super) fn recheck_hook_path_before_install(&mut self) {
        let checked = self.checked_hook_root.clone();
        let rechecked = self.with_hook_agent(|this, agent| {
            if let Some(agent) = agent {
                let config = this.launch_config(agent);
                this.ensure_hook_path_unmoved(agent, &config.session, None)?;
            }
            this.ensure_disclosed_host_hook_path(agent)
        });
        if let Err(error) = rechecked {
            tracing::warn!(target: "hooks.install", instance = %self.id,
                error = %format_args!("{error:#}"), "could not recheck the hook path");
        }
        self.checked_hook_root = self.checked_hook_root.take().or(checked);
        self.with_hook_agent(|this, agent| this.ensure_host_folder_trust(agent));
    }

    /// Refuses when `before_session` changed which file the hooks go to.
    fn ensure_hook_path_unmoved(
        &self,
        agent: &crate::agents::AgentDef<'_>,
        session: &crate::session::config::SessionConfig,
        routed_root: Option<&std::path::Path>,
    ) -> Result<()> {
        let profile_environment = self.launch_paths(agent, self.profile_host_environment());
        let resolved_environment = self.launch_paths(agent, self.resolved_host_environment());
        let profile_home = host_home(&profile_environment)
            .context("home directory unavailable for disclosed hook path")?;
        let resolved_home = host_home(&resolved_environment)
            .context("home directory unavailable for resolved hook path")?;
        let (disclosed, resolved) = (
            host_hook_config_path(
                &self.tool,
                agent,
                &profile_home,
                session,
                &profile_environment,
                routed_root,
            ),
            host_hook_config_path(
                &self.tool,
                agent,
                &resolved_home,
                session,
                &resolved_environment,
                routed_root,
            ),
        );
        if let (Some(disclosed), Some(resolved)) = (disclosed, resolved) {
            if !same_hook_target(&disclosed, &resolved) {
                bail!(
                    "before_session changed the agent hook path from {} to {}; declare the override in the profile environment before approving",
                    disclosed.display(),
                    resolved.display()
                );
            }
        }
        Ok(())
    }

    fn ensure_disclosed_host_hook_path(
        &mut self,
        agent: Option<&crate::agents::AgentDef<'_>>,
    ) -> Result<()> {
        self.checked_hook_root = None;
        let Some(agent) = agent else {
            return Ok(());
        };
        let config = self.launch_config(agent);
        if !self.host_hook_approval_check(agent, &config)? {
            return Ok(());
        }
        // Both sides carry the store this launch routes, so what is compared
        // is what the installer writes: a `before_session` redirect still has
        // to land on one approved file, and a routed store moves both ends
        // together because the agent reads that store, not either environment.
        let routed_root = self.routed_hook_root(agent);
        self.ensure_hook_path_unmoved(agent, &config.session, routed_root.as_deref())?;
        self.checked_hook_root = routed_root;
        Ok(())
    }

    /// The store this session's agent reads its settings from when the launch
    /// routes one, read from the conversation binding the native execution
    /// routes with: a recorded store outranks the declared config directory and
    /// the ambient variable, and `resolve_native_execution` exports it unless it
    /// is the implicit default that the profile's own path already names.
    ///
    /// The hook target follows that store rather than the profile environment,
    /// which never receives it, so the file hooks are installed into is the
    /// file the agent opens. An agent that routes no store gets no root, and
    /// keeps resolving its config directory from the environment.
    pub(super) fn routed_hook_root(
        &self,
        agent: &crate::agents::AgentDef,
    ) -> Option<std::path::PathBuf> {
        let (store, _) = self.recorded_host_store(agent)?;
        agent.hooks_follow_store().then(|| store.to_path_buf())
    }

    /// The host store `agent`'s conversation recorded, and whether its launch exported it as an
    /// implicit default. A structured view has its own conversation.
    fn recorded_host_store(
        &self,
        agent: &crate::agents::AgentDef,
    ) -> Option<(&Path, Option<bool>)> {
        let execution = if self.is_structured() {
            self.selected_store_execution()?
        } else {
            let (_, binding, _) = self.conversation_target()?;
            let binding =
                binding.filter(|binding| self.recorded_store_decides_for(binding, agent.name))?;
            binding.execution.as_ref()?
        };
        let store = execution.stores.first()?;
        (execution.agent == agent.name && execution.filesystem == "host")
            .then_some((store.as_path(), execution.exported_default_store))
    }

    /// Whether this launch resumes a conversation from before `agent` declared a store.
    fn resumes_unrouted(&self, agent: &crate::agents::AgentDef) -> bool {
        if agent.native_store.is_none() || self.is_sandboxed() {
            return false;
        }
        if self.is_structured() {
            return crate::agents::native_definition(agent.name).is_none()
                && self.acp_session_id.is_some()
                && self.recorded_host_store(agent).is_none();
        }
        self.conversation_target()
            .and_then(|(_, binding, _)| binding)
            .filter(|binding| binding.is_known())
            .and_then(|binding| binding.execution.as_ref())
            .is_some_and(|execution| execution.stores.is_empty())
    }

    /// Routing hooks through a store does not by itself make its parent existing-only.
    fn protects_recorded_root(&self, agent: &crate::agents::AgentDef<'_>) -> bool {
        self.resume_intent != ResumeIntent::Cleared
            && agent
                .native_store
                .and_then(crate::session::capture::store::pinned_transcript_layout)
                .is_some()
    }

    /// A config write into a protected recorded root must never create that root, even
    /// if it disappeared between the launch check and the installer. Compare
    /// both the named parent and the destination of a possibly dangling link.
    fn recorded_hook_parent(&self, agent: &crate::agents::AgentDef<'_>, path: &Path) -> bool {
        let target = crate::hooks::resolved_config_target(path);
        let matches = |root: &Path| {
            let root = crate::hooks::resolved_config_target(root);
            [path.parent(), target.parent()]
                .into_iter()
                .flatten()
                .any(|parent| {
                    let parent = crate::hooks::resolved_config_target(parent);
                    parent
                        .ancestors()
                        .any(|ancestor| ancestor.as_os_str().eq_ignore_ascii_case(root.as_os_str()))
                })
        };
        self.checked_hook_root.as_deref().is_some_and(matches)
            || self
                .recorded_host_store(agent)
                .is_some_and(|(root, _)| matches(root))
    }

    /// Install optional status-reporting agent hooks and mandatory authoritative identity hooks.
    /// `launch` is the prepared execution the command runs in, when there is one.
    pub(super) fn install_agent_hooks(
        &mut self,
        agent: Option<&crate::agents::AgentDef<'_>>,
        launch: Option<&crate::session::ExecutionBinding>,
    ) {
        self.install_agent_hooks_with_recorded_root(agent, launch.map(|binding| (binding, None)));
    }

    pub(super) fn install_agent_hooks_for_prepared(
        &mut self,
        agent: Option<&crate::agents::AgentDef<'_>>,
        launch: Option<&super::execution::NativeExecution>,
    ) {
        self.install_agent_hooks_with_recorded_root(
            agent,
            launch.map(|execution| {
                (
                    &execution.binding,
                    execution
                        .required_recorded_store
                        .as_ref()
                        .map(|(root, _)| root.as_path()),
                )
            }),
        );
    }

    fn install_agent_hooks_with_recorded_root(
        &mut self,
        agent: Option<&crate::agents::AgentDef<'_>>,
        launch: Option<(&crate::session::ExecutionBinding, Option<&Path>)>,
    ) {
        self.identity_publisher_launched = false;
        let Some(agent) = agent else {
            return;
        };
        let config = self.launch_config(agent);
        let agent_hooks_enabled = config.session.agent_hooks;
        if !self.is_sandboxed()
            && crate::agents::hook_install_required(agent, agent_hooks_enabled)
            && !host_hooks_acknowledged()
        {
            tracing::warn!(
                target: "hooks.install",
                instance = %self.id,
                "skipping host hook installation until the user approves the hook paths"
            );
            return;
        }
        let Some(events) = resolved_host_hook_events(agent, &config, agent_hooks_enabled) else {
            return;
        };
        if self.is_sandboxed() {
            return;
        }
        // Cleanup uses the profile's own environment for unrouted paths;
        // a real install has to use what `before_session` left behind.
        let environment = if events.is_empty() {
            self.profile_host_environment()
        } else {
            self.resolved_host_environment()
        };
        let environment = self.launch_paths(agent, environment);
        let Some(home) = host_home(&environment) else {
            return;
        };
        let installed =
            self.install_host_hooks(agent, &home, &config.session, &environment, &events, launch);
        self.identity_publisher_launched =
            events.iter().any(|event| event.identity_field.is_some())
                && installed
                && self.hook_session_publisher_allowed_by_argv();
    }

    /// Install this agent's hooks into its host config file; `true` when they landed where the
    /// launch reads them.
    ///
    /// The target is the one the pre-launch guard approved, selected the same
    /// way: a store the launch routes to this session's agent included, so the
    /// settings file written here is the file the agent reads.
    fn install_host_hooks(
        &self,
        agent: &crate::agents::AgentDef,
        home: &Path,
        session_cfg: &crate::session::config::SessionConfig,
        host_environment: &[String],
        events: &[crate::agents::ResolvedHookEvent],
        launch: Option<(&crate::session::ExecutionBinding, Option<&Path>)>,
    ) -> bool {
        if let Some(sidecar) = agent.sidecar_hooks.as_ref() {
            return self.install_sidecar_host_hooks(
                sidecar,
                home,
                session_cfg,
                host_environment,
                events,
            );
        }
        let Some(hook_cfg) = agent.hook_config.as_ref() else {
            return false;
        };
        // An empty event set removes AoE's hooks, from the store the agent reads too. A real
        // install follows the store the prepared launch opens, if the approval check compared it.
        let pinned_root = launch.and_then(|(_, root)| root);
        let opened = launch
            .map(|(binding, _)| binding)
            .filter(|launch| {
                !events.is_empty()
                    && agent.hooks_follow_store()
                    && launch.agent == agent.name
                    && launch.filesystem == "host"
            })
            .and_then(|launch| launch.stores.first());
        let recorded = events
            .is_empty()
            .then(|| self.routed_hook_root(agent))
            .flatten();
        let routed_root = opened.filter(|store| {
            let checked = self.checked_hook_root.as_deref();
            checked.is_some_and(|checked| same_hook_target(checked, store))
        });
        let routed_root = recorded.as_ref().or(routed_root);
        let Some(path) = host_hook_config_path(
            &self.tool,
            agent,
            home,
            session_cfg,
            host_environment,
            routed_root.map(std::path::PathBuf::as_path),
        ) else {
            return false;
        };
        // A check that compared a routed store never saw the environment's file.
        if routed_root.is_none() && self.checked_hook_root.is_some() {
            let environment = self.launch_paths(agent, self.profile_host_environment());
            let disclosed = host_home(&environment).and_then(|home| {
                host_hook_config_path(&self.tool, agent, &home, session_cfg, &environment, None)
            });
            if !disclosed.is_some_and(|disclosed| same_hook_target(&disclosed, &path)) {
                tracing::warn!(target: "hooks.install", instance = %self.id,
                    path = %path.display(), "skipping hooks: this path was not approved");
                return false;
            }
        }
        let installed = match hook_cfg.format {
            crate::agents::HookFormat::CodexJson => {
                match crate::hooks::install_codex_json_hooks(
                    &path,
                    events,
                    crate::hooks::HookInstallTarget::Host,
                ) {
                    Ok(installed) => installed,
                    Err(error) => {
                        tracing::warn!(target: "session.store", "Failed to install Codex hooks: {}", error);
                        false
                    }
                }
            }
            crate::agents::HookFormat::JsonSettings
            | crate::agents::HookFormat::JsonNamedGroups => {
                // An install replaces every AoE entry in the file, so a plugin
                // must not share a built-in agent's file and strip its hooks.
                if hook_cfg.strict
                    && crate::hooks::is_other_builtin_hook_path(
                        &path,
                        agent.name,
                        home,
                        host_environment,
                        session_cfg,
                    )
                {
                    tracing::warn!(target: "session.store",
                        "Not installing {} hooks into {}: it is another agent's settings file",
                        agent.name, path.display());
                    return false;
                }
                self.install_json_host_hooks(
                    hook_cfg,
                    &path,
                    events,
                    pinned_root.is_some()
                        || (self.protects_recorded_root(agent)
                            && (routed_root.is_some() || self.recorded_hook_parent(agent, &path))),
                )
            }
        };
        // The fallback write stays, but the command reads no publisher from another store.
        installed
            && opened.is_none_or(|store| {
                routed_settings_path(Some(store.as_path()), hook_cfg)
                    .is_some_and(|read| same_hook_target(&read, &path))
            })
    }

    /// Pre-trust this session's worktree in the agent's host config so it does
    /// not open on a folder-trust prompt.
    ///
    /// Sandboxed sessions are handled by `build_container_config` against a
    /// staged config; this writes to the user's real one, so it is opt-in via
    /// `session.pre_trust_agent_folders`. The path is canonicalized because
    /// agents key trust on the resolved directory, not the symlink used to
    /// reach it.
    pub(super) fn ensure_host_folder_trust(&self, agent: Option<&crate::agents::AgentDef<'_>>) {
        if self.is_sandboxed() {
            return;
        }
        let (Some(agent), Some(home)) = (agent, host_home(&self.resolved_host_environment()))
        else {
            return;
        };
        let config = self.launch_config(agent);
        if !config.session.pre_trust_agent_folders {
            return;
        }
        let project_path = std::fs::canonicalize(&self.project_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.project_path.clone());
        let environment = self.launch_paths(agent, self.resolved_host_environment());
        let config_dir = config.session.agent_config_dir_for(&self.tool, &home);
        // One writer per origin: an agent with a trust table (a declaration or the
        // bundled Claude fallback) writes through it; other native agents by name.
        if let Some(trust) = agent.trust {
            let trust_path = |home: &Path, environment: &[String]| {
                let config_dir = config.session.agent_config_dir_for(&self.tool, home);
                // An unrouted structured launch leaves the variable as it is, even for a store
                // that exports its default.
                let dir = if self.is_structured() && self.resumes_unrouted(agent) {
                    None
                } else {
                    let recorded = self.recorded_host_store(agent);
                    trust_config_dir(agent, home, environment, config_dir, recorded)
                };
                crate::hooks::declared_trust_path(trust, home, environment, dir.as_deref())
            };
            let path = trust_path(&home, &environment);
            // `aoe hooks status` discloses the path the profile resolves; a
            // `before_session` redirect must not move the write elsewhere.
            let profile_environment = self.launch_paths(agent, self.profile_host_environment());
            let disclosed = host_home(&profile_environment)
                .map(|profile_home| trust_path(&profile_home, &profile_environment));
            if disclosed
                .as_deref()
                .is_some_and(|disclosed| !same_hook_target(disclosed, &path))
            {
                tracing::warn!(target: "session.store",
                    "Not pre-trusting {} for {}: before_session moved the trust file to {}, which was not disclosed",
                    project_path, agent.name, path.display());
                return;
            }
            // A `home` trust file may name folders, so it could also reach a settings file.
            let session = &config.session;
            if crate::hooks::is_other_builtin_trust_file(
                &path,
                agent.name,
                &home,
                &environment,
                session,
            ) || crate::hooks::is_other_builtin_hook_path(
                &path,
                agent.name,
                &home,
                &environment,
                session,
            ) {
                tracing::warn!(target: "session.store",
                    "Not pre-trusting {} for {}: {} is another agent's trust or settings file",
                    project_path, agent.name, path.display());
                return;
            }
            // A recorded-root launch must not create a directory through a trust
            // file that is retargeted after this check. A fresh launch may retry
            // trust once its effective intent is known.
            let policy = if self.protects_recorded_root(agent)
                && (self.recorded_host_store(agent).is_some()
                    || self.recorded_hook_parent(agent, &path))
            {
                crate::hooks::SymlinkPolicy::FollowExisting
            } else {
                crate::hooks::SymlinkPolicy::Follow
            };
            if let Err(e) = crate::hooks::write_declared_trust(&path, trust, &project_path, policy)
            {
                tracing::warn!(target: "session.store",
                    "Failed to pre-trust {} in {}: {}", project_path, path.display(), e);
            }
        } else if crate::agents::is_native(agent) {
            if let Err(e) = crate::hooks::trust_host_project(
                agent.name,
                &home,
                &environment,
                config_dir.as_deref(),
                &project_path,
            ) {
                tracing::warn!(target: "session.store",
                    "Failed to pre-trust {} in the host {} config: {}", project_path, agent.name, e);
            }
        }
    }

    /// Install a sidecar agent's host hooks. For agents whose hooks are scoped
    /// to a user-selected named agent (`selected_agent_hooks`, e.g. Kiro), and
    /// when the user actually selected one and the merge setting is on, install
    /// into that agent's own config file and stop. Otherwise install into the
    /// agent's standalone config and run any `post_install_host` follow-up.
    fn install_sidecar_host_hooks(
        &self,
        sidecar: &crate::agents::SidecarHooks,
        home: &Path,
        session_cfg: &crate::session::config::SessionConfig,
        host_environment: &[String],
        events: &[crate::agents::ResolvedHookEvent],
    ) -> bool {
        if session_cfg.merge_hooks_into_selected_agent {
            if let Some(selected) = sidecar.selected_agent_hooks.as_ref() {
                if let Some(name) =
                    crate::agents::parse_selected_agent(&self.selected_agent_args(), selected.flag)
                {
                    let Some(agent) = self.status_agent() else {
                        return false;
                    };
                    let config_path = sidecar_host_config_path_for(
                        &self.tool,
                        agent,
                        sidecar,
                        home,
                        session_cfg,
                        host_environment,
                    );
                    let agents_dir = config_path.parent().unwrap_or(Path::new("."));
                    let path = (selected.resolve_config_file)(agents_dir, &name);
                    return match (sidecar.install)(
                        &path,
                        crate::hooks::HookInstallTarget::Host,
                        events,
                    ) {
                        Ok(()) => {
                            tracing::info!(target: "session.store",
                                "Installed AoE agent hooks into {} agent '{}' at {}", self.tool, name, path.display());
                            true
                        }
                        Err(error) => {
                            tracing::warn!(target: "session.store",
                                "Failed to install AoE hooks into {} agent '{}' at {}: {}", self.tool, name, path.display(), error);
                            false
                        }
                    };
                }
            }
        }

        let Some(agent) = self.status_agent() else {
            return false;
        };
        let config_path = sidecar_host_config_path_for(
            &self.tool,
            agent,
            sidecar,
            home,
            session_cfg,
            host_environment,
        );
        match (sidecar.install)(&config_path, crate::hooks::HookInstallTarget::Host, events) {
            Ok(()) => {
                tracing::info!(target: "session.store",
                    "Installed AoE agent hooks for {} via standalone hooks agent", self.tool);
                if !events.is_empty() {
                    if let Some(post_install) = sidecar.post_install_host {
                        post_install();
                    }
                }
                true
            }
            Err(error) => {
                tracing::warn!(target: "session.store",
                    "Failed to install {} hooks: {}", self.tool, error);
                false
            }
        }
    }

    /// Write the settings hooks into `settings_path`, the target
    /// `install_host_hooks` already selected, so this cannot resolve a second
    /// file than the one the guard approved.
    fn install_json_host_hooks(
        &self,
        hook_cfg: &crate::agents::AgentHookConfig<'_>,
        settings_path: &Path,
        events: &[crate::agents::ResolvedHookEvent],
        existing_parent: bool,
    ) -> bool {
        let installed = if existing_parent {
            crate::hooks::install_json_hooks_existing_parent(hook_cfg, settings_path, events)
        } else {
            crate::hooks::install_json_hooks(
                hook_cfg,
                settings_path,
                events,
                crate::hooks::HookInstallTarget::Host,
            )
        };
        match installed {
            Ok(()) => true,
            Err(error) => {
                if is_read_only_filesystem(&error) {
                    match first_read_only_report(settings_path) {
                        Some(target) if target != settings_path => {
                            tracing::warn!(target: "session.store",
                                "Agent settings at {} resolve to {}, which is on a read-only filesystem, so AoE agent hooks cannot be installed there; not reported again for that target while this process runs.",
                                settings_path.display(), target.display());
                        }
                        Some(_) => {
                            tracing::warn!(target: "session.store",
                                "Agent settings at {} are on a read-only filesystem, so AoE agent hooks cannot be installed there; not reported again for that file while this process runs.",
                                settings_path.display());
                        }
                        None => {
                            tracing::debug!(target: "session.store",
                                "Agent settings at {} are still read-only; hook install skipped again.",
                                settings_path.display());
                        }
                    }
                } else {
                    tracing::warn!(target: "session.store", "Failed to install agent hooks: {}", error);
                }
                false
            }
        }
    }
}

/// Resolved settings targets already warned about as read-only. Entries live
/// for the process, so a target that turns writable and later read-only again
/// is only logged at debug.
static READ_ONLY_SETTINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

fn is_read_only_filesystem(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::ReadOnlyFilesystem)
}

/// The resolved target to report, or `None` when it has already been reported.
/// Keyed on the target, so a replaced symlink reports once for its new file. A
/// missing file resolves through its parent directory.
/// Resolve `path` to the file it actually names, following symlinks. A file
/// that does not exist yet resolves through its parent directory, so a hook
/// file AoE has not written yet still compares by the directory it will land
/// in. Falls back to the literal path when neither resolves.
fn hook_target_identity(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        path.parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .zip(path.file_name())
            .map(|(parent, file_name)| parent.join(file_name))
            .unwrap_or_else(|| path.to_path_buf())
    })
}

/// Whether the disclosed hook path and the resolved one name the same file.
///
/// Compared by resolved target rather than by literal path: an account
/// switcher driven from `before_session` points `CLAUDE_CONFIG_DIR` (or
/// `CODEX_HOME`) at a per-account directory whose `settings.json` /
/// `config.toml` is a symlink back to the one shared file, so the two paths
/// differ as strings while naming the same bytes on disk. Consent is about
/// which file gets written, so that case must pass.
///
/// A `before_session` that redirects the install into a genuinely different
/// file still resolves differently and is still refused, which is the property
/// the approval check exists for.
fn same_hook_target(disclosed: &std::path::Path, resolved: &std::path::Path) -> bool {
    disclosed == resolved || hook_target_identity(disclosed) == hook_target_identity(resolved)
}

fn first_read_only_report(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let key = hook_target_identity(path);
    READ_ONLY_SETTINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key.clone())
        .then_some(key)
}

fn host_hooks_acknowledged() -> bool {
    crate::session::config::load_config()
        .ok()
        .flatten()
        .is_some_and(|config| config.app_state.has_acknowledged_agent_hooks)
}

pub(super) fn host_home(host_environment: &[String]) -> Option<std::path::PathBuf> {
    crate::session::environment::resolve_host_environment_value(host_environment, "HOME")
        .map(std::path::PathBuf::from)
        .or_else(dirs::home_dir)
}

fn resolved_host_hook_events(
    agent: &crate::agents::AgentDef,
    config: &crate::session::config::Config,
    agent_hooks_enabled: bool,
) -> Option<Vec<crate::agents::ResolvedHookEvent>> {
    let resolved = if agent.sidecar_hooks.is_some() {
        crate::agents::resolved_sidecar_hook_events(agent, config)
    } else if agent.hook_config.is_some() {
        crate::agents::resolved_hook_events(agent, config)
    } else {
        return None;
    };
    let mut events = match resolved {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(target: "session.store", "Failed to resolve {} agent hooks: {}", agent.name, error);
            return None;
        }
    };
    if !agent_hooks_enabled {
        events.retain(|event| event.identity_field.is_some());
        for event in &mut events {
            event.status = None;
        }
    }
    Some(events)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::test_helpers::*;

    use crate::session::test_support::EnvGuard;

    fn hook_inst(tool: &str) -> Instance {
        let mut inst = Instance::new(tool, "/tmp/test");
        inst.tool = tool.to_string();
        inst.detect_as = tool.to_string();
        inst
    }

    fn write_profile(profile: &str, config: &str) {
        let dir = crate::session::get_profile_dir(profile).unwrap();
        std::fs::write(dir.join("config.toml"), config).unwrap();
    }

    fn acknowledge_hooks() {
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
    }

    /// The approval check compares which FILE gets written, not which string
    /// names it. An account switcher driven from `before_session` points the
    /// agent's config dir at a per-account directory whose settings file is a
    /// symlink back to the shared one; those two paths differ as strings and
    /// must still count as the same. A redirect onto a genuinely different
    /// file must still be refused, which is the whole point of the gate.
    #[test]
    fn same_hook_target_follows_symlinks_but_not_distinct_files() {
        let dir = tempfile::tempdir().unwrap();

        // Identical paths never need to touch the filesystem.
        let plain = dir.path().join("settings.json");
        assert!(same_hook_target(&plain, &plain));

        // Two distinct real files are distinct, existing or not.
        let other = dir.path().join("other.json");
        std::fs::write(&plain, "{}").unwrap();
        std::fs::write(&other, "{}").unwrap();
        assert!(!same_hook_target(&plain, &other));
        assert!(!same_hook_target(
            &dir.path().join("absent-a.json"),
            &dir.path().join("absent-b.json")
        ));

        #[cfg(unix)]
        {
            // The switcher shape: <profile>/settings.json -> ~/.claude/settings.json.
            let shared = dir.path().join("claude");
            std::fs::create_dir(&shared).unwrap();
            let real = shared.join("settings.json");
            std::fs::write(&real, "{}").unwrap();

            let profile = dir.path().join("profiles").join("acct");
            std::fs::create_dir_all(&profile).unwrap();
            let linked = profile.join("settings.json");
            std::os::unix::fs::symlink(&real, &linked).unwrap();

            assert!(
                same_hook_target(&real, &linked),
                "a per-account symlink onto the consented file is the same target"
            );

            // A symlinked config DIRECTORY resolves too, which is the other
            // shape a switcher can take.
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&shared, &alias).unwrap();
            assert!(same_hook_target(&real, &alias.join("settings.json")));

            // A file that does not exist yet resolves through its parent, so a
            // first launch (nothing written) still compares by directory.
            assert!(same_hook_target(
                &shared.join("absent.json"),
                &alias.join("absent.json")
            ));

            // A redirect into an unrelated directory stays refused.
            let elsewhere = dir.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            assert!(
                !same_hook_target(&real, &elsewhere.join("settings.json")),
                "the gate must still refuse a genuinely different file"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn cursor_before_session_config_dir_change_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile_path = temp.path().join("profile-cursor");
        let launch_path = temp.path().join("launch-cursor");
        crate::session::config::update_config(|config| {
            config.environment = vec![format!(
                "CURSOR_CONFIG_DIR={}",
                profile_path.to_string_lossy()
            )];
        })
        .unwrap();
        acknowledge_hooks();
        let mut inst = tool_instance("cursor", "/tmp/test");
        inst.pending_host_env = vec![(
            "CURSOR_CONFIG_DIR".to_string(),
            launch_path.to_string_lossy().into_owned(),
        )];

        let error = inst
            .ensure_disclosed_host_hook_path(crate::agents::get_agent("cursor"))
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("before_session changed the agent hook path"));
        assert!(!launch_path.join("hooks.json").exists());
        assert!(!profile_path.join("hooks.json").exists());
    }

    /// A `before_session` redirect of the declared trust path is not written to,
    /// since the path it resolves to was never disclosed.
    #[test]
    #[serial_test::serial]
    fn a_redirected_declared_trust_path_is_not_written() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_CONFIG_DIR"]);
        crate::session::test_support::install_agent_plugin(
            "acme.redirected-trust",
            "id = \"acme.redirected-trust\"\nname = \"Redirected\"\nversion = \"1.0.0\"\n\
             api_version = 28\n[[agent_integrations]]\ntool = \"example-helper\"\n\
             command = \"example-helper\"\n[agent_integrations.launch.container_env]\n\
             EXAMPLE_CONFIG_DIR = \"/opt/example\"\n[agent_integrations.trust]\n\
             file = \".example.json\"\nlocation = \"config_dir_or_home\"\n\
             config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n\
             pointer = \"/projects/{path}/trusted\"\nvalue = true\nsandbox = \"always\"\n",
        );
        let disclosed = tmp.path().join("disclosed");
        let redirected = tmp.path().join("redirected");
        crate::session::config::update_config(|config| {
            config.session.pre_trust_agent_folders = true;
            config.environment = vec![format!("EXAMPLE_CONFIG_DIR={}", disclosed.display())];
        })
        .unwrap();
        let trust = |inst: &mut Instance| {
            inst.with_hook_agent(|this, agent| this.ensure_host_folder_trust(agent))
        };

        let mut redirect = tool_instance("example-helper", tmp.path().to_str().unwrap());
        redirect.pending_host_env = vec![(
            "EXAMPLE_CONFIG_DIR".to_string(),
            redirected.to_string_lossy().into_owned(),
        )];
        trust(&mut redirect);
        assert!(!redirected.join(".example.json").exists());
        assert!(!disclosed.join(".example.json").exists());

        trust(&mut tool_instance(
            "example-helper",
            tmp.path().to_str().unwrap(),
        ));
        assert!(disclosed.join(".example.json").exists());
    }

    /// A plugin-declared agent gets its hooks and trust through the same launch
    /// wiring as a built-in one, and its writers fail closed.
    #[test]
    #[serial_test::serial]
    fn a_plugin_declared_agent_gets_hooks_and_trust_through_the_launch() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_CONFIG_DIR", "CLAUDE_CONFIG_DIR"]);
        let manifest = |settings: &str, trust_file: &str| {
            format!(
                "id = \"acme.declared-launch\"\nname = \"Declared launch\"\nversion = \"1.0.0\"\n\
                 api_version = 28\n[[agent_integrations]]\ntool = \"example-helper\"\n\
                 command = \"example-helper\"\n[agent_integrations.hooks]\n\
                 settings_rel_path = \"{settings}\"\nformat = \"json_settings\"\n\
                 [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n\
                 [agent_integrations.trust]\nfile = \"{trust_file}\"\n\
                 location = \"config_dir_or_home\"\npointer = \"/projects/{{path}}/trusted\"\n\
                 value = true\nsandbox = \"always\"\n"
            )
        };
        crate::session::test_support::install_agent_plugin(
            "acme.declared-launch",
            &manifest(".example/settings.json", ".example.json"),
        );
        acknowledge_hooks();
        crate::session::config::update_config(|config| {
            config.session.pre_trust_agent_folders = true;
        })
        .unwrap();
        let mut inst = tool_instance("example-helper", tmp.path().to_str().unwrap());
        let launch = |inst: &mut Instance| {
            inst.with_hook_agent(|this, agent| {
                assert_eq!(agent.map(|agent| agent.name), Some("example-helper"));
                this.ensure_disclosed_host_hook_path(agent).unwrap();
                this.install_agent_hooks(agent, None);
                this.ensure_host_folder_trust(agent);
            })
        };

        launch(&mut inst);
        let settings = tmp.path().join(".example/settings.json");
        let installed = std::fs::read_to_string(&settings).unwrap();
        assert!(installed.contains("aoe-hooks"), "{installed}");
        let trusted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".example.json")).unwrap(),
        )
        .unwrap();
        let project = std::fs::canonicalize(tmp.path()).unwrap();
        assert_eq!(
            trusted["projects"][project.to_str().unwrap()]["trusted"],
            true
        );

        // The installed file is a hook target, and uninstall removes the hooks but
        // keeps the trust record.
        let target = crate::hooks::iter_all_hook_targets_in(tmp.path(), &[])
            .into_iter()
            .find(|target| target.agent_name == "example-helper")
            .expect("declared agent is a hook target");
        assert_eq!(target.path, settings);
        assert!(crate::hooks::has_aoe_marker(&target));
        assert!(crate::hooks::uninstall_hooks(&settings).unwrap());
        assert!(!crate::hooks::has_aoe_marker(&target));
        assert!(tmp.path().join(".example.json").exists());

        // A settings file that is not JSON is never replaced.
        std::fs::write(&settings, "{not json").unwrap();
        launch(&mut inst);
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{not json");

        // A named-group declaration gets AoE's `aoe` group through the same launch.
        crate::session::test_support::install_agent_plugin(
            "acme.declared-launch",
            &manifest(".example/hooks.json", ".example.json")
                .replace("api_version = 28", "api_version = 58")
                .replace("json_settings", "json_named_groups"),
        );
        launch(&mut inst);
        let named: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".example/hooks.json")).unwrap(),
        )
        .unwrap();
        let stop = named["aoe"]["Stop"][0]["command"]
            .as_str()
            .unwrap_or_default();
        assert!(stop.contains("aoe-hooks"), "{named}");

        // Another agent's settings file is never taken over.
        crate::session::test_support::install_agent_plugin(
            "acme.declared-launch",
            &manifest(".claude/settings.json", ".claude.json"),
        );
        launch(&mut inst);
        assert!(!tmp.path().join(".claude/settings.json").exists());
        assert!(
            !tmp.path().join(".claude.json").exists(),
            "another agent's trust file is never written"
        );

        // A `home` trust file may sit in folders, but is never another agent's settings file.
        let home_list = |file: &str| {
            manifest(".example/settings.json", file)
                .replace("api_version = 28", "api_version = 59")
                .replace("config_dir_or_home", "home")
                .replace(
                    "/projects/{path}/trusted\"\nvalue = true",
                    "/trustedWorkspaces/-\"\nvalue = \"{path}\"",
                )
        };
        for (file, written) in [
            (".agy/cli/settings.json", true),
            (".claude/settings.json", false),
        ] {
            crate::session::test_support::install_agent_plugin(
                "acme.declared-launch",
                &home_list(file),
            );
            launch(&mut inst);
            assert_eq!(tmp.path().join(file).exists(), written, "{file}");
        }
        let listed = std::fs::read_to_string(tmp.path().join(".agy/cli/settings.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&listed).unwrap()["trustedWorkspaces"],
            serde_json::json!([project.to_str().unwrap()])
        );
    }

    /// Installs as a prepared launch does: into the store its recorded conversation opens.
    fn install_as_prepared(inst: &mut Instance, agent: Option<&crate::agents::AgentDef<'_>>) {
        let binding = match inst.is_structured() {
            true => inst.acp_store_binding.as_deref(),
            false => inst.agent_session_binding.as_ref(),
        };
        let launch = binding.and_then(|binding| binding.execution.clone());
        inst.install_agent_hooks(agent, launch.as_ref());
    }

    const STORE_AND_TRUST_PLUGIN: &str =
        "id = \"acme.older\"\nname = \"Older\"\nversion = \"1.0.0\"\napi_version = 76\n\
             [[agent_integrations]]\ntool = \"example-helper\"\ncommand = \"example-helper\"\n\
             [agent_integrations.launch.container_env]\nEXAMPLE_HOME = \"/opt/example\"\n\
             [agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_HOME\"\n\
             default_dir = \".example\"\n[agent_integrations.hooks]\n\
             settings_rel_path = \".example/settings.json\"\nformat = \"json_settings\"\n\
             config_dir_env_var = \"EXAMPLE_HOME\"\n[[agent_integrations.hooks.events]]\n\
             event = \"Stop\"\nstatus = \"idle\"\n[agent_integrations.trust]\n\
             file = \".example.json\"\nlocation = \"config_dir_or_home\"\n\
             config_dir_env_var = \"EXAMPLE_HOME\"\n\
             pointer = \"/projects/{path}/trusted\"\nvalue = true\nsandbox = \"always\"\n";

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn first_terminal_launch_uses_the_disclosed_profile_store_for_hooks_and_trust() {
        use crate::session::test_support::{
            install_agent_plugin, install_login_shell_path_command,
        };
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_text, TmuxTestSession};

        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root);
        let _env = EnvGuard::unset(&["TMUX", "TMUX_PANE", "EXAMPLE_HOME"]);
        let _bin = install_login_shell_path_command(
            &root,
            "example-helper",
            "#!/bin/sh\nprintf 'opened <%s>\\n' \"$EXAMPLE_HOME\"\n\
             if [ -s \"$EXAMPLE_HOME/settings.json\" ] && [ -s \"$EXAMPLE_HOME/.example.json\" ]; then\n\
                 printf '%s\\n' 'store setup visible at launch'\n\
             fi\nexec /bin/sleep 60\n",
        );
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let store = root.join("profile-store");
        install_agent_plugin("acme.older", STORE_AND_TRUST_PLUGIN);
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = true;
            config.session.pre_trust_agent_folders = true;
            config.environment = vec![format!("EXAMPLE_HOME={}", store.display())];
        })
        .unwrap();
        let mut row = tool_instance("example-helper", project.to_str().unwrap());
        row.source_profile = "default".into();
        seed_disk_for_sidecar_test(&row.source_profile, &row);
        let pane = TmuxTestSession::from_name(row.tmux_session().unwrap().name());
        let settings_path = store.join("settings.json");
        let trust_path = store.join(".example.json");
        row.with_hook_agent(|row, agent| {
            let agent = agent.unwrap();
            assert_eq!(agent.name, "example-helper");
            let disclosed = host_hook_disclosure(&row.tool, agent, &row.launch_config(agent));
            assert_eq!(disclosed.settings_paths, [settings_path.to_str().unwrap()]);
            assert_eq!(disclosed.trust_paths, [trust_path.to_str().unwrap()]);
        });
        assert!(row.agent_session_binding.is_none() && row.capture_started_at.is_none());
        acknowledge_hooks();
        row.start().unwrap();
        let pane_id = only_pane_id(pane.name());
        wait_for_pane_text(&pane_id, &format!("opened <{}>", store.display()));
        wait_for_pane_text(&pane_id, "store setup visible at launch");
        let hooks = std::fs::read_to_string(settings_path).unwrap();
        assert!(hooks.contains("Stop") && hooks.contains("aoe-hooks"));
        let trust: serde_json::Value =
            serde_json::from_slice(&std::fs::read(trust_path).unwrap()).unwrap();
        assert_eq!(
            trust["projects"][project.to_str().unwrap()]["trusted"],
            true
        );
        assert!(!root.join(".example/settings.json").exists());
        assert!(!root.join(".example.json").exists());
    }

    /// Hooks and trust go where the resumed agent reads them, not where `agent_config_dir`
    /// points now: a conversation keeps its recorded store, and one from before its agent
    /// declared a store resumes without the setting.
    #[test]
    #[serial_test::serial]
    fn hooks_and_trust_follow_the_resumed_conversation() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_HOME"]);
        crate::session::test_support::install_agent_plugin("acme.older", STORE_AND_TRUST_PLUGIN);
        acknowledge_hooks();
        crate::session::config::update_config(|config| {
            config.session.pre_trust_agent_folders = true;
            let dir = tmp.path().join("work").to_string_lossy().into_owned();
            let dirs = &mut config.session.agent_config_dir;
            dirs.insert("example-helper".into(), dir);
        })
        .unwrap();
        let mut inst = tool_instance("example-helper", tmp.path().to_str().unwrap());
        inst.agent_session_id = Some("sid".into());
        inst.agent_session_binding = Some(
            serde_json::from_value(serde_json::json!({
                "session_id": "sid",
                "provenance": "observed",
                "execution": {
                    "agent": "example-helper", "stores": [], "configuration": [],
                    "cwd": tmp.path(), "cwd_filesystem": "host", "filesystem": "host",
                },
            }))
            .unwrap(),
        );
        let written = |path: &str| tmp.path().join(path).exists();
        let launch = |inst: &mut Instance| {
            inst.with_hook_agent(|this, agent| {
                this.ensure_disclosed_host_hook_path(agent).unwrap();
                install_as_prepared(this, agent);
                this.ensure_host_folder_trust(agent);
            })
        };
        let mut binding = inst.agent_session_binding.clone();
        for work in [false, true] {
            launch(&mut inst);
            assert!(written(".example/settings.json"));
            assert!(written(".example.json"));
            assert_eq!(written("work/settings.json"), work);
            assert_eq!(written("work/.example.json"), work);
            // A new conversation follows `agent_config_dir`.
            inst.agent_session_id = None;
            inst.agent_session_binding = None;
        }

        // A recorded store keeps both, and an implicit default one keeps its trust in home.
        for file in [".example.json", "work/settings.json", "work/.example.json"] {
            std::fs::remove_file(tmp.path().join(file)).unwrap();
        }
        inst.agent_session_id = Some("sid".into());
        for (store, trust) in [
            (".example", ".example.json"),
            ("recorded", "recorded/.example.json"),
        ] {
            let execution = binding.as_mut().unwrap().execution.as_mut().unwrap();
            execution.stores = vec![tmp.path().join(store)];
            execution.exported_default_store = Some(false);
            inst.agent_session_binding = binding.clone();
            launch(&mut inst);
            assert!(written(&format!("{store}/settings.json")) && written(trust));
            assert!(!written("work/settings.json") && !written("work/.example.json"));
        }
        assert!(!written(".example/.example.json"));

        // An account carry moves the binding after the first trust write.
        let execution = inst.agent_session_binding.as_mut().unwrap();
        execution.execution.as_mut().unwrap().stores = vec![tmp.path().join("swapped")];
        inst.recheck_hook_path_before_install();
        assert!(written("swapped/.example.json"));
        inst.agent_session_binding = binding;

        // A route a view switch looked up launches without `agent_config_dir`, also for hooks
        // that the store variable does not move.
        crate::session::test_support::install_agent_plugin(
            "acme.older",
            &STORE_AND_TRUST_PLUGIN
                .replacen(
                    "[agent_integrations.store]",
                    "EXAMPLE_HOOKS = \"/opt/hooks\"\n[agent_integrations.store]",
                    1,
                )
                .replacen(
                    "config_dir_env_var = \"EXAMPLE_HOME\"",
                    "config_dir_env_var = \"EXAMPLE_HOOKS\"",
                    1,
                ),
        );
        let mut switched = inst.clone();
        switched.runtime = crate::session::View::Structured;
        switched.acp_session_id = Some("sid".into());
        let mut route = inst.agent_session_binding.clone().unwrap();
        route.provenance = crate::session::ConversationProvenance::Unknown;
        switched.acp_store_binding = Some(Box::new(route));
        std::fs::remove_file(tmp.path().join(".example/settings.json")).unwrap();
        launch(&mut switched);
        assert!(written(".example/settings.json"));
        assert!(!written("work/settings.json"));
        crate::session::test_support::install_agent_plugin("acme.older", STORE_AND_TRUST_PLUGIN);

        // Turning hooks off removes them from the store the agent reads.
        crate::session::config::update_config(|config| config.session.agent_hooks = false).unwrap();
        launch(&mut inst);
        let recorded = std::fs::read_to_string(tmp.path().join("recorded/settings.json")).unwrap();
        assert!(!recorded.contains("aoe-hooks"), "{recorded}");
    }

    /// Trust lands where a launch with these settings makes the agent read it, for a new
    /// conversation, for a structured one, and in what the approval dialog names.
    #[test]
    #[serial_test::serial]
    fn trust_follows_the_store_route_of_the_active_view() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_HOME"]);
        acknowledge_hooks();
        let mut inst = tool_instance("example-helper", tmp.path().to_str().unwrap());
        let recorded: ConversationBinding = serde_json::from_value(serde_json::json!({
            "session_id": "acp",
            "provenance": "observed",
            "execution": {
                "agent": "example-helper", "stores": [tmp.path().join("recorded")],
                "configuration": [], "cwd": tmp.path(), "cwd_filesystem": "host",
                "filesystem": "host",
            },
        }))
        .unwrap();
        // (configured directory, `export_default`, structured conversation and its binding, trust)
        for (dir, export, structured, trust) in [
            (".example", false, None, ".example.json"),
            (".example", true, None, ".example/.example.json"),
            ("work", false, None, "work/.example.json"),
            (
                "work",
                false,
                Some(Some(recorded)),
                "recorded/.example.json",
            ),
            ("work", true, Some(None), ".example.json"),
        ] {
            let store = format!("[agent_integrations.store]\nexport_default = {export}\n");
            crate::session::test_support::install_agent_plugin(
                "acme.older",
                &STORE_AND_TRUST_PLUGIN.replace("[agent_integrations.store]\n", &store),
            );
            crate::session::config::update_config(|config| {
                config.session.pre_trust_agent_folders = true;
                let dir = tmp.path().join(dir).to_string_lossy().into_owned();
                let dirs = &mut config.session.agent_config_dir;
                dirs.insert("example-helper".into(), dir);
            })
            .unwrap();
            let fresh = structured.is_none();
            if let Some(binding) = structured {
                inst.runtime = crate::session::View::Structured;
                inst.acp_session_id = Some("acp".into());
                inst.acp_store_binding = binding.map(Box::new);
            }
            let files =
                ["", ".example/", "work/", "recorded/"].map(|dir| format!("{dir}.example.json"));
            for file in &files {
                _ = std::fs::remove_file(tmp.path().join(file));
            }
            let disclosed = inst.with_hook_agent(|this, agent| {
                this.ensure_disclosed_host_hook_path(agent).unwrap();
                install_as_prepared(this, agent);
                this.ensure_host_folder_trust(agent);
                let config = this.launch_config(agent.unwrap());
                host_hook_disclosure(&this.tool, agent.unwrap(), &config).trust_paths
            });
            let written: Vec<_> = files
                .iter()
                .filter(|file| tmp.path().join(file).exists())
                .collect();
            assert_eq!(written, [trust], "{dir} {export}");
            if fresh {
                assert_eq!(disclosed, [tmp.path().join(trust).to_string_lossy()]);
            }
        }
        assert!(tmp.path().join("recorded/settings.json").exists());
    }

    /// A relative config-dir variable names a folder in the project, where the agent runs, not in
    /// the daemon's working directory.
    #[test]
    #[serial_test::serial]
    fn a_relative_store_variable_resolves_in_the_project() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_HOME", "CODEX_HOME"]);
        crate::session::test_support::install_agent_plugin("acme.older", STORE_AND_TRUST_PLUGIN);
        acknowledge_hooks();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        for (tool, variable, files) in [
            (
                "example-helper",
                "EXAMPLE_HOME",
                ["settings.json", ".example.json"],
            ),
            ("codex", "CODEX_HOME", ["hooks.json", "config.toml"]),
        ] {
            // Unique, so a failure leaves nothing that a later run could read.
            let relative = format!("w-{}", Uuid::new_v4().simple());
            crate::session::config::update_config(|config| {
                config.session.pre_trust_agent_folders = true;
                config.environment = vec![format!("{variable}=./{relative}")];
            })
            .unwrap();
            let mut inst = tool_instance(tool, project.to_str().unwrap());
            inst.with_hook_agent(|this, agent| {
                this.ensure_disclosed_host_hook_path(agent).unwrap();
                // As after a check of a store this launch does not open.
                this.checked_hook_root = Some(PathBuf::from("/checked"));
                install_as_prepared(this, agent);
                this.ensure_host_folder_trust(agent);
            });
            let stray = Path::new(&relative).exists();
            _ = std::fs::remove_dir_all(&relative);
            assert!(!stray, "{tool} wrote in the daemon's directory");
            for file in files {
                assert!(project.join(&relative).join(file).exists(), "{file}");
            }
        }
    }

    /// Only a terminal launch collapses `link/..` in the store path it exports. Every other path
    /// reaches the agent as written, so the filesystem follows the link first.
    #[test]
    #[serial_test::serial]
    fn hooks_and_trust_resolve_a_symlinked_parent_as_the_launch_does() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["EXAMPLE_HOME", "EXAMPLE_CONFIG_DIR", "CODEX_HOME"]);
        acknowledge_hooks();
        let (project, other) = (tmp.path().join("project"), tmp.path().join("other"));
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir_all(other.join("child")).unwrap();
        std::os::unix::fs::symlink(other.join("child"), project.join("link")).unwrap();
        let absolute = project.join("link/../store").to_string_lossy().into_owned();
        let own = STORE_AND_TRUST_PLUGIN.to_string();
        let independent = own
            .replace(
                "config_dir_env_var = \"EXAMPLE_HOME",
                "config_dir_env_var = \"EXAMPLE_CONFIG_DIR",
            )
            .replace(
                "[agent_integrations.store]",
                "EXAMPLE_CONFIG_DIR = \"/opt/example\"\n[agent_integrations.store]",
            );
        // (manifest, structured, variable or `agent_config_dir`, value, folder written)
        for (manifest, structured, source, value, root) in [
            (&own, false, "EXAMPLE_HOME", "link/../store", &project),
            (&own, false, "EXAMPLE_HOME", &absolute, &project),
            (&own, false, "agent_config_dir", &absolute, &project),
            (&own, false, "CODEX_HOME", "link/../store", &project),
            (&own, true, "CODEX_HOME", "link/../store", &other),
            (&own, true, "EXAMPLE_HOME", "link/../store", &other),
            (&own, true, "agent_config_dir", &absolute, &other),
            (
                &independent,
                false,
                "EXAMPLE_CONFIG_DIR",
                "link/../store",
                &other,
            ),
        ] {
            crate::session::test_support::install_agent_plugin("acme.older", manifest);
            crate::session::config::update_config(|config| {
                config.session.pre_trust_agent_folders = true;
                config.environment.clear();
                config.session.agent_config_dir.clear();
                if source == "agent_config_dir" {
                    let dirs = &mut config.session.agent_config_dir;
                    dirs.insert("example-helper".into(), value.into());
                } else {
                    config.environment.push(format!("{source}={value}"));
                }
            })
            .unwrap();
            let (tool, files) = match source {
                "CODEX_HOME" => ("codex", ["hooks.json", "config.toml"]),
                _ => ("example-helper", ["settings.json", ".example.json"]),
            };
            let mut inst = tool_instance(tool, project.to_str().unwrap());
            if structured {
                inst.runtime = crate::session::View::Structured;
            }
            inst.with_hook_agent(|this, agent| {
                this.ensure_disclosed_host_hook_path(agent).unwrap();
                install_as_prepared(this, agent);
                this.ensure_host_folder_trust(agent);
            });
            for dir in [&project, &other] {
                for file in files {
                    let written = dir.join("store").join(file).exists();
                    assert_eq!(written, dir == root, "{source}={value} {structured} {file}");
                }
                _ = std::fs::remove_dir_all(dir.join("store"));
            }
        }
    }

    /// #4159: an event can install both an identity extractor and a status
    /// writer. The disclosure must account for every command the installer
    /// writes, so the counts are compared against the installed file rather
    /// than against a list maintained here.
    #[test]
    #[serial_test::serial]
    fn disclosure_accounts_for_every_command_an_install_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _env = EnvGuard::unset(&["CODEX_HOME", "CLAUDE_CONFIG_DIR"]);
        let config = crate::session::config::Config::default();

        for tool in ["claude", "codex", "cursor"] {
            let agent = crate::agents::get_agent(tool).unwrap();
            let disclosure = host_hook_disclosure(tool, agent, &config);
            let events = resolved_host_hook_events(agent, &config, config.session.agent_hooks)
                .unwrap_or_default();
            let path = tmp.path().join(tool).join("hooks.json");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let installed =
                crate::hooks::install_hooks(&path, &events, crate::hooks::HookInstallTarget::Host)
                    .is_ok();
            assert!(
                installed,
                "{tool}: hooks must install for the counts to mean anything"
            );

            let written: Vec<String> = std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .filter(|line| line.contains("aoe-hooks"))
                .map(str::to_string)
                .collect();
            let disclosed = disclosure
                .hook_commands
                .iter()
                .flat_map(|(_, effect)| effect.split(", and ").map(str::to_string))
                .collect::<Vec<_>>();

            // Every disclosed effect names one command, an identity effect and a
            // status effect per written entry.
            let identity_written = written
                .iter()
                .filter(|c| c.contains("__extract-session-id"))
                .count();
            let status_written = written.len() - identity_written;
            let identity_disclosed = disclosure
                .hook_commands
                .iter()
                .filter(|(_, effect)| effect.contains("__extract-session-id"))
                .count();
            let status_disclosed = disclosure
                .hook_commands
                .iter()
                .filter(|(_, effect)| effect.contains("writes \""))
                .count();
            assert_eq!(
                (identity_disclosed, status_disclosed),
                (identity_written, status_written),
                "{tool}: the disclosure must account for every installed command"
            );
            assert_eq!(
                disclosed.len(),
                written.len(),
                "{tool}: one disclosed effect per installed command"
            );
        }
    }

    /// A consent covers a write. Hermes pre-approves its shell hooks in a
    /// sibling allowlist under the same lock, so naming only `config.yaml`
    /// would under-disclose the install.
    #[test]
    #[serial_test::serial]
    fn a_sibling_file_the_installer_writes_is_disclosed_too() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home = crate::session::test_support::isolate_home(tmp.path());
        let _env = EnvGuard::unset(&["CODEX_HOME", "CLAUDE_CONFIG_DIR"]);
        let config = crate::session::config::Config::default();
        let agent = crate::agents::get_agent("hermes").unwrap();

        let disclosure = host_hook_disclosure("hermes", agent, &config);
        assert_eq!(disclosure.extra_settings_paths.len(), 1);
        let (label, allowlist) = &disclosure.extra_settings_paths[0];
        assert!(label.contains("allowlist"), "{label}");
        let allowlist = std::path::PathBuf::from(allowlist);
        assert_eq!(
            allowlist.file_name().unwrap(),
            crate::hooks::HERMES_ALLOWLIST_FILE,
        );
        assert_eq!(
            allowlist.parent().unwrap(),
            std::path::Path::new(&disclosure.settings_paths[0])
                .parent()
                .unwrap(),
            "the allowlist sits beside the config, so both move together"
        );

        let events = resolved_host_hook_events(agent, &config, config.session.agent_hooks)
            .unwrap_or_default();
        // Install where the disclosure says, so the two paths are compared.
        let config_path = std::path::PathBuf::from(&disclosure.settings_paths[0]);
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        crate::hooks::install_hermes_hooks_with_events(
            &config_path,
            crate::hooks::HookInstallTarget::Host,
            &events,
        )
        .expect("hermes hooks install");
        assert!(
            allowlist.exists(),
            "the installer must write the file the disclosure names: {}",
            allowlist.display()
        );
    }

    /// A repository may set `session.agent_detect_as`, and the launcher's
    /// agent comes from the repo-merged config. The disclosure must read
    /// the same layer, or it describes a different agent than the one that
    /// installs. The two assertions are the two layers, so a gate that
    /// reverted to the profile alone would name the wrong one.
    #[test]
    #[serial_test::serial]
    fn the_gate_reads_the_same_repo_layer_the_launcher_does() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _env = EnvGuard::unset(&["CODEX_HOME", "CLAUDE_CONFIG_DIR"]);
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".agent-of-empires")).unwrap();
        std::fs::write(
            repo.join(".agent-of-empires").join("config.toml"),
            "[session]\nagent_detect_as = { corp = \"codex\" }\n",
        )
        .unwrap();
        write_profile(
            "repo-alias",
            "[session.custom_agents]\ncorp = \"acme-wrapper\"\n\n\
             [session.agent_detect_as]\ncorp = \"claude\"\n",
        );

        let profile_only =
            crate::session::config::profile_config::resolve_config_or_warn("repo-alias");
        let with_repo = host_hook_disclosure_config_with_repo("repo-alias", &repo);

        let by_profile = host_hook_agent(
            "corp",
            &profile_only.session.launch_command_for("corp"),
            &profile_only.session,
        );
        let by_repo = host_hook_agent(
            "corp",
            &with_repo.session.launch_command_for("corp"),
            &with_repo.session,
        );
        assert_eq!(by_profile.map(|a| a.name), Some("claude"));
        assert_eq!(by_repo.map(|a| a.name), Some("codex"));
    }

    #[test]
    #[serial_test::serial]
    fn host_hook_disclosure_gate_requires_ack_only_for_host_hooks_it_will_write() {
        // Nothing is acknowledged and HOME is redirected, so only a skipped gate passes.
        // (tool, sandboxed, profile config, hooks file that must stay absent, refused)
        let mut failures = Vec::new();
        for (tool, sandboxed, profile, hooks_file, refused) in [
            ("cursor", false, None, ".cursor/hooks.json", true),
            ("cursor", true, None, ".cursor/hooks.json", false),
            ("opencode", false, None, ".opencode", false),
            (
                "gemini",
                false,
                Some("[session]\nagent_hooks = false\n"),
                ".gemini/settings.json",
                false,
            ),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
            let _home_guard = crate::session::test_support::isolate_home(tmp.path());
            let _env = EnvGuard::unset(&["CODEX_HOME", "CLAUDE_CONFIG_DIR"]);
            let mut inst = hook_inst(tool);
            if sandboxed {
                inst.sandbox_info = Some(crate::session::instance::test_helpers::test_sandbox(
                    "sandbox-hooks",
                    None,
                ));
            }
            if let Some(config) = profile {
                write_profile("hook-gate", config);
                inst.source_profile = "hook-gate".to_string();
            }
            inst.pending_host_env = vec![("HOME".to_string(), "/undisclosed/home".to_string())];
            let agent = crate::agents::get_agent(tool);

            let gate = inst.ensure_disclosed_host_hook_path(agent);
            inst.install_agent_hooks(agent, None);

            let gate_ok = match &gate {
                Err(error) => refused && error.to_string().contains("have not been approved"),
                Ok(()) => !refused,
            };
            if !gate_ok || tmp.path().join(hooks_file).exists() || inst.identity_publisher_launched
            {
                failures.push(format!(
                    "{tool} sandboxed={sandboxed}: gate {gate:?}, wrote {hooks_file}: {}",
                    tmp.path().join(hooks_file).exists()
                ));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    // The host pre-trust is opt-in and host-only. Both gates are what stop it
    // writing into the user's real agent config, so both need a test.
    #[test]
    #[serial_test::serial]
    fn test_host_folder_trust_is_gated_on_the_setting_and_on_host_sessions() {
        // (profile, setting on, sandboxed, expect a trust record)
        let cases = [
            ("trust-off", false, false, false),
            ("trust-on", true, false, true),
            ("trust-on-sandboxed", true, true, false),
        ];
        for (profile, enabled, sandboxed, expected) in cases {
            let tmp = tempfile::TempDir::new().unwrap();
            let _guard = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
            let _home_guard = crate::session::test_support::isolate_home(tmp.path());

            let profile_dir = crate::session::get_profile_dir(profile).unwrap();
            std::fs::write(
                profile_dir.join("config.toml"),
                format!("[session]\npre_trust_agent_folders = {enabled}\n"),
            )
            .unwrap();

            let project = tmp.path().join("repo");
            std::fs::create_dir_all(&project).unwrap();
            let mut inst = tool_instance("claude", project.to_str().unwrap());
            inst.detect_as = "claude".to_string();
            inst.source_profile = profile.to_string();
            if sandboxed {
                inst.sandbox_info = Some(crate::session::instance::test_helpers::test_sandbox(
                    "test-container",
                    None,
                ));
            }
            inst.ensure_host_folder_trust(crate::agents::get_agent(&inst.detect_as));

            assert_eq!(
                tmp.path().join(".claude.json").exists(),
                expected,
                "profile={profile}: host trust record presence"
            );
        }
    }

    /// #4116: a peer that archives or trashes the row while a pre-launch hook runs
    /// (the hook runs without the lifecycle flock) still stops both launch funnels.
    #[test]
    #[serial_test::serial]
    fn launch_refuses_a_row_shelved_while_hooks_run() {
        use crate::session::{StartBlocked, Status};
        if !crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        acknowledge_hooks();

        let shelves: [(fn(&mut Instance), StartBlocked); 2] = [
            (Instance::archive, StartBlocked::Archived),
            (Instance::trash, StartBlocked::Trashed),
        ];
        for (shelve, want) in shelves {
            for restart in [false, true] {
                let label = format!("{want:?}-{}", if restart { "restart" } else { "start" });
                let profile = format!("shelved-hook-{label}");
                let ready = temp.path().join(format!("{label}-ready"));
                let release = temp.path().join(format!("{label}-release"));
                let hook = format!(
                    ": > {}; while [ ! -e {} ]; do sleep 0.01; done",
                    super::shell_escape(&ready.to_string_lossy()),
                    super::shell_escape(&release.to_string_lossy()),
                );
                crate::session::config::update_config(|global| {
                    global.hooks.on_launch = vec![hook];
                })
                .unwrap();

                let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
                let mut instance = Instance::new(&label, temp.path().to_str().unwrap());
                instance.source_profile = profile.clone();
                instance.command = "sleep 30".to_string();
                storage
                    .update(|instances, _groups| {
                        instances.push(instance.clone());
                        Ok(())
                    })
                    .unwrap();
                let session = instance.tmux_session().unwrap();
                if restart {
                    session
                        .create(temp.path().to_str().unwrap(), Some("sleep 30"), &profile)
                        .unwrap();
                }

                let launch = std::thread::spawn(move || {
                    if restart {
                        instance.restart_with_size_opts(None, false).map(|_| ())
                    } else {
                        instance.start_with_size_opts(None, false).map(|_| ())
                    }
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while !ready.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let hook_started = ready.exists();
                if hook_started {
                    storage
                        .update(|instances, _groups| {
                            shelve(&mut instances[0]);
                            Ok(())
                        })
                        .unwrap();
                }
                std::fs::write(&release, b"release").unwrap();
                let result = launch.join().unwrap();
                let spawned = !restart && session.exists();
                _ = session.kill();

                assert!(hook_started, "{label}: hook did not start");
                let err = result.expect_err(&label);
                assert_eq!(err.downcast_ref::<StartBlocked>(), Some(&want), "{label}");
                assert!(!spawned, "{label}: launched a shelved session");
                let stored = storage.load().unwrap().remove(0);
                assert!(stored.ensure_startable() == Err(want), "{label}");
                assert_eq!(stored.lifecycle_reservation, None, "{label}");
                assert_eq!(stored.last_error.as_deref(), None, "{label}");
                let parked = if restart {
                    Status::Idle
                } else {
                    Status::Stopped
                };
                assert_eq!(stored.status, parked, "{label}");
            }
        }
    }

    /// With an unresolved `before_start` hook that supplies no auth route, a restart still
    /// leaves the old pane and container alone: the hook runs once, before the locks, and
    /// the refusal comes before anything is stopped or discarded.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn sandbox_login_gate_tmux_restart_resolves_the_hook_before_touching_anything() {
        tmux_launch_is_refused_before_the_runtime(Some("echo FOO=bar"));
    }

    #[cfg(unix)]
    fn tmux_launch_is_refused_before_the_runtime(hook_tail: Option<&str>) {
        use crate::session::{SandboxInfo, SandboxLoginRequired, Status};
        if !crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(temp.path());
        acknowledge_hooks();
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = temp.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let counter = temp.path().join("hook-runs");
        if let Some(tail) = hook_tail {
            let hook = format!(
                "echo run >> {}; {tail}",
                crate::session::environment::shell_escape(&counter.to_string_lossy())
            );
            crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook])
                .unwrap();
        }

        // A restart, with or without the tool-swap container discard, is refused before the
        // old pane or container is touched.
        for label in ["start", "restart", "restart-discard"] {
            crate::session::test_support::remove_fixture_file_if_present(&counter);
            let profile = format!("sandbox-login-gate-{label}");
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            let mut instance = Instance::new(label, temp.path().to_str().unwrap());
            instance.source_profile = profile.clone();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: format!("aoe-login-gate-{label}"),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            storage
                .update(|instances, _groups| {
                    instances.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let session = instance.tmux_session().unwrap();
            if label != "start" {
                session
                    .create(temp.path().to_str().unwrap(), Some("sleep 30"), &profile)
                    .unwrap();
            }

            let result = match label {
                "start" => instance.start_with_size_opts(None, true).map(|_| ()),
                "restart" => instance.restart_with_size_opts(None, true).map(|_| ()),
                _ => instance
                    .restart_discarding_sandbox_container(None, true, true, None)
                    .map(|_| ()),
            };
            let live_pane = session.exists() && !session.is_pane_dead();
            _ = session.kill();

            let err = result.expect_err(label);
            let mut expected =
                crate::session::test_support::login_required_under("claude", temp.path());
            expected.profile = Some(profile.clone());
            assert_eq!(
                err.downcast_ref::<SandboxLoginRequired>(),
                Some(&expected),
                "{label}: {err:#}"
            );
            assert_eq!(
                live_pane,
                label != "start",
                "{label}: a refused restart keeps the old pane, a refused start makes none"
            );
            assert_eq!(
                std::fs::read_to_string(&calls).unwrap_or_default(),
                "",
                "{label}: the gate runs before any runtime call"
            );
            if hook_tail.is_some() {
                let runs = std::fs::read_to_string(&counter)
                    .map(|runs| runs.lines().count())
                    .unwrap_or(0);
                assert_eq!(runs, 1, "{label}: the hook ran once");
            }
            assert_eq!(
                instance.last_error.as_deref(),
                Some(expected.to_string().as_str()),
                "{label}"
            );
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.status, Status::Error, "{label}");
            assert_eq!(stored.lifecycle_reservation, None, "{label}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn disabling_agent_hooks_removes_stale_aoe_entries_but_keeps_foreign_hooks() {
        // (agent, hooks file, native config written after install); codex also has its own
        // hooks feature turned off (#3781).
        for (tool, hooks_file, native_config) in [
            ("gemini", ".gemini/settings.json", None),
            (
                "codex",
                ".codex/hooks.json",
                Some((".codex/config.toml", "[features]\nhooks = false\n")),
            ),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
            let _codex_home_guard = EnvGuard::unset(&["CODEX_HOME"]);
            let _home_guard = EnvGuard::set(&[("HOME", tmp.path())]);
            acknowledge_hooks();

            let agent = crate::agents::get_agent(tool);
            let mut inst = hook_inst(tool);
            inst.install_agent_hooks(agent, None);
            let path = tmp.path().join(hooks_file);
            let mut settings: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            settings["hooks"]["ForeignEvent"] = serde_json::json!([{
                "hooks": [{"type": "command", "command": "printf foreign"}]
            }]);
            std::fs::write(&path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
            if let Some((file, config)) = native_config {
                std::fs::write(tmp.path().join(file), config).unwrap();
            }

            write_profile("cleanup-disabled-hooks", "[session]\nagent_hooks = false\n");
            inst.source_profile = "cleanup-disabled-hooks".to_string();
            inst.ensure_disclosed_host_hook_path(agent).unwrap();
            inst.install_agent_hooks(agent, None);

            let content = std::fs::read_to_string(path).unwrap();
            assert!(content.contains("printf foreign"), "{tool}");
            assert!(!content.contains("aoe-hooks"), "{tool}");
            assert!(!inst.identity_publisher_launched, "{tool}");
        }
    }
}
