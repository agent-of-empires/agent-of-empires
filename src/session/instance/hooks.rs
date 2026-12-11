//! Installing and running agent status hooks around a launch.

use super::*;
use crate::session::SessionStore;
use anyhow::bail;

#[derive(Debug, thiserror::Error)]
#[error("agent hook paths have not been approved; run `aoe hooks approve` on the Daemon host before launching this host session")]
pub(crate) struct HostHookApprovalRequired;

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
        crate::agents::HookFormat::JsonSettings => {
            crate::hooks::agent_settings_path_in(home, hook_cfg, host_environment)
        }
    }
}

pub(crate) fn sidecar_host_config_path_for(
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
pub(crate) struct HostHookDisclosure {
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
    /// `agent_status_hooks = false` leaves behind, and what an agent that
    /// declares no status event leaves behind too.
    pub status_hooks_enabled: bool,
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
pub(crate) fn host_hook_agent(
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
pub(crate) fn host_hook_declared_agent(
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
pub(crate) fn host_hook_disclosure_config_with_repo(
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

/// Resolve the disclosure for `tool_name`, which a launch runs as `agent`.
/// `config` is the profile-merged config whose environment and session config
/// decide the paths.
pub(crate) fn host_hook_disclosure(
    tool_name: &str,
    agent: &crate::agents::AgentDef,
    config: &crate::session::config::Config,
) -> HostHookDisclosure {
    let mut disclosure = HostHookDisclosure {
        settings_paths: Vec::new(),
        trust_paths: Vec::new(),
        hook_commands: Vec::new(),
        needs_codex_trust_note: false,
        status_hooks_enabled: false,
        disabled_by_agent: None,
        extra_settings_paths: Vec::new(),
    };
    let host_env = config.environment.as_slice();
    let home = host_home(host_env).unwrap_or_else(|| std::path::PathBuf::from("~"));
    let session_config = &config.session;

    if let Some(trust) = crate::agents::declared_trust(agent) {
        disclosure.trust_paths.push(
            crate::hooks::declared_trust_path(
                trust,
                &home,
                host_env,
                session_config
                    .agent_config_dir_for(tool_name, &home)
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
    // and settl name their own `config.toml` but install their hooks whatever
    // it says, so probing them would drop events a launch still writes.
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
        for event in resolved_host_hook_events(agent, config, config.session.agent_status_hooks)
            .unwrap_or_default()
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
    disclosure.status_hooks_enabled = status_events > 0;
    disclosure
}

/// Every agent in the registry whose post-install hook changes something the
/// consent has to name. Registry-wide rather than per-agent: the approval is
/// install-wide, so accepting while creating a Claude session already covers a
/// later Kiro one. Reads no agent config and runs no process, because the binary
/// and the current setting can change between the approval and that launch, so
/// the surfaces state what is permitted rather than what happened today.
pub(crate) fn host_hook_post_install_notes() -> Vec<(String, &'static str)> {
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
    pub(crate) fn run_pre_launch_hooks(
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
    pub(crate) fn run_agent_launch_hooks(
        &mut self,
        skip_on_launch: bool,
        store: &dyn SessionStore,
        progress: Option<&dyn Fn(crate::session::config::repo_config::HookProgress)>,
        launch_generation: Option<u64>,
    ) -> Result<()> {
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
            this.ensure_disclosed_host_hook_path(agent)?;
            if this.is_sandboxed() {
                this.install_agent_status_hooks(agent);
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
    pub(crate) fn repo_config_path(&self) -> &Path {
        let launch_repo = self.workspace_info.as_ref().and_then(|w| w.repos.first());
        Path::new(launch_repo.map_or(&self.project_path, |repo| &repo.worktree_path))
    }

    /// The path a registered Project is keyed by: the launch repo's main checkout for a
    /// workspace, else [`Self::repo_path`].
    pub(crate) fn project_registry_path(&self) -> &str {
        match self.workspace_info.as_ref().and_then(|w| w.repos.first()) {
            Some(repo) => &repo.main_repo_path,
            None => self.repo_path(),
        }
    }

    /// Repo hooks run where their config lives; global and profile hooks run in the
    /// session directory.
    pub(crate) fn hook_workdir(&self, from_repo: bool) -> &Path {
        if from_repo {
            self.repo_config_path()
        } else {
            Path::new(&self.project_path)
        }
    }

    pub(crate) fn hook_container_workdir(&self, from_repo: bool) -> String {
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
    fn propagate_managed_skills(&self) {
        // Read the global config, not the profile chain.
        let config = crate::session::config::Config::load_or_warn();
        if !config.skills.auto_propagate {
            return;
        }
        let (Some(home), Ok(app_dir)) = (dirs::home_dir(), crate::session::get_app_dir()) else {
            tracing::warn!(target: "session.skills", "skipping skill propagation: no home or app dir");
            return;
        };
        let Some(outcomes) =
            crate::session::skills_model::sync_for_agent(&home, &app_dir, &self.tool)
        else {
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
    pub(crate) fn require_host_hook_approval(&mut self) -> Result<()> {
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
            || !crate::agents::hook_install_required(agent, config.session.agent_status_hooks)
        {
            return Ok(false);
        }
        if !host_hooks_acknowledged() {
            return Err(HostHookApprovalRequired.into());
        }
        Ok(true)
    }

    fn ensure_disclosed_host_hook_path(
        &self,
        agent: Option<&crate::agents::AgentDef<'_>>,
    ) -> Result<()> {
        let Some(agent) = agent else {
            return Ok(());
        };
        let config = crate::session::config::profile_config::resolve_config_or_warn(
            &self.effective_profile(),
        );
        if !self.host_hook_approval_check(agent, &config)? {
            return Ok(());
        }
        let profile_environment = self.profile_host_environment();
        let resolved_environment = self.resolved_host_environment();
        let profile_home = host_home(&profile_environment)
            .context("home directory unavailable for disclosed hook path")?;
        let resolved_home = host_home(&resolved_environment)
            .context("home directory unavailable for resolved hook path")?;
        // Both sides carry the store this launch routes, so what is compared
        // is what the installer writes: a `before_session` redirect still has
        // to land on one approved file, and a routed store moves both ends
        // together because the agent reads that store, not either environment.
        let routed_root = self.routed_hook_root(agent);
        let (disclosed, resolved) = (
            host_hook_config_path(
                &self.tool,
                agent,
                &profile_home,
                &config.session,
                &profile_environment,
                routed_root.as_deref(),
            ),
            host_hook_config_path(
                &self.tool,
                agent,
                &resolved_home,
                &config.session,
                &resolved_environment,
                routed_root.as_deref(),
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

    /// The store this session's agent reads its settings from when the launch
    /// routes one, read from the conversation binding the native execution
    /// routes with: a recorded store outranks the declared config directory and
    /// the ambient variable, and `resolve_native_execution` exports it as
    /// `CLAUDE_CONFIG_DIR` unless it is the implicit `~/.claude` that the
    /// profile's own path already names.
    ///
    /// The hook target follows that store rather than the profile environment,
    /// which never receives it, so the file hooks are installed into is the
    /// file the agent opens. An agent that routes no store gets no root, and
    /// keeps resolving its config directory from the environment.
    fn routed_hook_root(&self, agent: &crate::agents::AgentDef) -> Option<std::path::PathBuf> {
        let (_, binding, _) = self.conversation_target()?;
        let binding = binding.filter(|binding| binding.is_known())?;
        let execution = binding.execution.as_ref()?;
        (agent.name == "claude" && execution.agent == agent.name && execution.filesystem == "host")
            .then(|| execution.stores.first().cloned())
            .flatten()
    }

    /// Install optional status hooks and mandatory authoritative identity hooks.
    pub(super) fn install_agent_status_hooks(
        &mut self,
        agent: Option<&crate::agents::AgentDef<'_>>,
    ) {
        self.identity_publisher_launched = false;
        let config = crate::session::config::profile_config::resolve_config_or_warn(
            &self.effective_profile(),
        );
        let status_hooks_enabled = config.session.agent_status_hooks;
        let Some(agent) = agent else {
            return;
        };
        if !self.is_sandboxed()
            && crate::agents::hook_install_required(agent, status_hooks_enabled)
            && !host_hooks_acknowledged()
        {
            tracing::warn!(
                target: "hooks.install",
                instance = %self.id,
                "skipping host hook installation until the user approves the hook paths"
            );
            return;
        }
        let Some(events) = resolved_host_hook_events(agent, &config, status_hooks_enabled) else {
            return;
        };
        if self.is_sandboxed() {
            return;
        }
        // An empty event set installs nothing, so the profile's own environment resolves the path;
        // a real install has to use what `before_session` left behind.
        let environment = if events.is_empty() {
            self.profile_host_environment()
        } else {
            self.resolved_host_environment()
        };
        let Some(home) = host_home(&environment) else {
            return;
        };
        let installed =
            self.install_host_hooks(agent, &home, &config.session, &environment, &events);
        self.identity_publisher_launched =
            events.iter().any(|event| event.identity_field.is_some())
                && installed
                && self.hook_session_publisher_allowed_by_argv();
    }

    /// Install this agent's hooks into its host config file; `true` when they landed.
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
        // An empty event set installs nothing, so it keeps the profile's own
        // target; a real install follows the store the launch routes.
        let routed_root = if events.is_empty() {
            None
        } else {
            self.routed_hook_root(agent)
        };
        let Some(path) = host_hook_config_path(
            &self.tool,
            agent,
            home,
            session_cfg,
            host_environment,
            routed_root.as_deref(),
        ) else {
            return false;
        };
        match hook_cfg.format {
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
            crate::agents::HookFormat::JsonSettings => {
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
                self.install_json_host_hooks(hook_cfg, &path, events)
            }
        }
    }

    /// Pre-trust this session's worktree in the agent's host config so it does
    /// not open on a folder-trust prompt.
    ///
    /// Sandboxed sessions are handled by `build_container_config` against a
    /// staged config; this writes to the user's real one, so it is opt-in via
    /// `session.pre_trust_agent_folders`. The path is canonicalized because
    /// agents key trust on the resolved directory, not the symlink used to
    /// reach it.
    fn ensure_host_folder_trust(&self, agent: Option<&crate::agents::AgentDef<'_>>) {
        if self.is_sandboxed() {
            return;
        }
        let profile = self.effective_profile();
        let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
        if !config.session.pre_trust_agent_folders {
            return;
        }
        let (Some(agent), Some(home)) = (agent, host_home(&self.resolved_host_environment()))
        else {
            return;
        };
        let project_path = std::fs::canonicalize(&self.project_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.project_path.clone());
        let environment = self.resolved_host_environment();
        let config_dir = config.session.agent_config_dir_for(&self.tool, &home);
        // One writer per origin: native agents write by name, a declaration through
        // its own trust table. The bundled Claude fallback carries a table too, but
        // is native, and a declaration reusing its tool name must not inherit the
        // name-based write.
        if crate::agents::is_native(agent) {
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
        } else if let Some(trust) = agent.trust {
            let path = crate::hooks::declared_trust_path(
                trust,
                &home,
                &environment,
                config_dir.as_deref(),
            );
            // `aoe hooks status` discloses the path the profile resolves; a
            // `before_session` redirect must not move the write elsewhere.
            let profile_environment = self.profile_host_environment();
            let disclosed = host_home(&profile_environment).map(|profile_home| {
                crate::hooks::declared_trust_path(
                    trust,
                    &profile_home,
                    &profile_environment,
                    config
                        .session
                        .agent_config_dir_for(&self.tool, &profile_home)
                        .as_deref(),
                )
            });
            if disclosed
                .as_deref()
                .is_some_and(|disclosed| !same_hook_target(disclosed, &path))
            {
                tracing::warn!(target: "session.store",
                    "Not pre-trusting {} for {}: before_session moved the trust file to {}, which was not disclosed",
                    project_path, agent.name, path.display());
                return;
            }
            if crate::hooks::is_other_builtin_trust_file(
                &path,
                agent.name,
                &home,
                &environment,
                &config.session,
            ) {
                tracing::warn!(target: "session.store",
                    "Not pre-trusting {} for {}: {} is another agent's trust file",
                    project_path, agent.name, path.display());
                return;
            }
            if let Err(e) = crate::hooks::write_declared_trust(
                &path,
                trust,
                &project_path,
                crate::hooks::SymlinkPolicy::Follow,
            ) {
                tracing::warn!(target: "session.store",
                    "Failed to pre-trust {} in {}: {}", project_path, path.display(), e);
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
                                "Installed AoE status hooks into {} agent '{}' at {}", self.tool, name, path.display());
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
                    "Installed AoE status hooks for {} via standalone hooks agent", self.tool);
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
    ) -> bool {
        match crate::hooks::install_json_hooks(
            hook_cfg,
            settings_path,
            events,
            crate::hooks::HookInstallTarget::Host,
        ) {
            Ok(()) => true,
            Err(error) => {
                if is_read_only_filesystem(&error) {
                    match first_read_only_report(settings_path) {
                        Some(target) if target != settings_path => {
                            tracing::warn!(target: "session.store",
                                "Agent settings at {} resolve to {}, which is on a read-only filesystem, so AoE status hooks cannot be installed there; not reported again for that target while this process runs.",
                                settings_path.display(), target.display());
                        }
                        Some(_) => {
                            tracing::warn!(target: "session.store",
                                "Agent settings at {} are on a read-only filesystem, so AoE status hooks cannot be installed there; not reported again for that file while this process runs.",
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
    status_hooks_enabled: bool,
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
            tracing::warn!(target: "session.store", "Failed to resolve {} status hooks: {}", agent.name, error);
            return None;
        }
    };
    if !status_hooks_enabled {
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

    fn expected_status_prefix(profile: &str, instance_id: &str, agent: &str) -> String {
        format!(
            "AOE_PROFILE={} AOE_INSTANCE_ID={} AOE_HOOK_BIN={} AOE_AGENT_PID=$$ AOE_AGENT_BIN={} ",
            shell_escape(profile),
            shell_escape(instance_id),
            shell_escape(&std::env::current_exe().unwrap().to_string_lossy()),
            shell_escape(crate::agents::get_agent(agent).unwrap().binary)
        )
    }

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

    fn assert_aoe_codex_hooks(path: &std::path::Path) {
        let hooks = std::fs::read_to_string(path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&hooks).unwrap();
        assert!(parsed["hooks"]["PreToolUse"].is_array());
        assert!(hooks.contains("aoe-hooks"));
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
    fn read_only_settings_are_reported_once_per_target() {
        let cases = [
            (
                anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem)),
                true,
            ),
            (
                anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                false,
            ),
            (anyhow::anyhow!("hooks key is not a JSON object"), false),
        ];
        for (error, want) in &cases {
            assert_eq!(is_read_only_filesystem(error), *want, "{error}");
        }

        // Per target, so one unwritable settings file does not silence the
        // report for another, and two paths onto one target report once.
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("one.json");
        let two = dir.path().join("two.json");
        std::fs::write(&one, "{}").unwrap();
        std::fs::write(&two, "{}").unwrap();
        assert!(first_read_only_report(&one).is_some());
        assert!(first_read_only_report(&one).is_none());
        assert!(first_read_only_report(&two).is_some());

        #[cfg(unix)]
        {
            let target = dir.path().join("shared.json");
            std::fs::write(&target, "{}").unwrap();
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let reported = first_read_only_report(&target).expect("first report names the target");
            assert_eq!(reported, std::fs::canonicalize(&target).unwrap());
            assert!(
                first_read_only_report(&link).is_none(),
                "a symlink onto an already-reported target must not report again"
            );

            let real = dir.path().join("real");
            std::fs::create_dir(&real).unwrap();
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            let reported = first_read_only_report(&real.join("absent.json"))
                .expect("first report for a missing file");
            assert_eq!(
                reported,
                std::fs::canonicalize(&real).unwrap().join("absent.json")
            );
            assert!(
                first_read_only_report(&alias.join("absent.json")).is_none(),
                "a missing file reached through a symlinked parent shares its target"
            );
        }
    }

    /// The cases above build their own errors, so they cannot show that a real `install_hooks`
    /// failure carries a downcastable `io::Error` at all, which is what the classification rests
    /// on.
    #[test]
    fn a_real_install_hooks_error_keeps_its_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        // A directory where the settings file belongs: `install_hooks` reads it
        // before writing, so the error comes from the real path.
        std::fs::create_dir(&settings).unwrap();

        let error = crate::hooks::install_hooks(
            &settings,
            &[] as &[crate::agents::ResolvedHookEvent],
            crate::hooks::HookInstallTarget::Host,
        )
        .expect_err("reading a directory as settings must fail");

        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<std::io::Error>().is_some()),
            "install_hooks must keep an io::Error in its chain: {error:?}"
        );
        assert!(!is_read_only_filesystem(&error), "{error:?}");
    }

    #[test]
    #[serial_test::serial]
    fn cursor_sidecar_resolves_bare_config_dir_environment_entry() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let custom = temp.path().join("cursor-custom");
        let _cursor = EnvGuard::set(&[("CURSOR_CONFIG_DIR", custom.as_os_str())]);
        crate::session::config::update_config(|config| {
            config.environment = vec!["CURSOR_CONFIG_DIR".to_string()];
        })
        .unwrap();

        let mut inst = tool_instance("cursor", "/tmp/test");
        inst.pending_host_env = vec![(
            "CURSOR_CONFIG_DIR".to_string(),
            temp.path()
                .join("undisclosed-dynamic-path")
                .to_string_lossy()
                .into_owned(),
        )];
        let config = crate::session::config::profile_config::resolve_config_or_warn("");
        let sidecar = crate::agents::get_agent("cursor")
            .unwrap()
            .sidecar_hooks
            .as_ref()
            .unwrap();

        assert_eq!(
            sidecar_host_config_path_for(
                &inst.tool,
                inst.resolved_agent().unwrap(),
                sidecar,
                temp.path(),
                &config.session,
                &inst.resolved_host_environment(),
            ),
            temp.path().join("undisclosed-dynamic-path/hooks.json")
        );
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

    #[test]
    #[serial_test::serial]
    fn profile_home_routes_host_hook_installation() {
        let process_home = tempfile::tempdir().unwrap();
        let profile_home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[
            ("HOME", process_home.path().as_os_str()),
            ("AOE_TEST_ALT_HOME", profile_home.path().as_os_str()),
        ]);
        let _app = crate::session::test_support::isolate_app_dir_at(process_home.path());
        acknowledge_hooks();
        crate::session::config::update_config(|config| {
            config.environment = vec!["HOME=$AOE_TEST_ALT_HOME".to_string()];
        })
        .unwrap();
        let mut inst = Instance::new("profile home", "/tmp/test");
        inst.tool = "cursor".to_string();

        assert_eq!(
            host_home(&inst.resolved_host_environment()).as_deref(),
            Some(profile_home.path())
        );
        inst.install_agent_status_hooks(crate::agents::get_agent("cursor"));

        assert!(profile_home.path().join(".cursor/hooks.json").is_file());
        assert!(!process_home.path().join(".cursor/hooks.json").exists());
        assert!(inst.identity_publisher_launched);
    }

    /// A resumed Claude session runs against the store its binding records,
    /// which the native execution exports as `CLAUDE_CONFIG_DIR` and the
    /// profile environment never sees. Hooks resolved from that environment
    /// therefore land in `~/.claude/settings.json`, a file Claude does not
    /// open: no identity publication, no status events. The routed store has
    /// to reach both the guard that approves the path and the installer that
    /// writes it, so the file written is the file the guard approved.
    #[test]
    #[serial_test::serial]
    fn a_routed_claude_store_receives_the_hooks_the_guard_approved() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let routed = tmp.path().join("recorded-store");
        std::fs::create_dir_all(&routed).unwrap();
        acknowledge_hooks();
        let sid = "11111111-1111-4111-8111-111111111111";
        let mut inst = tool_instance("claude", tmp.path().to_str().unwrap());
        inst.resume_intent = crate::session::instance::ResumeIntent::Use(sid.into());
        inst.resume_binding = Some(crate::session::instance::ConversationBinding {
            session_id: sid.into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec![routed.clone()],
                configuration: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: Some(true),
            }),
            provenance: crate::session::instance::ConversationProvenance::Observed,
            transcript_path: None,
        });
        let agent = crate::agents::get_agent("claude").unwrap();

        inst.ensure_disclosed_host_hook_path(Some(agent)).unwrap();
        inst.install_agent_status_hooks(Some(agent));

        let installed = std::fs::read_to_string(routed.join("settings.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&installed).unwrap();
        assert!(
            installed.contains("__extract-session-id"),
            "the routed store carries no identity hook: {installed}"
        );
        assert!(parsed["hooks"]["SessionStart"].is_array());
        assert!(
            !tmp.path().join(".claude/settings.json").exists(),
            "hooks landed outside the store the launch routes to"
        );
        assert!(inst.identity_publisher_launched);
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

    /// A declared agent aliased to a built-in through `detect_as` still gets its own
    /// hooks and trust on a host launch.
    #[test]
    #[serial_test::serial]
    fn a_declared_agent_is_selected_before_its_detect_as_alias() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        crate::session::test_support::install_agent_plugin(
            "acme.aliased-declared",
            "id = \"acme.aliased-declared\"\nname = \"Aliased\"\nversion = \"1.0.0\"\n\
             api_version = 28\n[[agent_integrations]]\ntool = \"example-helper\"\n\
             command = \"example-helper\"\n[agent_integrations.hooks]\n\
             settings_rel_path = \".example/settings.json\"\nformat = \"json_settings\"\n\
             [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n\
             [agent_integrations.trust]\nfile = \".example.json\"\nlocation = \"config_dir_or_home\"\n\
             pointer = \"/projects/{path}/trusted\"\nvalue = true\nsandbox = \"always\"\n",
        );
        let mut instance = tool_instance("example-helper", tmp.path().to_str().unwrap());
        instance.detect_as = "claude".into();

        let name = instance.with_hook_agent(|_, agent| agent.map(|a| a.name.to_string()));

        assert_eq!(name.as_deref(), Some("example-helper"));
    }

    /// A declaration whose command is a built-in binary is disclosed as the
    /// declaration, which is what launch installs.
    #[test]
    #[serial_test::serial]
    fn disclosure_prefers_the_declaration_over_the_built_in_its_command_names() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        crate::session::test_support::install_agent_plugin(
            "acme.declared-claude-command",
            "id = \"acme.declared-claude-command\"\nname = \"Declared\"\nversion = \"1.0.0\"\n\
             api_version = 28\n[[agent_integrations]]\ntool = \"example-helper\"\n\
             command = \"claude\"\n[agent_integrations.hooks]\n\
             settings_rel_path = \".example/settings.json\"\nformat = \"json_settings\"\n\
             [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n",
        );
        let config = crate::session::config::profile_config::resolve_config_or_warn("");
        assert_eq!(
            host_hook_agent("example-helper", "claude", &config.session).map(|a| a.name),
            Some("claude"),
            "the command alone names the built-in"
        );
        let declared = host_hook_declared_agent("example-helper", "claude", &config.session)
            .expect("the declaration is selected first");
        let paths = declared
            .with_definition(|agent| {
                host_hook_disclosure("example-helper", agent, &config).settings_paths
            })
            .unwrap();
        assert_eq!(
            paths,
            vec![tmp
                .path()
                .join(".example/settings.json")
                .to_string_lossy()
                .into_owned()]
        );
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
        let _env = EnvGuard::unset(&["EXAMPLE_CONFIG_DIR"]);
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
                this.install_agent_status_hooks(agent);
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
    }

    #[test]
    #[serial_test::serial]
    fn codex_hook_installer_follows_detect_as_and_profile_hook_setting() {
        // (tool, profile config, global hooks off, expect status hooks)
        for (tool, profile, global_off, status_hooks) in [
            ("my-codex-wrapper", None, false, true),
            (
                "codex",
                Some("[session]\nagent_status_hooks = false\n"),
                false,
                false,
            ),
            (
                "codex",
                Some("[session]\nagent_status_hooks = true\n"),
                true,
                true,
            ),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let _codex_home_guard = EnvGuard::unset(&["CODEX_HOME"]);
            let _home_guard = crate::session::test_support::isolate_home(tmp.path());
            if global_off {
                crate::session::config::update_config(|global| {
                    global.session.agent_status_hooks = false;
                })
                .unwrap();
            }
            acknowledge_hooks();
            let mut inst = hook_inst(tool);
            inst.detect_as = "codex".to_string();
            if let Some(config) = profile {
                write_profile("codex-hooks", config);
                inst.source_profile = "codex-hooks".to_string();
            }
            inst.install_agent_status_hooks(crate::agents::get_agent(&inst.detect_as));

            let hooks = tmp.path().join(".codex").join("hooks.json");
            // The publisher names Codex, the pane's `AOE_AGENT_BIN`, even under a wrapper.
            assert!(
                std::fs::read_to_string(&hooks)
                    .unwrap()
                    .contains("__extract-session-id --field session-id --agent codex"),
                "{tool} {profile:?}"
            );
            if status_hooks {
                assert_aoe_codex_hooks(&hooks);
            } else {
                // The `SessionStart` identity publisher is not optional; only it remains.
                let parsed: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&hooks).unwrap()).unwrap();
                assert!(
                    parsed["hooks"]["PreToolUse"].is_null(),
                    "{tool} {profile:?}"
                );
                assert!(
                    parsed["hooks"]["SessionStart"]
                        .to_string()
                        .contains("__extract-session-id"),
                    "{tool} {profile:?}"
                );
            }
            assert!(!tmp.path().join(".codex").join("config.toml").exists());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_hook_installer_uses_resolved_codex_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _codex_home_guard = EnvGuard::unset(&["CODEX_HOME"]);
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());

        let profile_codex_home = tmp.path().join("profile-codex-home");
        let resolved_codex_home = tmp.path().join("before-session-codex-home");
        let profile_dir = crate::session::get_profile_dir("codex-profile").unwrap();
        std::fs::write(
            profile_dir.join("config.toml"),
            format!(
                "environment = [\"CODEX_HOME={}\"]\n",
                profile_codex_home.display()
            ),
        )
        .unwrap();

        acknowledge_hooks();
        let mut inst = hook_inst("codex");
        inst.source_profile = "codex-profile".to_string();
        inst.pending_host_env = vec![(
            "CODEX_HOME".to_string(),
            resolved_codex_home.to_string_lossy().into_owned(),
        )];
        inst.install_agent_status_hooks(crate::agents::get_agent(&inst.detect_as));

        assert_aoe_codex_hooks(&resolved_codex_home.join("hooks.json"));
        assert!(!profile_codex_home.join("hooks.json").exists());
        assert!(!tmp.path().join(".codex").join("hooks.json").exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_codex_host_hook_install_honors_codex_feature_opt_out() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _codex_home_guard = EnvGuard::unset(&["CODEX_HOME"]);
        let _home_guard = EnvGuard::set(&[("HOME", tmp.path())]);
        let profile_config = crate::session::config::Config::default();
        let agent = crate::agents::get_agent("codex").unwrap();
        let events = crate::agents::resolved_hook_events(agent, &profile_config).unwrap();

        let writes = [
            ("hooks-off", "[features]\nhooks = false\n"),
            ("legacy-hooks-off", "[features]\ncodex_hooks = false\n"),
            ("hooks-on", "[features]\nhooks = true\n"),
        ]
        .map(|(case, config)| {
            let codex_home = tmp.path().join(case);
            std::fs::create_dir_all(&codex_home).unwrap();
            std::fs::write(codex_home.join("config.toml"), config).unwrap();

            let mut inst = Instance::new(case, "/tmp/test");
            inst.tool = "codex".to_string();
            inst.detect_as = "codex".to_string();
            inst.pending_host_env = vec![(
                "CODEX_HOME".to_string(),
                codex_home.to_string_lossy().into_owned(),
            )];
            let environment = inst.resolved_host_environment();
            let home = host_home(&environment).unwrap();
            inst.install_host_hooks(agent, &home, &profile_config.session, &environment, &events);

            codex_home.join("hooks.json").exists()
        });

        assert_eq!(writes, [false, false, true]);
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
            let events =
                resolved_host_hook_events(agent, &config, config.session.agent_status_hooks)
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

        let events = resolved_host_hook_events(agent, &config, config.session.agent_status_hooks)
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

    /// Only Codex reads a feature flag, and only beside its own hooks.json.
    /// Kimi and settl name a `config.toml` too, so a probe that reads it for
    /// every agent drops events their installer still writes.
    #[test]
    #[serial_test::serial]
    fn only_codex_reads_a_feature_flag_beside_its_hooks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home = crate::session::test_support::isolate_home(tmp.path());
        let _env = EnvGuard::unset(&["CODEX_HOME", "CLAUDE_CONFIG_DIR"]);
        let config = crate::session::config::Config::default();

        for (tool, file) in [
            ("codex", ".codex/hooks.json"),
            ("kimi", ".kimi-code/config.toml"),
            ("settl", ".settl/config.toml"),
        ] {
            let host = tmp.path().join(file).parent().unwrap().to_path_buf();
            std::fs::create_dir_all(&host).unwrap();
            std::fs::write(host.join("config.toml"), "[features]\nhooks = false\n").unwrap();

            let agent = crate::agents::get_agent(tool).unwrap();
            let disclosure = host_hook_disclosure(tool, agent, &config);
            assert_eq!(
                disclosure.disabled_by_agent.is_some(),
                tool == "codex",
                "{tool}: only codex honours a feature flag beside its hooks"
            );
            assert!(
                !disclosure.hook_commands.is_empty() || tool == "codex",
                "{tool}: its events must stay listed"
            );
        }
    }

    /// Checked against the agent the resolver names and the file that
    /// resolver's own rules pick, never against `status_agent`, which routes
    /// through the same function and would stay green if the direct lookup
    /// were removed.
    #[test]
    #[serial_test::serial]
    fn disclosed_agent_follows_the_resolver_that_picks_the_launch_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let corpdir = tmp.path().join("corpdir");

        // (label, custom command, extra session config, expected agent, expected file)
        let cases = [
            (
                "a command that is a built-in binary resolves to that binary, not the alias",
                "claude",
                "",
                "claude",
                ".claude/settings.json",
            ),
            (
                "a declared contract the launch rejects falls through to the alias",
                "acme-wrapper",
                "[session.agent_execution_as]\ncorp = \"claude\"\n",
                "codex",
                ".codex/hooks.json",
            ),
            (
                "a namespaced wrapper honors the declared contract",
                "acme-wrapper",
                "[session.agent_execution_as]\ncorp = \"claude\"\n\
                 [session.agent_config_dir]\ncorp = \"CORPDIR\"\n",
                "claude",
                "CORPDIR/settings.json",
            ),
        ];

        for (label, command, extra, expected_agent, expected_file) in cases {
            write_profile(
                "disclosed-agent",
                &format!(
                    "[session.custom_agents]\ncorp = \"{command}\"\n\n\
                     [session.agent_detect_as]\ncorp = \"codex\"\n\n{extra}"
                )
                .replace("CORPDIR", &corpdir.display().to_string()),
            );
            let config =
                crate::session::config::profile_config::resolve_config_or_warn("disclosed-agent");
            let session = &config.session;
            let agent = host_hook_agent("corp", &session.launch_command_for("corp"), session);
            assert_eq!(
                agent.map(|agent| agent.name),
                Some(expected_agent),
                "{label}"
            );

            let disclosure = host_hook_disclosure("corp", agent.expect("resolved"), &config);
            let disclosed = disclosure.settings_paths.join(" ");
            let expected = expected_file.replace("CORPDIR", &corpdir.display().to_string());
            assert!(
                disclosed.ends_with(&expected),
                "{label}: disclosed {disclosed}"
            );
        }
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
                Some("[session]\nagent_status_hooks = false\n"),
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
            inst.install_agent_status_hooks(agent);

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

    #[test]
    #[serial_test::serial]
    fn identity_hooks_remain_when_status_hooks_are_disabled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let profile_dir = crate::session::get_profile_dir("identity-only-hooks").unwrap();
        let custom_config = tmp.path().join("cursor-custom");
        std::fs::write(
            profile_dir.join("config.toml"),
            format!(
                "[session]\nagent_status_hooks = false\nagent_config_dir = {{ cursor = \"{}\" }}\n",
                custom_config.display()
            ),
        )
        .unwrap();

        acknowledge_hooks();
        let mut inst = hook_inst("cursor");
        inst.source_profile = "identity-only-hooks".to_string();
        inst.install_agent_status_hooks(crate::agents::get_agent("cursor"));

        let hooks_path = custom_config.join("hooks.json");
        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let entries = hooks["hooks"]["beforeSubmitPrompt"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0]["command"]
            .as_str()
            .unwrap()
            .contains("conversation-id-or-session-id"));
        assert!(!tmp.path().join(".cursor/hooks.json").exists());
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

    // Exactly one writer per origin: the bundled Claude fallback writes the
    // record by name, byte for byte what the built-in entry wrote, while a
    // declaration taking over `claude` writes only its own table, or nothing.
    #[test]
    #[serial_test::serial]
    fn claude_host_trust_has_one_writer_per_origin() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let tmp = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(tmp.path());
        let _app = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        crate::session::config::update_config(|config| {
            config.session.pre_trust_agent_folders = true;
        })
        .unwrap();
        let project = tmp.path().join("repo");
        std::fs::create_dir_all(&project).unwrap();
        let project_path = std::fs::canonicalize(&project).unwrap();
        let project_path = project_path.to_str().unwrap();
        let record = tmp.path().join(".claude.json");
        let trust = || {
            let mut inst = tool_instance("claude", project_path);
            inst.with_hook_agent(|this, agent| {
                let agent = agent.expect("claude resolves");
                this.ensure_host_folder_trust(Some(agent));
                (
                    crate::agents::is_native(agent),
                    crate::agents::declared_trust(agent).is_some(),
                )
            })
        };

        let expected = tmp.path().join("expected.json");
        crate::hooks::trust_claude_project(
            &expected,
            project_path,
            crate::hooks::SymlinkPolicy::Follow,
        )
        .unwrap();
        assert_eq!(trust(), (true, false));
        assert_eq!(
            std::fs::read(&record).unwrap(),
            std::fs::read(&expected).unwrap()
        );
        std::fs::remove_file(&record).unwrap();

        // A custom agent named `claude` resolves to the same native identity.
        crate::session::config::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("claude".into(), "my-claude".into());
        })
        .unwrap();
        assert_eq!(trust(), (true, false));
        assert_eq!(
            std::fs::read(&record).unwrap(),
            std::fs::read(&expected).unwrap()
        );
        std::fs::remove_file(&record).unwrap();
        crate::session::config::update_config(|config| {
            config.session.custom_agents.remove("claude");
        })
        .unwrap();

        let manifest = |trust: &str| {
            format!(
                "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
                 api_version = 28\n[[agent_integrations]]\ntool = \"claude\"\n\
                 command = \"claude-next\"\n[agent_integrations.launch]\n\
                 oneshot_flag = \"-p\"\n{trust}"
            )
        };
        crate::session::test_support::install_agent_plugin("aoe.claude", &manifest(""));
        assert_eq!(trust(), (false, false));
        assert!(
            !record.exists(),
            "a takeover without a table writes nothing"
        );

        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            &manifest(
                "[agent_integrations.trust]\nfile = \".claude-next.json\"\n\
                 location = \"config_dir_or_home\"\npointer = \"/projects/{path}/trusted\"\n\
                 value = true\nsandbox = \"always\"\n",
            ),
        );
        assert_eq!(trust(), (false, true));
        assert!(
            !record.exists(),
            "a declared table replaces the native record"
        );
        let declared: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".claude-next.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(declared["projects"][project_path]["trusted"], true);
    }

    #[test]
    #[serial_test::serial]
    fn launch_hooks_run_without_title_or_lifecycle_flocks() {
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

        for restart in [false, true] {
            let label = if restart { "restart" } else { "start" };
            let profile = format!("lifecycle-hook-{label}");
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
            let title = format!("lifecycle hook {label}");
            let mut instance = Instance::new(&title, temp.path().to_str().unwrap());
            instance.source_profile = profile.clone();
            instance.command = "sleep 30".to_string();
            storage
                .update(|instances, _groups| {
                    instances.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            if restart {
                instance
                    .tmux_session()
                    .unwrap()
                    .create(temp.path().to_str().unwrap(), Some("sleep 30"), &profile)
                    .unwrap();
            }

            let (launch_tx, launch_rx) = std::sync::mpsc::channel();
            let launch = std::thread::spawn(move || {
                let result = if restart {
                    instance.restart_with_size_opts(None, false).map(|_| ())
                } else {
                    instance.start_with_size_opts(None, false).map(|_| ())
                };
                launch_tx.send((result, instance)).unwrap();
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(ready.exists(), "{label} hook did not start");

            let lock_storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            let id = storage.load().unwrap()[0].id.clone();
            let release_for_lock = release.clone();
            let (title_tx, title_rx) = std::sync::mpsc::channel();
            let (lock_tx, lock_rx) = std::sync::mpsc::channel();
            let lock = std::thread::spawn(move || {
                let title_guard = crate::session::storage::acquire_session_title_lock(&id).unwrap();
                title_tx.send(()).unwrap();
                let lifecycle_guard = lock_storage.acquire_instance_lifecycle_lock(&id).unwrap();
                drop(lifecycle_guard);
                drop(title_guard);
                std::fs::write(release_for_lock, b"release").unwrap();
                lock_tx.send(()).unwrap();
            });
            let title_acquired = title_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok();
            let both_acquired = title_acquired
                && lock_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_ok();
            if !both_acquired {
                std::fs::write(&release, b"release").unwrap();
            }

            let (result, instance) = launch_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            launch.join().unwrap();
            lock.join().unwrap();
            let _ = instance.tmux_session().unwrap().kill();
            assert!(
                title_acquired,
                "{label} hook ran while the title mutation flock was held"
            );
            assert!(
                both_acquired,
                "{label} hook ran while the lifecycle flock was held"
            );
            result.unwrap();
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
                let _ = session.kill();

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

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn sandbox_login_gate_tmux_launch_fails_before_the_runtime() {
        tmux_launch_is_refused_before_the_runtime(None);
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
            let _ = std::fs::remove_file(&counter);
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
            let _ = session.kill();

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
    fn host_launch_env_prefix_adds_identity_only_for_hooks() {
        for agent in ["codex", "hermes", "settl", "claude", "kiro", "kimi"] {
            let binary = crate::agents::get_agent(agent).unwrap().binary;
            for program in [None, Some(binary)] {
                assert_eq!(
                    host_launch_env_prefix(
                        "work",
                        "abc123",
                        crate::agents::get_agent(agent),
                        program
                    ),
                    expected_status_prefix("work", "abc123", agent)
                );
            }
        }
        assert_eq!(
            host_launch_env_prefix("work", "abc123", crate::agents::get_agent("opencode"), None),
            ""
        );
    }

    /// A renamed launch (`company-codex` running Codex) tells the identity hook its name, so the
    /// hook's ancestor walk counts the outer agent and refuses a nested `codex exec`.
    #[test]
    fn host_launch_env_prefix_names_a_renamed_launched_program() {
        let prefix = host_launch_env_prefix(
            "work",
            "abc123",
            crate::agents::get_agent("codex"),
            Some("company-codex"),
        );
        let expected = format!(
            "AOE_AGENT_BIN={} AOE_AGENT_PROGRAM={} ",
            shell_escape("codex"),
            shell_escape("company-codex")
        );
        assert!(prefix.ends_with(&expected), "{prefix}");
    }

    #[test]
    #[serial_test::serial]
    fn disabling_status_hooks_removes_stale_aoe_entries_but_keeps_foreign_hooks() {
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
            inst.install_agent_status_hooks(agent);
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

            write_profile(
                "cleanup-disabled-hooks",
                "[session]\nagent_status_hooks = false\n",
            );
            inst.source_profile = "cleanup-disabled-hooks".to_string();
            inst.ensure_disclosed_host_hook_path(agent).unwrap();
            inst.install_agent_status_hooks(agent);

            let content = std::fs::read_to_string(path).unwrap();
            assert!(content.contains("printf foreign"), "{tool}");
            assert!(!content.contains("aoe-hooks"), "{tool}");
            assert!(!inst.identity_publisher_launched, "{tool}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn declared_generic_agent_config_roots_win_for_guard_and_install() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("app"));
        let _env = EnvGuard::set(&[("HOME", tmp.path().as_os_str())]);
        acknowledge_hooks();

        for (tool, env_key, filename) in [
            ("codex", "CODEX_HOME", "hooks.json"),
            ("claude", "CLAUDE_CONFIG_DIR", "settings.json"),
        ] {
            let profile = format!("declared-root-{tool}");
            let root = tmp.path().join(format!("custom-{tool}"));
            let profile_dir = crate::session::get_profile_dir(&profile).unwrap();
            std::fs::write(
                profile_dir.join("config.toml"),
                format!(
                    r#"environment = ["{env_key}=/profile/ignored"]
[session.agent_config_dir]
{tool} = "{}"
"#,
                    root.display()
                ),
            )
            .unwrap();

            let mut inst = Instance::new(tool, "/tmp/test");
            inst.tool = tool.to_string();
            inst.detect_as = tool.to_string();
            inst.source_profile = profile;
            inst.pending_host_env = vec![
                ("HOME".to_string(), "/runtime/ignored".to_string()),
                (env_key.to_string(), "/runtime/ignored-config".to_string()),
            ];
            inst.ensure_disclosed_host_hook_path(crate::agents::get_agent(tool))
                .unwrap();
            inst.install_agent_status_hooks(crate::agents::get_agent(tool));

            let path = root.join(filename);
            assert!(
                path.is_file(),
                "missing declared hook path {}",
                path.display()
            );
            assert!(std::fs::read_to_string(path).unwrap().contains("aoe-hooks"));
        }
    }
}
