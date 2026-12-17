//! Native session creation shared by HTTP and plugin callers.
//! Admitted work owns provisioning, canonical commits and launch completion.

use std::sync::Arc;

use crate::session::Instance;
use anyhow::Context;

use super::session_service::SessionService;

/// The Agent a structured spawn of `instance` reads its defaults and pin under, with the
/// config it reads them from. `GET /api/sessions/{id}/acp-default-model` answers with this too.
pub(crate) fn spawn_defaults_agent(instance: &Instance) -> (String, crate::session::Config) {
    let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        &instance.source_profile,
        instance.repo_config_path(),
    );
    let key = crate::acp::pick_acp_agent_name(
        &crate::acp::AgentRegistry::with_defaults(),
        &config.session,
        &config.acp,
        &instance.tool,
        instance.agent_name.as_deref(),
    );
    (key, config)
}

/// The bundled agent's built-in model is an Anthropic id an Otari key cannot
/// authenticate, so its first Structured launch saves the gateway model `aoe setup`
/// would. `config` gets it too, so this launch runs on it. The save goes to `profile`,
/// whose credentials chose it, so another profile's launch detects its own. A host launch
/// with a `before_session` hook is left on the adapter's default and saves nothing: the
/// hook's env, which may carry the key, is not known yet.
fn pin_bundled_gateway_model(
    agent: &str,
    profile: &str,
    config: &mut crate::session::Config,
    sandbox: Option<&crate::session::SandboxInfo>,
) {
    let hook_env_unknown = !sandbox.is_some_and(|sandbox| sandbox.enabled)
        && !config.host_hooks.before_session.is_empty();
    if hook_env_unknown {
        return;
    }
    let Some(model) = launch_gateway_model_for(agent, config, sandbox) else {
        return;
    };
    let profile = crate::session::config::effective_profile(profile);
    if let Err(error) = save_profile_agent_model(&profile, agent, model) {
        tracing::warn!(target: "session.spawn", agent = %agent, profile = %profile, error = %error, "could not save the gateway model");
    }
    config
        .acp
        .acp_defaults
        .entry(agent.to_string())
        .or_default()
        .model = Some(model.to_string());
}

/// Sets `acp.acp_defaults.<agent>.model` in `profile`'s overrides, unless it has one.
fn save_profile_agent_model(profile: &str, agent: &str, model: &str) -> anyhow::Result<()> {
    use serde_json::{Map, Value};
    fn table<'a>(
        map: &'a mut Map<String, Value>,
        key: &str,
    ) -> anyhow::Result<&'a mut Map<String, Value>> {
        map.entry(key)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .with_context(|| format!("`{key}` is not a table"))
    }
    crate::session::config::profile_config::update_profile_config(profile, |config| {
        let defaults = table(
            table(table(&mut config.overrides, "acp")?, "acp_defaults")?,
            agent,
        )?;
        defaults
            .entry("model")
            .or_insert_with(|| Value::String(model.to_string()));
        Ok(())
    })
}

/// The env pairs a Structured launch hands the adapter, and whether the Daemon's own env
/// reaches it underneath. A sandboxed adapter gets its sandbox environment plus the
/// allowlisted Daemon variables the launch forwards, and nothing else of the Daemon's.
fn adapter_launch_pairs(
    agent: &str,
    config: &crate::session::Config,
    sandbox: Option<&crate::session::SandboxInfo>,
) -> (Vec<(String, String)>, bool) {
    let Some(sandbox) = sandbox.filter(|sandbox| sandbox.enabled) else {
        let host = crate::session::environment::resolve_host_environment_pairs(&config.environment);
        return (host, true);
    };
    let env = crate::session::environment::collect_environment(&config.sandbox, sandbox);
    let env = crate::acp::launch_env::effective_launch_env(agent, &config.session, &env, &[]);
    let pairs = env
        .iter()
        .map(|entry| (entry.key().to_string(), entry.value().to_string()))
        .collect();
    (pairs, false)
}

/// [`crate::acp::quickstart::launch_gateway_model`] over the env the adapter gets: the
/// launch's env pairs, then the Daemon's own env where it reaches the adapter.
fn launch_gateway_model_for(
    agent: &str,
    config: &crate::session::Config,
    sandbox: Option<&crate::session::SandboxInfo>,
) -> Option<&'static str> {
    let (pairs, daemon_env) = adapter_launch_pairs(agent, config, sandbox);
    let env = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| daemon_env.then(|| std::env::var(name).ok()).flatten())
    };
    crate::acp::quickstart::launch_gateway_model(agent, &config.acp, &env)
}

/// A structured session's first prompt, given with its create.
#[derive(Debug, Clone)]
pub(crate) struct InitialTurn {
    pub text: String,
    pub origin: crate::daemon::PromptOrigin,
    /// The session that created this one over MCP, recorded as the turn's sender.
    pub origin_session: Option<String>,
}

impl InitialTurn {
    pub(crate) fn new(text: String, origin: crate::daemon::PromptOrigin) -> Self {
        Self {
            text,
            origin,
            origin_session: None,
        }
    }
}

/// Validated creation inputs shared by HTTP and plugin callers.
pub(crate) struct StructuredSessionSpec {
    pub title: Option<String>,
    pub title_typed: bool,
    pub size: Option<crate::daemon::TerminalSize>,
    pub path: String,
    pub group: String,
    pub tool: String,
    pub worktree_enabled: bool,
    pub worktree_branch: Option<String>,
    pub create_new_branch: bool,
    pub base_branch: Option<String>,
    pub sandbox: bool,
    pub sandbox_image: Option<String>,
    /// Force-pull the Sandbox image before the create hooks.
    pub pull_latest_image: bool,
    pub yolo_mode: bool,
    pub extra_env: Vec<String>,
    /// Host-only env for `host_hooks.before_start`; never enters the container.
    pub before_start_hook_env: Vec<String>,
    pub extra_args: String,
    pub command_override: String,
    pub extra_repo_paths: Vec<String>,
    pub workspace: bool,
    /// Per-repo creation bases as `(selector, base)` pairs. See #3329.
    pub repo_base_branches: Vec<(String, String)>,
    pub scratch: bool,
    pub trust_hooks: Option<bool>,
    pub trust_review: Option<crate::daemon::CreationTrustFingerprint>,
    /// Create without setup: skip `on_create` and tag the row.
    pub skip_on_create: bool,
    pub custom_instruction: Option<String>,
    /// External work-queue dispatcher completion callback, persisted onto
    /// the created instance. See #3156.
    pub callback_url: Option<String>,
    /// Idempotency key, persisted onto the created instance so a retry (even
    /// across a daemon restart) can be matched back to it. See #3156.
    pub idempotency_key: Option<String>,
    /// Resolved source profile (request profile, else the server default).
    pub profile: String,
    /// Creating plugin id, when the caller is a plugin worker rather than a
    /// user surface. Stamped by `SessionService::create_structured_session`,
    /// never decoded from a request body. See #2897.
    pub created_by_plugin: Option<String>,
    /// Plugin create-idempotency record to persist with the instance,
    /// stamped alongside `created_by_plugin`.
    pub plugin_create_idempotency: Option<crate::session::PluginCreateIdempotency>,
    /// Suggestion the session was started from, persisted onto the instance.
    pub suggestion: Option<crate::session::SuggestionOrigin>,
    /// Persisted with the instance in the same write, and delivered once the ACP worker is live.
    pub pending_initial_turn: Option<InitialTurn>,
    /// The session this one is a sub-session of, already checked by the caller.
    pub parent_session_id: Option<String>,
    /// The new session's own `mcp.access` level.
    pub mcp_access: Option<crate::session::config::McpAccess>,
    /// Explicit ACP approval-mode id to persist on the instance; the
    /// supervisor applies it after every worker (re)spawn. Stamped by the
    /// plugin host create path after host-side classification.
    pub acp_mode_id: Option<String>,
    pub view: crate::session::View,
    pub agent_name: Option<String>,
    pub agent_model: Option<String>,
    pub agent_effort: Option<String>,
    pub import_acp_session_id: Option<String>,
    pub import_binding: Option<crate::session::ConversationBinding>,
    pub fork_seed: Option<crate::session::ForkSeed>,
    pub mcp_toggles: crate::session::mcp::mcp_toggle::McpToggles,
    pub fork_workspace: Option<crate::session::WorkspaceInfo>,
    /// Id the new Session takes, when the caller named it before creating.
    pub session_id: Option<String>,
    /// Where the web wizard polls this create's stage and hook output.
    pub progress: Option<Arc<crate::server::create_progress::CreateProgress>>,
    pub cli: Option<crate::daemon::CliCreationOptions>,
}

/// Created session and transient warnings; HTTP row authority is the runtime snapshot.
pub(crate) struct SpawnOutcome {
    pub instance: Instance,
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CliDuplicateSession(anyhow::Error);

#[derive(Debug, thiserror::Error)]
#[error("CLI creation committed, but finalization was not confirmed")]
pub(crate) struct CliCreationOutcomeUnknown;

/// Marker error the core returns when the blocking build task panicked, so the
/// HTTP handler can keep answering `500 Internal Server Error` for that case
/// while a plain build failure stays `400`. Mirrors the existing
/// `HooksNeedTrust` downcast pattern in the handler.
#[derive(Debug)]
pub(crate) struct SessionBuildPanicked(pub String);

impl std::fmt::Display for SessionBuildPanicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SessionBuildPanicked {}

/// A create's requested pull of the latest Sandbox image failed; `detail` is the
/// runtime's sanitized stderr.
#[derive(Debug, thiserror::Error)]
#[error("Couldn't pull the latest Sandbox image {image}: {}", match .failure { UpdateFailure::Cancelled => CANCELLED_UPDATE, UpdateFailure::Pull(_) => .detail.as_str() })]
pub(crate) struct ImageUpdateFailed {
    pub image: String,
    /// The runtime's output; local owners only.
    pub detail: String,
    pub failure: UpdateFailure,
}

/// Why a create's pull of the latest image failed; every caller may be told either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateFailure {
    Pull(crate::containers::image_pull::PullFailureReason),
    /// The shared pull was cancelled for everyone.
    Cancelled,
}

pub(crate) const CANCELLED_UPDATE: &str = "the update was cancelled";

/// A CLI Terminal create with no `on_create` to run needs only an installed runtime; a pull needs it running.
fn sandbox_readiness(
    cli: bool,
    view: crate::session::View,
    on_create_runs: bool,
    pull_latest_image: bool,
) -> crate::session::builder::SandboxReadiness {
    if cli && view == crate::session::View::Terminal && !on_create_runs && !pull_latest_image {
        crate::session::builder::SandboxReadiness::InstalledOnly
    } else {
        crate::session::builder::SandboxReadiness::RequireRunning
    }
}

/// Force-pulls `image` for a create that asked for the latest one; a cancel kills the pull.
fn pull_latest(
    image: &str,
    progress: Option<&crate::server::create_progress::CreateProgress>,
    cancel: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    if let Some(progress) = progress {
        progress.set_stage(crate::server::create_progress::CreateStage::PullingImage);
    }
    let runtime = crate::containers::get_container_runtime();
    runtime
        .pull_image_until_cancelled(image, cancel)
        .map_err(create_pull_error)?;
    crate::server::api::invalidate_sandbox_image_status(&runtime, image);
    Ok(())
}

/// A create's own cancel stops the create; a pull cancelled for everyone fails it.
fn create_pull_error(error: crate::containers::error::DockerError) -> anyhow::Error {
    use crate::containers::error::DockerError;
    match error {
        DockerError::Cancelled(_) => crate::server::session_service::CreationCancelled.into(),
        DockerError::ImagePullFailed {
            image,
            detail,
            reason,
            ..
        } => ImageUpdateFailed {
            image,
            detail,
            failure: UpdateFailure::Pull(reason),
        }
        .into(),
        DockerError::PullCancelled(image) => ImageUpdateFailed {
            image,
            detail: String::new(),
            failure: UpdateFailure::Cancelled,
        }
        .into(),
        other => other.into(),
    }
}

/// Build, persist, and register a session, spawning its ACP worker when the
/// resolved view is structured. Returns the created instance and any build
/// warnings; a build-time panic is surfaced as a [`SessionBuildPanicked`] error
/// and a repo-trust refusal propagates as-is so the caller can map it.
pub(crate) async fn spawn_structured_session(
    service: &Arc<SessionService>,
    spec: StructuredSessionSpec,
) -> anyhow::Result<SpawnOutcome> {
    let state = service.native_state()?;
    let worker_state = state.clone();

    let result = tokio::task::spawn_blocking(move || {
        use crate::daemon::CreationPhase;
        use crate::session::builder::{self, InstanceParams};
        use crate::session::{LifecycleOperation, SessionStore, Status};
        let runtime = tokio::runtime::Handle::current();
        let namespace = runtime.block_on(worker_state.profile_namespace.read());
        let mut native = super::session_store::NativeSessionStore::open(
            worker_state.clone(), &spec.profile, None,
        )?;
        let creation_profile = worker_state.session_service.claim_creation_profile(&spec.profile);
        let config = native.configuration(Some(&spec.profile))?;
        drop(namespace);

        let StructuredSessionSpec {
            title,
            title_typed,
            size,
            path,
            group,
            tool,
            worktree_enabled,
            worktree_branch,
            create_new_branch,
            base_branch,
            sandbox,
            sandbox_image,
            pull_latest_image,
            yolo_mode,
            extra_env,
            before_start_hook_env,
            extra_args,
            command_override,
            extra_repo_paths,
            workspace,
            repo_base_branches,
            scratch,
            trust_hooks,
            trust_review,
            skip_on_create,
            custom_instruction,
            callback_url,
            idempotency_key,
            profile,
            created_by_plugin,
            plugin_create_idempotency,
            suggestion,
            pending_initial_turn,
            parent_session_id,
            mcp_access,
            acp_mode_id,
            view,
            agent_name,
            agent_model,
            agent_effort,
            import_acp_session_id,
            import_binding,
            fork_seed,
            mcp_toggles,
            fork_workspace,
            session_id,
            progress,
            cli,
        } = spec;

        // Blank resolves against the profile-merged config in the builder.
        let sandbox_image = sandbox_image.unwrap_or_default();

        let extra_repo_paths: Vec<String> = extra_repo_paths
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();

        // Persist approval against the source repository before provisioning can run Git hooks.
        let original_path = path.clone();
        let mut hook_plan = crate::server::api::sessions::resolve_create_hook_plan(
            &profile,
            &config.hooks,
            std::path::Path::new(&original_path),
            scratch,
            trust_hooks,
            trust_review.as_ref(),
        )?;
        let created_without_setup = hook_plan.apply_skip_on_create(skip_on_create);
        if let Some((hooks_hash, mcp_hash)) = &hook_plan.trust_write {
            crate::session::config::repo_config::trust_repo(
                std::path::Path::new(&original_path), hooks_hash.as_deref(), mcp_hash.as_deref(),
            )?;
        }

        let title = title.unwrap_or_default();
        let worktree_branch = worktree_branch
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty());

        let sandbox_readiness = sandbox_readiness(
            cli.is_some(),
            view,
            !hook_plan.on_create().is_empty(),
            pull_latest_image,
        );
        let mut params = InstanceParams {
            title,
            title_typed,
            titled_by_prompt: false,
            path,
            group,
            tool,
            worktree_enabled,
            worktree_branch,
            create_new_branch,
            base_branch: if create_new_branch {
                base_branch
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            },
            sandbox,
            sandbox_image,
            yolo_mode,
            extra_env,
            before_start_hook_env: before_start_hook_env
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
            extra_args,
            command_override,
            extra_repo_paths,
            workspace,
            repo_base_branches: if create_new_branch {
                repo_base_branches
            } else {
                // The base only matters when aoe creates the branch, the same
                // gate `base_branch` above uses.
                Vec::new()
            },
            scratch,
            fork_seed,
            generated_name: cli.as_ref().is_some_and(|options| options.generated_name),
            no_submodules: cli.as_ref().is_some_and(|options| options.no_submodules),
            tie_workdir_to_name: cli.is_some(),
            worktree_path_id: cli.as_ref().and_then(|options| options.worktree_path_id.clone()),
            session_id,
        };

        let namespace = runtime.block_on(worker_state.profile_namespace.read());
        let identity = crate::session::acquire_session_identity_lock()?;
        let (existing_titles, existing_branches): (Vec<String>, Vec<String>) = {
            let rows = worker_state.instances.blocking_read();
            if let Some(import_id) = import_acp_session_id.as_deref().filter(|id| !id.trim().is_empty()) {
                anyhow::ensure!(
                    !rows.iter().any(|row| {
                        row.acp_session_id.as_deref() == Some(import_id)
                            || row.agent_session_id.as_deref() == Some(import_id)
                    }),
                    "import source is already owned by an AoE session"
                );
            }
            (rows.iter().map(|row| row.title.clone()).collect(),
             rows.iter().filter_map(|row| row.worktree_info.as_ref().map(|worktree| worktree.branch.clone())).collect())
        };
        let title_refs: Vec<&str> = existing_titles.iter().map(String::as_str).collect();
        let branch_refs: Vec<&str> = existing_branches.iter().map(String::as_str).collect();
        // An untitled session is named after its first message, and its worktree branch after that.
        if let Some(title) = pending_initial_turn
            .as_ref()
            .and_then(|turn| builder::untitled_prompt_title(&params, crate::session::initial_prompt_title_text(&turn.text), &title_refs))
        {
            params.title = title;
            params.titled_by_prompt = true;
        }
        let mut plan = builder::plan_instance(
            params,
            sandbox_readiness,
            &title_refs,
            &branch_refs,
            &profile,
        )?;
        let instance = &mut plan.result.instance;
        let inherited_workspace = match fork_workspace {
            Some(workspace)
                if crate::session::path_identity::canonicalize_or_raw(&instance.project_path)
                    == crate::session::path_identity::canonicalize_or_raw(&workspace.workspace_dir) =>
            {
                instance.workspace_info = Some(workspace);
                true
            }
            _ => false,
        };
        instance.source_profile = profile.clone();
        // HTTP's `parent_session_id`, checked by the handler; a CLI create names its parent below.
        instance.parent_session_id = parent_session_id;
        instance.mcp_access = mcp_access.unwrap_or_default();
        if let Some(parent) = cli.as_ref().and_then(|options| options.parent.as_deref()) {
            let rows = worker_state.instances.blocking_read();
            let parent = super::api::sessions::resolve_cli_parent(
                &rows,
                &profile,
                parent,
                Some(instance.sandbox_info.is_some()),
            )?;
            instance.parent_session_id = Some(parent.id.clone());
            instance.group_path = parent.group_path.clone();
        }
        instance.file_watch = Some(worker_state.file_watch.clone());
        native.set_status_id(instance.id.clone());
        instance.created_by_plugin = created_by_plugin;
        instance.plugin_create_idempotency = plugin_create_idempotency;
        instance.suggestion = suggestion;
        instance.mcp_toggles = mcp_toggles;
        instance.pending_initial_turn =
            pending_initial_turn.map(|turn| crate::session::PendingInitialTurn {
                text: turn.text,
                attachments: Vec::new(),
                synthesized: false,
                error: None,
                error_code: None,
                id: crate::session::PendingInitialTurn::fresh_id(),
                origin: turn.origin,
                origin_session: turn.origin_session,
            });
        instance.acp_mode_id = acp_mode_id;
        instance.callback_url = callback_url;
        instance.idempotency_key = idempotency_key;
        instance.created_without_setup = created_without_setup;

        // Apply per-session sandbox overrides from the request body.
        if let Some(ref mut sandbox) = instance.sandbox_info {
            if custom_instruction.is_some() {
                sandbox.custom_instruction = custom_instruction;
            }
        }
        instance.view = view;
        // Imports resume the existing structured conversation.
        if let Some(import_id) = import_acp_session_id.filter(|id| !id.trim().is_empty()) {
            if matches!(instance.tool.as_str(), "claude" | "claude-code") {
                let binding = import_binding.context("Claude import needs its confirmed source store")?;
                let execution = binding.execution.as_ref().context("Claude import source is unqualified")?;
                anyhow::ensure!(
                    binding.session_id == import_id
                        && binding.provenance == crate::session::ConversationProvenance::Imported
                        && execution.agent == "claude"
                        && execution.filesystem == "host"
                        && execution.cwd_filesystem == "host"
                        && execution.cwd == crate::session::capture::canonicalize_or_raw(&instance.project_path)
                        && execution.stores.len() == 1
                        && execution.stores[0].is_absolute()
                        && agent_name.as_deref().is_none_or(|agent| matches!(agent, "claude" | "claude-code")),
                    "Claude import source identity does not match this launch"
                );
                instance.set_agent_conversation(Some(import_id.clone()), Some(binding), None);
            }
            instance.view = crate::session::View::Structured;
            instance.acp_session_id = Some(import_id);
            instance.import_pending = Some(true);
        }
        instance.agent_name = agent_name;
        // Refused before the row so a Client that opens the Session mid-create never sees it;
        // a CLI create meets the same check at launch.
        if cli.is_none() {
            instance.require_host_hook_approval()?;
        }
        let lock = runtime.block_on(worker_state.instance_lock(&instance.id));
        let store: &dyn SessionStore = &native;
        let creation_guard = worker_state.session_service.register_creation(
            &instance.id,
            &instance.title,
            &instance.source_profile,
            instance.idempotency_key.as_deref(),
        )?;
        // One hook event feeds both progress channels: the live registry the
        // web wizard polls by `idempotency_key`, and the session service's
        // published creation progress.
        let creation_progress = |event: crate::session::config::repo_config::HookProgress| {
            if let Some(progress) = progress.as_deref() {
                progress.record(event.clone());
            }
            creation_guard.hook_event(event)
        };
        let generation = {
            let _submission = runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
            let _guard = lock.blocking_lock();
            native.check_available()?;
            let _title = crate::session::acquire_session_title_lock(&instance.id)?;
            let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&instance.id)?;
            let generation = instance.try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch, Instance::LIFECYCLE_RESERVATION_TTL, crate::time::Timestamp::now(),
            )?;
            instance.status = Status::Creating;
            store.update(|rows, groups| {
                anyhow::ensure!(!rows.iter().any(|row| row.id == instance.id), "created session already exists");
                if cli.is_some() && crate::session::is_duplicate_session(rows.iter(), &instance.title, &instance.project_path, None) {
                    return Err(CliDuplicateSession(crate::session::duplicate_session_error(&instance.title)).into());
                }
                rows.push(instance.clone());
                *groups = crate::session::GroupTree::new_with_groups(std::slice::from_ref(instance), groups).get_all_groups();
                Ok(())
            })?;
            if let Some(progress) = progress.as_deref() {
                progress.set_session_id(&instance.id);
            }
            generation
        };
        drop(identity);
        drop(namespace);

        creation_guard.phase(CreationPhase::Provisioning);
        let (build_result, provision_error) = match plan.provision() {
            Ok(result) => (result, None),
            Err(failure) => {
                let failure = *failure;
                (failure.result, Some(failure.error))
            }
        };
        let mut instance = build_result.instance;
        let mut build_warnings = build_result.warnings;
        let created_worktree = build_result.created_worktree;
        let created_workspace_worktrees = build_result.created_workspace_worktrees;
        let mut validation_error = None;
        let agent_effort = if provision_error.is_none() {
            let (agent_key, mut resolved_config) = spawn_defaults_agent(&instance);
            if instance.is_structured()
                && agent_model.as_deref().is_none_or(|model| model.trim().is_empty())
            {
                // The launch claims the session's provider pick in the sandbox env.
                let sandbox = instance.sandbox_info.as_ref().map(|sandbox| {
                    crate::session::SandboxInfo {
                        provider: instance.agent_provider.clone(),
                        ..sandbox.clone()
                    }
                });
                pin_bundled_gateway_model(
                    &agent_key,
                    &instance.source_profile,
                    &mut resolved_config,
                    sandbox.as_ref(),
                );
            }
            let acp_registry = crate::acp::AgentRegistry::with_defaults();
            let defaults = resolved_config.acp.acp_defaults_for(&agent_key);
            // Preserve the explicit request model separately (trimmed to match the
            // resolver's normalization) so a terminal fallback below can keep it while
            // dropping any ACP-derived default; agent_model is ACP-only.
            let explicit_model = agent_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            // A profile pin wins, else the explicit request, else the per-agent default;
            // effort is keyed on the resolved model.
            let explicit_effort = agent_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let (resolved_model, mut agent_effort) =
                crate::session::config::resolve_spawn_model_effort(
                    defaults,
                    explicit_model.clone(),
                    agent_effort,
                );
            instance.agent_model = resolved_model;
            instance.acp_effort = explicit_effort;
            if cli.is_some() && instance.is_structured() {
                use crate::session::builder::structured::{
                    preparation_hooks_apply, validate_structured_choice, StructuredChoice,
                    StructuredChoiceError,
                };
                let choice = StructuredChoice {
                    tool: &instance.tool,
                    agent_name: instance.agent_name.as_deref(),
                    command_override: &instance.command,
                    sandboxed: instance.is_sandboxed(),
                    project_path: Some(std::path::Path::new(&instance.project_path)),
                    preparation_hooks: &|| preparation_hooks_apply(
                        &config.hooks,
                        std::path::Path::new(&original_path),
                        scratch,
                        trust_hooks,
                        skip_on_create,
                    ),
                };
                if let Err(error) = validate_structured_choice(&choice, &resolved_config) {
                    if matches!(error, StructuredChoiceError::NotCapable(_))
                        || instance.agent_name.is_some()
                        || instance.acp_effort.is_some()
                    {
                        validation_error = Some(anyhow::Error::new(error));
                    } else {
                        build_warnings.push(format!("{error}; using terminal view"));
                        instance.view = crate::session::View::Terminal;
                    }
                }
            }
            // Don't trust the client's capability decision.
            if instance.is_structured() {
                let resolved = instance
                    .agent_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(instance.tool.as_str());
                let resolved_session = &resolved_config.session;
                // Check the resolved agent key AND the raw tool, the same pair `aoe add`'s
                // precondition uses.
                let acp_capable_key = |key: &str| {
                    acp_registry.get(key).is_some()
                        || resolved_session
                            .agent_acp_cmd
                            .get(key)
                            .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(key, cmd).is_ok())
                        // A custom agent that inherits a registry-backed base (e.g.
                        || crate::acp::inherited_acp_base(key, &resolved_session.agent_detect_as)
                            .is_some()
                };
                let capable = acp_capable_key(resolved) || acp_capable_key(&instance.tool);
                if capable {
                    instance.view = crate::session::View::Structured;
                } else {
                    instance.view = crate::session::View::Terminal;
                    // A non-ACP tool cannot run the structured session/fork handshake.
                    instance.fork_pending = None;
                    instance.import_pending = None;
                }
            }

            // An always-Yolo agent skips permission prompts whatever the client asked, so record
            // that for the agent this session actually runs.
            let runs = if instance.is_structured() {
                agent_key.as_str()
            } else {
                instance.tool.as_str()
            };
            instance.yolo_mode |= crate::acp::runs_always_yolo(
                runs,
                instance.view,
                &resolved_config.session.agent_acp_cmd,
                &resolved_config.session.agent_detect_as,
            );

            if !instance.is_structured() {
                agent_effort = None;
                // Terminal sessions keep only an explicitly requested model,
                // never an ACP-derived default (agent_model is ACP-only).
                instance.agent_model = explicit_model;
                // acp_effort is ACP-only too: nothing applies it in tmux mode.
                instance.acp_effort = None;
                instance.acp_model_config.clear();
            }

            agent_effort
        } else {
            None
        };

        let provisioning_failed = provision_error.is_some();
        let rollback = |native: super::session_store::NativeSessionStore, instance: Instance, provisioning_failed: bool| { use crate::session::deletion::{DeletionDisposition, DeletionRequest, PurgeTransaction};
        let storage_profile = native.storage().profile().to_owned();
        let _namespace = runtime.block_on(worker_state.profile_namespace.read());
        let _submission = runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
        let _guard = lock.blocking_lock();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            delete_worktree: created_worktree.as_ref().is_some_and(|worktree| worktree.checkout_created)
                || created_workspace_worktrees.iter().any(|worktree| worktree.checkout_created)
                || (!inherited_workspace
                    && instance.workspace_info.as_ref().is_some_and(|workspace| workspace.cleanup_on_delete)),
            delete_branch: created_worktree.as_ref().is_some_and(|worktree| worktree.owned_branch.is_some())
                || created_workspace_worktrees.iter().any(|worktree| worktree.owned_branch.is_some()),
            delete_sandbox: instance.sandbox_info.as_ref().is_some_and(|sandbox| sandbox.enabled),
            force_delete: true,
            detach_hooks: true,
            keep_scratch: provisioning_failed,
            instance: {
                let mut instance = instance;
                instance.source_profile = storage_profile.clone();
                instance
            },
        };
        let rollback = PurgeTransaction::reserve_failed_creation(native, request, generation)
            .map(|reservation| match reservation {
                Ok(transaction) => transaction.complete_creation_rollback(
                    created_worktree.iter().chain(&created_workspace_worktrees),
                ),
                Err(result) => *result,
            });
        match rollback {
            Ok(result) => {
                if matches!(result.disposition, DeletionDisposition::Removed | DeletionDisposition::AlreadyGone) {
                    if let Err(error) = crate::server::api::sessions::release_removed_session_locks_blocking(
                        worker_state.clone(), &result.session_id, &storage_profile,
                    ) {
                        tracing::warn!(target: "session.create", %error, "Creation rollback lock cleanup refused");
                    }
                }
                if !result.success {
                    tracing::warn!(target: "session.create", errors = ?result.errors, "Creation rollback incomplete");
                }
            }
            Err(rollback_error) => tracing::warn!(target: "session.create", %rollback_error, "Creation rollback could not acquire ownership"),
        }};
        let publication = {
            let _namespace = runtime.block_on(worker_state.profile_namespace.read());
            let _submission = runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
            let _guard = lock.blocking_lock();
            store.update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == instance.id)
                    .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                anyhow::ensure!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                    && row.project_path == instance.project_path,
                    crate::session::LifecycleReservationError::Superseded);
                match (&mut row.worktree_info, &instance.worktree_info) {
                    (Some(stored), Some(built)) => {
                        anyhow::ensure!(stored.branch == built.branch && stored.main_repo_path == built.main_repo_path,
                            crate::session::LifecycleReservationError::Superseded);
                        stored.managed_by_aoe = built.managed_by_aoe;
                    }
                    (None, None) => {}
                    _ => return Err(crate::session::LifecycleReservationError::Superseded.into()),
                }
                match (&mut row.workspace_info, &instance.workspace_info) {
                    (Some(stored), Some(built)) => {
                        anyhow::ensure!(stored.workspace_dir == built.workspace_dir && stored.repos.len() == built.repos.len(),
                            crate::session::LifecycleReservationError::Superseded);
                        for (stored_repo, built_repo) in stored.repos.iter_mut().zip(&built.repos) {
                            anyhow::ensure!(stored_repo.worktree_path == built_repo.worktree_path
                                && stored_repo.main_repo_path == built_repo.main_repo_path && stored_repo.branch == built_repo.branch,
                                crate::session::LifecycleReservationError::Superseded);
                            stored_repo.managed_by_aoe = built_repo.managed_by_aoe;
                            stored_repo.branch_preexisting = built_repo.branch_preexisting;
                        }
                        stored.cleanup_on_delete = built.cleanup_on_delete;
                    }
                    (None, None) => {}
                    _ => return Err(crate::session::LifecycleReservationError::Superseded.into()),
                }
                row.view = instance.view;
                row.yolo_mode = instance.yolo_mode;
                row.agent_model = instance.agent_model.clone();
                row.acp_effort = instance.acp_effort.clone();
                row.fork_pending = instance.fork_pending.clone();
                row.import_pending = instance.import_pending;
                instance = row.clone();
                Ok(())
            })
        };
        if let Err(error) = publication {
            rollback(native, instance, provisioning_failed);
            return Err(error);
        }
        let creation = match provision_error.or(validation_error) {
            Some(error) => Err(error),
            None => creation_guard
                .check()
                .map_err(anyhow::Error::from)
                .and_then(|()| {
                    // A CLI Terminal create defers its launch, which asks then.
                    if cli.is_none() || instance.is_structured() {
                        instance.require_host_hook_approval()?;
                    }
                    Ok(())
                })
                .and_then(|()| {
                    creation_guard.phase(CreationPhase::CreateHooks);
                    if let Some(sandbox) = instance.sandbox_info.as_ref().filter(|_| pull_latest_image) {
                        pull_latest(&sandbox.image, progress.as_deref(), &creation_guard.cancellation())?;
                        // A cancel that lands as the pull exits must still stop the hooks.
                        creation_guard.check()?;
                    }
                    if instance.sandbox_info.is_some() {
                        if let Some(progress) = progress.as_deref() {
                            progress.set_stage(
                                crate::server::create_progress::CreateStage::StartingContainer,
                            );
                        }
                    }
                    crate::server::api::sessions::run_create_hooks(
                        &mut instance,
                        &hook_plan,
                        store,
                        &creation_guard.cancellation(),
                        Some(&creation_progress),
                    )
                    .map_err(|error| {
                        let hint = hook_plan
                            .hooks
                            .as_ref()
                            .and_then(|hooks| hooks.origin_hint("on_create"));
                        crate::server::api::sessions::CreateHookFailed::wrap(
                            error,
                            hint.as_deref(),
                            hook_plan.on_create_from_repo,
                        )
                    })
                })
                .and_then(|()| creation_guard.check().map_err(anyhow::Error::from)),
        };
        if let Err(error) = creation {
            rollback(native, instance, provisioning_failed);
            return Err(error);
        }

        if cli.is_some() && !instance.is_structured() {
            if let Err(error) = creation_guard.commit() {
                rollback(native, instance, false);
                return Err(error.into());
            }
            let _namespace = runtime.block_on(worker_state.profile_namespace.read());
            let _submission = runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
            let _guard = lock.blocking_lock();
            store.update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == instance.id)
                    .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                anyhow::ensure!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                    crate::session::LifecycleReservationError::Superseded);
                row.sandbox_info = instance.sandbox_info.clone();
                row.status = Status::Stopped;
                row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
                instance = row.clone();
                Ok(())
            }).context(CliCreationOutcomeUnknown)?;
            native.adopt_runtime_fields(&instance).context(CliCreationOutcomeUnknown)?;
            crate::tips::record_session_creations(1);
            return Ok((instance, build_warnings, agent_effort, native, creation_profile, None));
        }

        if let Some(progress) = progress.as_deref() {
            progress.set_stage(crate::server::create_progress::CreateStage::Starting);
        }

        let launch_reservation = {
            let namespace = runtime.block_on(worker_state.profile_namespace.read());
            let submission =
                runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
            let guard = lock.blocking_lock();
            let reservation = (|| -> anyhow::Result<_> {
                native.check_available()?;
                let title_lock = crate::session::acquire_session_title_lock(&instance.id)?;
                let lifecycle_lock =
                    native.storage().acquire_instance_lifecycle_lock(&instance.id)?;
                instance.prepare_reserved_launch_hooks(
                    store,
                    false,
                    false,
                    crate::session::LaunchReservation {
                        generation,
                        revival: None,
                        title_lock,
                        lifecycle_lock,
                    },
                )
            })();
            drop(guard);
            drop(submission);
            drop(namespace);
            reservation
        };
        let launch_reservation = match launch_reservation {
            Ok(reservation) => reservation,
            Err(error) => {
                rollback(native, instance, false);
                return Err(error);
            }
        };

        creation_guard.phase(CreationPhase::LaunchHooks);
        // With no on_create, this is where a missing image is pulled, under the create's cancel.
        let cancel = creation_guard.cancellation();
        let hooks = instance.run_pre_launch_hooks(false, store, Some(&creation_progress), Some(generation), &cancel);
        if let Err(error) = hooks {
            rollback(native, instance, false);
            return Err(crate::server::session_service::CreationCancelled::or_error(&cancel, error));
        }
        if let Err(error) = creation_guard.commit() {
            rollback(native, instance, false);
            return Err(error.into());
        }

        let namespace = runtime.block_on(worker_state.profile_namespace.read());
        let submission = runtime.block_on(worker_state.session_service.prompt_submission(&instance.id));
        let guard = lock.blocking_lock();
        let mut acp_reservation = None;
        let post_hooks: anyhow::Result<()> = (|| {
            if instance.is_structured() {
                let _ownership = instance.reacquire_launch_locks_after_hooks(store, generation, Ok(()))?;
                let kind = crate::acp::supervisor::ResumeKind::spawn(instance.acp_session_id.is_some());
                acp_reservation = match runtime.block_on(worker_state.acp_supervisor.begin_resume(&instance.id, kind, crate::process::worker_registry::ResumeAuthority::Explicit)) {
                    Ok(crate::acp::supervisor::ResumeReservationOutcome::Reserved(lease)) => Some(lease),
                    Err(crate::acp::supervisor::SupervisorError::CapacityFull { .. }) => None,
                    Ok(crate::acp::supervisor::ResumeReservationOutcome::AlreadyPresent) => {
                        anyhow::bail!("creation worker already claimed before finalization")
                    }
                    Err(error) => return Err(error.into()),
                };
                store.update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == instance.id)
                        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                        crate::session::LifecycleReservationError::Superseded);
                    row.sandbox_info = instance.sandbox_info.clone();
                    row.status = Status::Starting;
                    row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
                    Ok(())
                })?;
                instance.status = Status::Starting;
                instance.lifecycle_reservation = None;
                native.adopt_runtime_fields(&instance)?;
            } else {
                let outcome = instance.finish_reserved_launch(
                    store,
                    size.map(|size| (size.cols.get(), size.rows.get())),
                    crate::session::ResumeLaunchOptions {
                        resume_policy: crate::session::ResumeAttemptPolicy::HonorAutoResumeSetting,
                        restart: false,
                        discard_sandbox_container: false,
                        conversation_carry: None,
                    },
                    launch_reservation,
                    Ok(()),
                );
                let _title = crate::session::acquire_session_title_lock(&instance.id)?;
                let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&instance.id)?;
                let adoption = native
                    .adopt_runtime_fields(&instance)
                    .and_then(|()| native.refresh_pane_observations(&instance));
                if let Err(error) = outcome {
                    if let Err(adoption_error) = adoption {
                        tracing::warn!(target: "session.store", session = %instance.id,
                            error = %adoption_error,
                            "canonical adoption also failed after refused launch finalization");
                    }
                    return Err(error);
                }
                adoption?;
            }
            Ok(())
        })();
        // Rollback takes these guards again.
        drop(guard);
        drop(submission);
        drop(namespace);
        if let Err(error) = post_hooks {
            if let Some(pending) = error.downcast_ref::<crate::session::LaunchFinalizationPending>() {
                native.defer_lifecycle_release(
                    instance.id.clone(),
                    crate::session::LifecycleRelease::IndeterminateLaunch(pending.clone()),
                    pending.generation,
                    None,
                );
                return Err(error);
            }
            // Archiving during hooks preserves the row but refuses ACP admission.
            if !error.is::<crate::session::StartBlocked>() {
                rollback(native, instance, false);
                return Err(error);
            }
        }

        crate::tips::record_session_creations(1);
        Ok::<_, anyhow::Error>((
            instance,
            build_warnings,
            agent_effort,
            native,
            creation_profile,
            acp_reservation,
        ))
    })
    .await;

    match result {
        Ok(Ok((instance, warnings, agent_effort, native, creation_profile, acp_reservation))) => {
            tracing::info!(
                target: "session.create",
                session = %instance.id,
                title = %instance.title,
                tool = %instance.tool,
                view = if instance.is_structured() { "structured" } else { "terminal" },
                project_path = %instance.project_path,
                branch = ?instance.worktree_info.as_ref().map(|w| &w.branch),
                "session created"
            );
            let native = Arc::new(native);
            let acp_spawn_target = if instance.is_structured() && acp_reservation.is_some() {
                Some((
                    instance.id.clone(),
                    instance.tool.clone(),
                    instance.agent_name.clone(),
                    instance.agent_model.clone(),
                    agent_effort,
                    instance.acp_effort.is_some(),
                    instance.project_path.clone(),
                    instance.repo_config_path().to_path_buf(),
                    instance.acp_session_id.clone(),
                    instance.source_profile.clone(),
                    instance.yolo_mode,
                    instance.acp_mode_id.clone(),
                    instance.command.clone(),
                    instance.import_pending == Some(true),
                    instance.fork_pending.clone(),
                    instance.workspace_info.clone(),
                ))
            } else {
                None
            };
            let response_instance = instance.clone();

            // Count the create for the opt-in telemetry trend counter.
            crate::telemetry::consent::bump(&service.telemetry_session_creates);

            if let Some((
                id,
                tool,
                agent_override,
                model,
                effort,
                effort_explicit,
                project_path,
                config_path,
                stored_acp_session_id,
                source_profile,
                yolo_mode,
                acp_mode_id,
                command,
                seed_history_replay,
                fork_from,
                workspace_info,
            )) = acp_spawn_target
            {
                let reservation = acp_reservation.expect("spawn target owns its ACP lease");
                let agent = service
                    .acp_supervisor
                    .pick_agent_for_tool(
                        &tool,
                        agent_override.as_deref(),
                        &source_profile,
                        &config_path,
                    )
                    .await;
                let command_override =
                    crate::acp::supervisor::command_override_for_spawn(&tool, &command);
                let cwd = std::path::PathBuf::from(project_path);
                let supervisor = service.acp_supervisor.clone();
                let service_for_check = service.clone();
                let (has_pending_initial_turn, origin) = {
                    let instances = service.instances.read().await;
                    let row = instances.iter().find(|i| i.id == id);
                    (
                        row.is_some_and(|i| i.pending_initial_turn.is_some()),
                        if row.is_some_and(|i| i.created_by_plugin.is_some()) {
                            crate::server::sandbox_login::LaunchOrigin::Unattended
                        } else {
                            crate::server::sandbox_login::LaunchOrigin::Interactive
                        },
                    )
                };
                let launch_native = native.clone();
                let admission_row = response_instance.clone();
                let sandbox_info = response_instance.sandbox_info.clone();
                let generation = response_instance.lifecycle_generation;
                let spawn_state = state.clone();
                let claude_store_pin = response_instance.selected_claude_store_pin();
                service.work.spawn("acp.create_spawn", async move {
                    let Some((namespace, submission, guard)) = acquire_spawn_guards(
                        &service_for_check,
                        &spawn_state.profile_namespace,
                        &id,
                        reservation.lease().cancellation(),
                    )
                    .await
                    else {
                        return;
                    };
                    let check_id = id.clone();
                    let check_config_path = config_path.clone();
                    let checked = tokio::task::spawn_blocking(move || {
                        use crate::session::SessionStore;
                        let validation = (|| -> anyhow::Result<()> {
                            let _title = crate::session::acquire_session_title_lock(&check_id)?;
                            let _lifecycle = native
                                .storage()
                                .acquire_instance_lifecycle_lock(&check_id)?;
                            (native.as_ref() as &dyn SessionStore)
                                .launch_configuration(&check_config_path)?;
                            let rows = native.load()?;
                            let row = rows
                                .iter()
                                .find(|row| row.id == check_id)
                                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                            // A peer archived or trashed the row while the
                            // `before_session` hook ran: the session may no
                            // longer launch (#4116).
                            row.ensure_startable()?;
                            // The creation dropped its launch reservation when
                            // its registration window closed, so the generation
                            // it published is the ownership proof here. Every
                            // peer transition mints a newer one, and a row
                            // removed outright was already caught above.
                            anyhow::ensure!(
                                row.lifecycle_generation == generation,
                                crate::session::LifecycleReservationError::Superseded
                            );
                            Ok(())
                        })();
                        (native, cwd, validation)
                    })
                    .await;
                    drop(guard);
                    drop(submission);
                    drop(namespace);
                    let (native, cwd, validation) = match checked {
                        Ok(checked) => checked,
                        Err(error) => {
                            supervisor.publish_startup_error(
                                &id,
                                format!("creation admission failed: {error}"),
                            );
                            return;
                        }
                    };
                    // The sandbox login admission of this launch, with the guards released: a
                    // `before_start` hook it has to resolve may call `aoe` on this session.
                    let validation = match validation {
                        Ok(()) => admit_created_sandbox(native.clone(), admission_row).await,
                        refused => refused,
                    };
                    let source_profile_for_spawn = Some(source_profile);
                    let spawned = match validation {
                        Err(error) => Err(error),
                        Ok(()) => supervisor
                            .spawn_inner(
                                crate::acp::supervisor::SpawnRequest {
                                    launch_admission: Some(
                                        crate::acp::supervisor::LaunchAdmission {
                                            store: launch_native,
                                            generation,
                                            namespace: Some(spawn_state.profile_namespace.clone()),
                                        },
                                    ),
                                    expected_lifecycle_generation: generation,
                                    session_id: id.clone(),
                                    agent: agent.clone(),
                                    tool,
                                    cwd,
                                    config_path,
                                    additional_dirs: vec![],
                                    provider_env: vec![],
                                    provider: None,
                                    model,
                                    effort,
                                    effort_explicit,
                                    model_config: Default::default(),
                                    stored_acp_session_id,
                                    fork_from,
                                    sandbox_continuation:
                                        crate::acp::supervisor::SandboxContinuation::Persisted,
                                    sandbox_info,
                                    workspace_info,
                                    source_profile: source_profile_for_spawn,
                                    yolo_mode,
                                    acp_mode_id,
                                    agent_command_override: command_override,
                                    seed_history_replay,
                                    claude_store_pin,
                                    proxy: None,
                                    prior_conversation: false,
                                },
                                reservation,
                            )
                            .await
                            .map_err(|error| {
                                anyhow::anyhow!(crate::server::api::structured_spawn_error_message(
                                    &error, &agent
                                ))
                            }),
                    };
                    if let Err(error) = &spawned {
                        report_failed_auto_spawn(&service_for_check, &id, origin, error);
                    }
                    let settled =
                        finish_structured_launch(&spawn_state, native, &id, generation, spawned)
                            .await;
                    drop(creation_profile);
                    match settled {
                        Ok(()) if has_pending_initial_turn => {
                            service_for_check.drain_pending_initial_turn(&id).await;
                        }
                        Ok(()) => {}
                        Err(error) => tracing::warn!(target: "acp.supervisor", session = %id,
                            "created session completion failed: {error}"),
                    }
                });
            } else if !response_instance.is_structured()
                && response_instance.pending_initial_turn.is_some()
            {
                let id = response_instance.id.clone();
                let service_for_drain = service.clone();
                service.work.spawn("tmux.initial_turn", async move {
                    service_for_drain.drain_terminal_initial_turn(&id).await;
                });
            }

            Ok(SpawnOutcome {
                instance: response_instance,
                warnings,
            })
        }
        Ok(Err(e)) => Err(e),
        Err(e) => Err(anyhow::Error::new(SessionBuildPanicked(e.to_string()))),
    }
}

/// Reports an auto-spawn after a create that did not start: the startup error every client
/// shows, and for a launch refused for the sandbox login the hold that releases it when the
/// login appears (a push notice only for an unattended origin).
fn report_failed_auto_spawn(
    service: &SessionService,
    id: &str,
    origin: crate::server::sandbox_login::LaunchOrigin,
    error: &anyhow::Error,
) {
    if let Some(blocked) = error.downcast_ref::<crate::session::SandboxLoginRequired>() {
        tracing::warn!(target: "acp.supervisor", session = %id,
            "auto-spawn after create held: {blocked}");
        service.sandbox_login.hold(id, origin, blocked);
        service.acp_supervisor.publish_login_required(id, blocked);
        return;
    }
    tracing::warn!(target: "acp.supervisor", session = %id,
        "auto-spawn after create failed: {error}");
    service.acp_supervisor.publish_startup_error_with_cause(
        id,
        error.to_string(),
        crate::session::SandboxLoginUnsupported::cause_of(error),
    );
}

/// The sandbox login admission of the auto-spawn after a create, on the row the create
/// published. It holds no lock, so a `before_start` hook it resolves may call back.
async fn admit_created_sandbox(
    native: Arc<crate::server::session_store::NativeSessionStore>,
    row: crate::session::Instance,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut row = row;
        if !row.is_sandboxed() {
            return Ok(());
        }
        row.ensure_sandbox_launchable(&*native)
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Takes the namespace, submission and instance guards, or `None` once a stop
/// cancels the lease. A purge holds them while it waits for this reservation
/// to drop, and a queued namespace writer makes the read wait behind it, so
/// waiting through a cancel deadlocks until the purge timeout.
async fn acquire_spawn_guards(
    service: &SessionService,
    namespace: &Arc<tokio::sync::RwLock<()>>,
    id: &str,
    cancelled: &tokio_util::sync::CancellationToken,
) -> Option<(
    tokio::sync::OwnedRwLockReadGuard<()>,
    tokio::sync::OwnedMutexGuard<()>,
    tokio::sync::OwnedMutexGuard<()>,
)> {
    let acquire = async {
        let namespace = namespace.clone().read_owned().await;
        let submission = service.prompt_submission(id).await;
        let instance = service.instance_lock(id).await.lock_owned().await;
        (namespace, submission, instance)
    };
    tokio::select! {
        guards = acquire => Some(guards),
        () = cancelled.cancelled() => None,
    }
}

pub(crate) async fn finish_structured_launch(
    state: &Arc<super::AppState>,
    native: Arc<super::session_store::NativeSessionStore>,
    id: &str,
    generation: u64,
    outcome: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let namespace = state.profile_namespace.read().await;
    let submission = state.session_service.prompt_submission(id).await;
    let lock = state.instance_lock(id).await;
    let guard = lock.lock().await;
    let mut instance = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    let result = tokio::task::spawn_blocking(move || {
        let ownership = instance.reacquire_created_launch_locks_after_handshake(
            native.as_ref(),
            generation,
            outcome,
        );
        if ownership.is_err() {
            native.adopt_runtime_fields(&instance)?;
            return ownership.map(|_| ());
        }
        let result = instance.commit_created_launch(
            native.as_ref(),
            generation,
            crate::session::Status::Idle,
        );
        native.adopt_runtime_fields(&instance)?;
        result
    })
    .await
    .map_err(|error| anyhow::anyhow!("structured launch completion failed: {error}"))?;
    drop(guard);
    drop(submission);
    drop(namespace);
    state.runtime.publish(state).await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launch_gateway_model_reads_the_configured_environment_too() {
        use crate::acp::quickstart::{BUNDLED_AGENT, OTARI_MODEL_EXAMPLE};
        let keys = [
            "OTARI_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "ANTHROPIC_API_KEY",
        ];
        let sandbox = crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test".to_string(),
            container_name: "test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let entry = |key: &str| vec![format!("{key}=k")];
        // (Daemon env key, `environment`, `sandbox.environment`, sandboxed, model)
        for (daemon, environment, sandbox_environment, sandboxed, model) in [
            (None, entry("ANTHROPIC_API_KEY"), Vec::new(), false, None),
            (
                Some("OTARI_API_KEY"),
                Vec::new(),
                Vec::new(),
                false,
                Some(OTARI_MODEL_EXAMPLE),
            ),
            (
                None,
                entry("OTARI_API_KEY"),
                Vec::new(),
                false,
                Some(OTARI_MODEL_EXAMPLE),
            ),
            (None, Vec::new(), entry("ANTHROPIC_API_KEY"), true, None),
            (
                None,
                entry("ANTHROPIC_API_KEY"),
                entry("OTARI_API_KEY"),
                true,
                Some(OTARI_MODEL_EXAMPLE),
            ),
        ] {
            let _guard = match daemon {
                Some(key) => crate::session::test_support::EnvGuard::unset(&keys).and_set(key, "k"),
                None => crate::session::test_support::EnvGuard::unset(&keys),
            };
            let mut config = crate::session::Config {
                environment,
                ..Default::default()
            };
            config.sandbox.environment = sandbox_environment;
            let case = format!(
                "{daemon:?} {:?} {:?}",
                config.environment, config.sandbox.environment
            );
            assert_eq!(
                launch_gateway_model_for(BUNDLED_AGENT, &config, sandboxed.then_some(&sandbox)),
                model,
                "{case}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn the_gateway_model_is_saved_for_the_profile_that_chose_it() {
        use crate::acp::quickstart::{BUNDLED_AGENT, OTARI_MODEL_EXAMPLE};
        use crate::session::config::profile_config::{load_profile_config, resolve_config};
        let _app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "ANTHROPIC_API_KEY",
        ])
        .and_set("OTARI_API_KEY", "k");
        let saved = |profile: &str| {
            load_profile_config(profile)
                .unwrap()
                .overrides
                .get("acp")
                .and_then(|acp| acp.pointer(&format!("/acp_defaults/{BUNDLED_AGENT}/model")))
                .cloned()
        };
        let model = |config: &crate::session::Config| {
            config
                .acp
                .acp_defaults_for(BUNDLED_AGENT)
                .and_then(|defaults| defaults.model.clone())
        };

        let mut config = resolve_config("otari").unwrap();
        pin_bundled_gateway_model(BUNDLED_AGENT, "otari", &mut config, None);
        assert_eq!(model(&config).as_deref(), Some(OTARI_MODEL_EXAMPLE));
        assert_eq!(saved("otari"), Some(OTARI_MODEL_EXAMPLE.into()));
        assert_eq!(
            model(&resolve_config("otari").unwrap()).as_deref(),
            Some(OTARI_MODEL_EXAMPLE)
        );
        // Another profile detects its own credentials instead of inheriting the choice.
        assert_eq!(model(&resolve_config("other").unwrap()), None);

        // The hook may supply the key, so its launch gets no guessed model, saved or not.
        let mut hooked = resolve_config("hooked").unwrap();
        hooked.host_hooks.before_session = vec!["print-keys".to_string()];
        pin_bundled_gateway_model(BUNDLED_AGENT, "hooked", &mut hooked, None);
        assert_eq!(model(&hooked), None);
        assert_eq!(saved("hooked"), None);
    }

    #[test]
    fn a_pull_cancelled_for_everyone_fails_the_create_but_its_own_cancel_stops_it() {
        use crate::containers::error::DockerError;
        let own = create_pull_error(DockerError::Cancelled("pull of img".into()));
        assert!(own
            .downcast_ref::<crate::server::session_service::CreationCancelled>()
            .is_some());

        let shared = create_pull_error(DockerError::PullCancelled("img".into()));
        let failed = shared
            .downcast_ref::<ImageUpdateFailed>()
            .expect("the create fails instead of reading as cancelled");
        assert_eq!(failed.image, "img");
        assert_eq!(failed.failure, UpdateFailure::Cancelled);
    }

    #[test]
    fn only_a_cli_terminal_create_with_nothing_to_run_or_pull_skips_a_running_runtime() {
        use crate::session::View::{Structured, Terminal};
        // (cli, view, on_create runs, pull, installed only)
        for case in [
            (true, Terminal, false, false, true),
            (true, Terminal, false, true, false),
            (true, Terminal, true, false, false),
            (true, Structured, false, false, false),
            (false, Terminal, false, false, false),
        ] {
            let (cli, view, on_create_runs, pull, installed_only) = case;
            assert_eq!(
                matches!(
                    sandbox_readiness(cli, view, on_create_runs, pull),
                    crate::session::builder::SandboxReadiness::InstalledOnly
                ),
                installed_only,
                "{case:?}"
            );
        }
    }

    #[tokio::test]
    async fn spawn_guard_wait_yields_to_lease_cancellation() {
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let service = &state.session_service;
        let namespace = &state.profile_namespace;
        let cancelled = tokio_util::sync::CancellationToken::new();
        assert!(acquire_spawn_guards(service, namespace, "s1", &cancelled)
            .await
            .is_some());

        // A purge holds a namespace read and the instance lock; a rename queues
        // a namespace writer, which blocks any further read.
        let purge_lease = namespace.clone().read_owned().await;
        let held = service.instance_lock("s1").await.lock_owned().await;
        let writer = tokio::spawn(namespace.clone().write_owned());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while namespace.try_read().is_ok() {
            assert!(std::time::Instant::now() < deadline, "writer never queued");
            tokio::task::yield_now().await;
        }

        cancelled.cancel();
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            acquire_spawn_guards(service, namespace, "s1", &cancelled),
        )
        .await
        .expect("a cancelled lease must not wait on the held guards");
        assert!(waited.is_none());
        drop((held, purge_lease));
        writer.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn pre_launch_hook_failure_rolls_back_resources_and_owner() {
        // Unapproved agent hooks refuse before the row exists, so a Client never sees its id;
        // a launch step that fails after it rolls the row back.
        for (approved, tool, extra_args) in [(false, "claude", ""), (true, "omp", "--api-key=x")] {
            let temp = tempfile::tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
            let app = crate::session::get_app_dir().unwrap();
            crate::session::purge_owners::initialize(&app).unwrap();
            crate::tmux::tool_retirement::initialize(&app).unwrap();
            let profile = "hook-rollback";
            crate::session::config::profile_config::save_profile_config(
                profile,
                &Default::default(),
            )
            .unwrap();
            std::fs::write(
                app.join("config.toml"),
                "[hooks]\non_launch = [\"false\"]\n",
            )
            .unwrap();
            crate::session::Storage::new_unwatched(profile)
                .unwrap()
                .update(|instances, _| {
                    *instances = Vec::new();
                    Ok(())
                })
                .unwrap();
            crate::session::config::update_app_state(|app| {
                app.has_acknowledged_agent_hooks = approved
            })
            .unwrap();
            let progress = Arc::new(crate::server::create_progress::CreateProgress::default());
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let spec = StructuredSessionSpec {
                title: Some("hook rollback".into()),
                title_typed: false,
                size: None,
                path: "/unused".into(),
                group: String::new(),
                tool: tool.into(),
                worktree_enabled: false,
                worktree_branch: None,
                create_new_branch: false,
                base_branch: None,
                sandbox: false,
                sandbox_image: None,
                pull_latest_image: false,
                yolo_mode: false,
                extra_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                extra_args: extra_args.into(),
                command_override: String::new(),
                extra_repo_paths: Vec::new(),
                workspace: false,
                repo_base_branches: Vec::new(),
                scratch: true,
                trust_hooks: None,
                trust_review: None,
                skip_on_create: false,
                custom_instruction: None,
                callback_url: None,
                idempotency_key: None,
                profile: profile.into(),
                created_by_plugin: None,
                plugin_create_idempotency: None,
                suggestion: None,
                pending_initial_turn: None,
                parent_session_id: None,
                acp_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: Some(tool.into()),
                agent_model: None,
                agent_effort: None,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_access: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                session_id: None,
                progress: Some(progress.clone()),
                cli: None,
            };
            let result = spawn_structured_session(&state.session_service, spec).await;
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{tool}: the create must abort"));
            assert_eq!(
                error.is::<crate::session::HostHookApprovalRequired>(),
                !approved,
                "{error:#}"
            );
            assert_eq!(progress.snapshot().session_id.is_some(), approved);
            let rows = crate::session::Storage::open_unwatched(profile)
                .unwrap()
                .load()
                .unwrap();
            assert!(rows.is_empty());
            if !approved {
                continue;
            }
            assert_eq!(std::fs::read_dir(app.join("scratch")).unwrap().count(), 0);
            let owners: serde_json::Value = serde_json::from_slice(
                &std::fs::read(app.join("pending-purge-owners.json")).unwrap(),
            )
            .unwrap();
            assert!(owners["owners"].as_array().unwrap().is_empty());
            assert_eq!(
                crate::session::config::AppStateConfig::load()
                    .unwrap()
                    .sessions_created,
                0
            );
        }
    }

    /// With no `on_create`, a sandbox create's pre-launch setup pulls a missing image under the
    /// create's cancel. Joined to another create's pull of that image, a create cancelled itself
    /// reads as cancelled, even when the pull is cancelled for everyone too, and the other pull
    /// goes on; a pull cancelled only for everyone fails the create.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_create_without_hooks_cancelled_during_its_setup_pull_reads_as_cancelled() {
        use crate::containers::error::DockerError;
        use crate::containers::image_pull::{self, PullKey};
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        const IMAGE: &str = "aoe-test/launch-setup-pull:1";
        async fn until(what: &str, done: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let app = crate::session::get_app_dir().unwrap();
        crate::session::purge_owners::initialize(&app).unwrap();
        crate::tmux::tool_retirement::initialize(&app).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
        })
        .unwrap();
        std::fs::create_dir(root.path().join(".claude")).unwrap();
        std::fs::write(root.path().join(".claude/settings.json"), "{}").unwrap();
        // The runtime is up, but the image and the container are missing, so setup pulls.
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for binary in ["docker", "podman", "container"] {
            let script = bin.join(binary);
            std::fs::write(
                &script,
                "#!/bin/sh\ncase \"$*\" in --version|info|'system status') exit 0;; \
                 *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;; esac\n\
                 exit 1\n",
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let profile = "default";
        crate::session::Storage::new_unwatched(profile)
            .unwrap()
            .update(|instances, _| {
                *instances = Vec::new();
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let key = PullKey {
            runtime: crate::containers::get_container_runtime().display_name(),
            image: IMAGE.to_string(),
        };
        let rows = || {
            crate::session::Storage::open_unwatched(profile)
                .unwrap()
                .load()
                .unwrap()
        };

        // (create cancelled, pull cancelled for everyone)
        for (own, shared) in [(true, true), (false, true), (true, false)] {
            let case = format!("own={own} shared={shared}");
            // It outlasts the test's own waits, so setup ending first shows the cancel ended it.
            let other = image_pull::join_with(key.clone(), |pull| {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !pull.kill.is_cancelled() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(DockerError::Cancelled(format!("pull of {IMAGE}")))
            });
            let title = format!("setup-pull-{own}-{shared}");
            let spec = StructuredSessionSpec {
                title: Some(title.clone()),
                title_typed: true,
                size: None,
                path: project.to_string_lossy().into_owned(),
                group: String::new(),
                tool: "claude".into(),
                worktree_enabled: false,
                worktree_branch: None,
                create_new_branch: false,
                base_branch: None,
                sandbox: true,
                sandbox_image: Some(IMAGE.into()),
                pull_latest_image: false,
                yolo_mode: false,
                extra_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                extra_args: String::new(),
                command_override: String::new(),
                extra_repo_paths: Vec::new(),
                workspace: false,
                repo_base_branches: Vec::new(),
                scratch: false,
                trust_hooks: None,
                trust_review: None,
                skip_on_create: false,
                custom_instruction: None,
                callback_url: None,
                idempotency_key: None,
                profile: profile.into(),
                created_by_plugin: None,
                plugin_create_idempotency: None,
                suggestion: None,
                session_id: None,
                pending_initial_turn: None,
                parent_session_id: None,
                mcp_access: None,
                acp_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: None,
                agent_model: None,
                agent_effort: None,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                progress: None,
                cli: None,
            };
            let create = tokio::spawn({
                let service = state.session_service.clone();
                async move { spawn_structured_session(&service, spec).await.map(|_| ()) }
            });
            until(
                &format!("{case}: setup never joined the shared pull"),
                || create.is_finished() || image_pull::waiters_for_test(&key) == 2,
            )
            .await;
            if create.is_finished() {
                panic!(
                    "{case}: the create ended before its pull: {:?}",
                    create.await
                );
            }
            if own {
                let id = rows()
                    .into_iter()
                    .find(|row| row.title == title)
                    .expect("the creation published its row before setup")
                    .id;
                assert!(state.session_service.cancel_creation(&id), "{case}");
            }
            if shared {
                tokio::task::spawn_blocking(|| {
                    crate::containers::get_container_runtime()
                        .cancel_pull(IMAGE, None, Duration::from_secs(5))
                        .unwrap()
                })
                .await
                .unwrap();
            } else {
                until(
                    &format!("{case}: the create's cancel didn't end its setup"),
                    || create.is_finished(),
                )
                .await;
                assert_eq!(
                    image_pull::waiters_for_test(&key),
                    1,
                    "{case}: the other create's pull goes on"
                );
            }
            let error = tokio::time::timeout(Duration::from_secs(30), create)
                .await
                .expect("a cancel ends the create")
                .unwrap()
                .expect_err("a cancelled pull fails the create");
            let case = format!("{case}: {error:#}");
            assert_eq!(
                error.is::<crate::server::session_service::CreationCancelled>(),
                own,
                "{case}"
            );
            if !own {
                assert!(
                    error.chain().any(|cause| matches!(
                        cause.downcast_ref::<DockerError>(),
                        Some(DockerError::PullCancelled(_))
                    )),
                    "{case}"
                );
            }
            drop(other);
            until("the stand-in pull never ended", || {
                image_pull::waiters_for_test(&key) == 0
            })
            .await;
        }
    }

    /// `aoe add --sandbox -w`: `on_create` needs the container while the creation holds its
    /// Launch reservation. Peers stay out until it settles, and a failure rolls back only itself.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandboxed_cli_create_runs_on_create_and_rolls_back_only_itself() {
        use crate::session::{LifecycleOperation, LifecycleReservationError, Storage};
        use std::os::unix::fs::PermissionsExt;
        /// Waits for `marker` with no deadline: the create ending first fails instead.
        async fn until_marked(
            marker: &std::path::Path,
            create: &tokio::task::JoinHandle<anyhow::Result<()>>,
            what: &str,
        ) {
            while !marker.exists() {
                assert!(!create.is_finished(), "{what}: the create ended first");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        // The fake runtime's answer to `pull`: None when the create asks for none.
        for (label, hook, skip, pull) in [
            ("no hook", None, false, None),
            ("hook", Some("echo created"), false, None),
            ("slow hook", Some("echo slow"), false, None),
            ("failing hook", Some("exit 7"), false, None),
            (
                "failing hook created without setup",
                Some("exit 7"),
                true,
                None,
            ),
            ("no hook created without setup", None, true, None),
            (
                "pull, then hook",
                Some("echo created"),
                false,
                Some("exit 0"),
            ),
            (
                "pull, created without setup",
                Some("echo created"),
                true,
                Some("exit 0"),
            ),
            ("pull without hooks", None, false, Some("exit 0")),
            (
                "failed pull",
                Some("echo created"),
                false,
                Some("echo 'write /var/lib/docker/tmp: no space left on device' >&2; exit 1"),
            ),
            ("cancelled pull", Some("echo created"), false, Some("block")),
            // Exits 0 inside the cancel's grace, so the pull itself reports success.
            (
                "pull finishes as it is cancelled",
                Some("echo created"),
                false,
                Some("finish"),
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let app = crate::session::get_app_dir().unwrap();
            crate::session::purge_owners::initialize(&app).unwrap();
            crate::tmux::tool_retirement::initialize(&app).unwrap();
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })
            .unwrap();
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.hooks.on_create = hook.iter().map(|hook| hook.to_string()).collect();
            })
            .unwrap();
            // Existing native config is what the store isolation copies on a real host.
            std::fs::create_dir(root.path().join(".claude")).unwrap();
            std::fs::write(root.path().join(".claude/settings.json"), "{}").unwrap();
            let bin = root.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let calls = root.path().join("calls");
            let started = root.path().join("hook-started");
            let release = root.path().join("hook-release");
            let pulling = root.path().join("pull-pid");
            let pull_gate = root.path().join("pull-gate");
            let pull_exited = root.path().join("pull-exited");
            let pull_answer = match pull {
                Some("finish") => {
                    nix::unistd::mkfifo(&pull_gate, nix::sys::stat::Mode::S_IRWXU).unwrap();
                    format!(
                        "echo $$ > '{}'; read _ < '{}'; : > '{}'; exit 0",
                        pulling.display(),
                        pull_gate.display(),
                        pull_exited.display()
                    )
                }
                Some("block") => format!(
                    "echo $$ > '{}'; i=0; until [ $i -ge 1200 ]; do sleep 0.05; i=$((i+1)); done; \
                     : > '{}'",
                    pulling.display(),
                    pull_exited.display()
                ),
                Some(answer) => answer.to_string(),
                None => "exit 0".to_string(),
            };
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncase \"$*\" in\n\
                 'image inspect'*) exit 0;;\n\
                 pull\\ *) {pull_answer};;\n\
                 *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;;\n\
                 run\\ *|create\\ *) echo fake-id;;\n\
                 exec*'echo slow'*) touch '{started}'; i=0; \
                 until [ -e '{release}' ] || [ $i -ge 1200 ]; do sleep 0.05; i=$((i+1)); done;;\n\
                 exec*'exit 7'*) exit 7;;\n\
                 esac\nexit 0\n",
                calls = calls.display(),
                started = started.display(),
                release = release.display(),
            );
            let runtime = crate::containers::get_container_runtime();
            let invalidated = || {
                crate::server::api::sandbox_image_status_generation_for_test(&runtime, "test-image")
            };
            let generation = invalidated();
            let progress = Arc::new(crate::server::create_progress::CreateProgress::default());
            for runtime in ["docker", "podman", "container"] {
                let path = bin.join(runtime);
                std::fs::write(&path, &script).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let _path = crate::session::test_support::path_prepended(&bin);
            let project = root.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let repo = git2::Repository::init(&project).unwrap();
            let signature = git2::Signature::now("t", "t@example.com").unwrap();
            let tree = repo
                .find_tree(repo.index().unwrap().write_tree().unwrap())
                .unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
                .unwrap();
            let profile = "default";
            let peers: Vec<Instance> = (0..4)
                .map(|index| {
                    let mut peer =
                        Instance::new(&format!("peer-{index}"), project.to_str().unwrap());
                    peer.source_profile = profile.into();
                    peer.sandbox_info = Some(crate::session::SandboxInfo {
                        provider: None,
                        enabled: true,
                        container_id: None,
                        image: "test-image".into(),
                        container_name: crate::containers::DockerContainer::from_session_id(
                            &peer.id,
                        )
                        .name,
                        extra_env: None,
                        custom_instruction: None,
                        before_start_env: Vec::new(),
                        before_start_hook_env: Vec::new(),
                        container_workdir: None,
                        workspace_root_identity: None,
                    });
                    peer
                })
                .collect();
            crate::server::test_support::seed_instances_on_disk_for_test(profile, peers.clone());
            let state = crate::server::test_support::build_test_app_state(peers.clone());
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let spec = StructuredSessionSpec {
                suggestion: None,
                title: Some("hooked".into()),
                title_typed: true,
                size: None,
                path: project.to_string_lossy().into_owned(),
                group: String::new(),
                tool: "claude".into(),
                worktree_enabled: true,
                worktree_branch: Some("feature".into()),
                create_new_branch: true,
                base_branch: None,
                sandbox: true,
                sandbox_image: Some("test-image".into()),
                pull_latest_image: pull.is_some(),
                yolo_mode: false,
                extra_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                extra_args: String::new(),
                command_override: String::new(),
                extra_repo_paths: Vec::new(),
                workspace: false,
                repo_base_branches: Vec::new(),
                scratch: false,
                trust_hooks: None,
                trust_review: None,
                skip_on_create: skip,
                custom_instruction: None,
                callback_url: None,
                idempotency_key: Some("create-key".into()),
                profile: profile.into(),
                created_by_plugin: None,
                plugin_create_idempotency: None,
                pending_initial_turn: None,
                parent_session_id: None,
                mcp_access: None,
                acp_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: None,
                agent_model: None,
                agent_effort: None,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                session_id: None,
                progress: Some(Arc::clone(&progress)),
                cli: Some(crate::daemon::CliCreationOptions {
                    parent: None,
                    projects: Vec::new(),
                    command: None,
                    fork_source: None,
                    generated_name: false,
                    no_submodules: false,
                    workspace: None,
                    no_sandbox: false,
                    worktree_path_id: None,
                }),
            };
            let create = tokio::spawn({
                let service = state.session_service.clone();
                async move { spawn_structured_session(&service, spec).await.map(|_| ()) }
            });
            if label == "slow hook" {
                until_marked(&started, &create, "the hook never started").await;
                let peer = Storage::open_unwatched(profile).unwrap().update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.title == "hooked")
                        .expect("the creation published its row before the hook")
                        .try_acquire_lifecycle_reservation(
                            LifecycleOperation::Capture,
                            Instance::LIFECYCLE_RESERVATION_TTL,
                            crate::time::Timestamp::now(),
                        )
                        .map_err(anyhow::Error::from)
                });
                assert_eq!(
                    peer.unwrap_err()
                        .downcast_ref::<LifecycleReservationError>(),
                    Some(&LifecycleReservationError::Busy(LifecycleOperation::Launch)),
                );
                let row = Storage::open_unwatched(profile).unwrap().load().unwrap();
                let row = row.iter().find(|row| row.title == "hooked").unwrap();
                assert_eq!(
                    progress.snapshot().session_id.as_deref(),
                    Some(row.id.as_str()),
                    "the progress names the session while its hook runs"
                );
                std::fs::write(&release, "").unwrap();
            }
            let mut pull_pid = None;
            if matches!(label, "cancelled pull" | "pull finishes as it is cancelled") {
                until_marked(&pulling, &create, "the pull never started").await;
                assert_eq!(
                    progress.stage(),
                    crate::server::create_progress::CreateStage::PullingImage
                );
                let id = Storage::open_unwatched(profile)
                    .unwrap()
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.title == "hooked")
                    .expect("the creation published its row before the pull")
                    .id;
                assert!(state.session_service.cancel_creation(&id));
                if pull == Some("finish") {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    // A blocking open would hang forever if the grace kill already took the reader.
                    use std::io::Write as _;
                    use std::os::unix::fs::OpenOptionsExt as _;
                    let mut gate = loop {
                        match std::fs::OpenOptions::new()
                            .write(true)
                            .custom_flags(libc::O_NONBLOCK)
                            .open(&pull_gate)
                        {
                            Ok(gate) => break gate,
                            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "the fake pull stopped reading before its gate opened"
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            }
                            Err(err) => panic!("opening the pull gate: {err}"),
                        }
                    };
                    gate.write_all(b"\n").unwrap();
                }
                pull_pid = Some(
                    std::fs::read_to_string(&pulling)
                        .unwrap()
                        .trim()
                        .to_string(),
                );
            }
            // Unbounded: every fake command ends on its own, and an ignored cancel lets the
            // blocking pull run out, which the cancelled case asserts against.
            let result = create.await.unwrap();
            let log = std::fs::read_to_string(&calls).unwrap_or_default();
            let rows = Storage::open_unwatched(profile).unwrap().load().unwrap();
            for peer in &peers {
                let row = rows.iter().find(|row| row.id == peer.id);
                assert!(
                    row.is_some_and(|row| !row.is_trashed()
                        && row.lifecycle_generation == peer.lifecycle_generation),
                    "{label}: {} changed: {row:?}",
                    peer.title
                );
                let container = crate::containers::DockerContainer::from_session_id(&peer.id).name;
                assert!(
                    !log.lines()
                        .any(|line| line.starts_with("rm ") && line.contains(&container)),
                    "{label}: removed {container}: {log}"
                );
            }
            let branch = repo.find_branch("feature", git2::BranchType::Local);
            let pulled_at = log.lines().position(|line| line == "pull test-image");
            let hooked_at = log.lines().position(|line| line.contains("bash -c echo"));
            assert_eq!(pulled_at.is_some(), pull.is_some(), "{label}: {log}");
            assert_eq!(
                invalidated() - generation,
                u64::from(matches!(pull, Some("exit 0" | "finish"))),
                "{label}: only a successful pull invalidates the image status"
            );
            if matches!(
                label,
                "failing hook"
                    | "failed pull"
                    | "cancelled pull"
                    | "pull finishes as it is cancelled"
            ) {
                let error = result.expect_err("the create failed");
                match label {
                    "failing hook" => {
                        assert!(format!("{error:#}").contains("on_create"), "{error:#}")
                    }
                    "failed pull" => {
                        let failed = error
                            .downcast_ref::<ImageUpdateFailed>()
                            .expect("typed pull failure");
                        // A classified reason, not the `Other` a dropped one would read as.
                        assert_eq!(
                            (
                                failed.image.as_str(),
                                failed.detail.as_str(),
                                failed.failure
                            ),
                            (
                                "test-image",
                                "write /var/lib/docker/tmp: no space left on device",
                                UpdateFailure::Pull(
                                    crate::containers::image_pull::PullFailureReason::DiskSpace
                                )
                            )
                        );
                    }
                    "pull finishes as it is cancelled" => {
                        assert!(
                            error.is::<crate::server::session_service::CreationCancelled>(),
                            "{error:#}"
                        );
                        assert!(
                            pull_exited.exists(),
                            "the pull was killed, so the post-pull window went untested"
                        );
                    }
                    _ => {
                        assert!(
                            error.is::<crate::server::session_service::CreationCancelled>(),
                            "{error:#}"
                        );
                        let alive = std::process::Command::new("kill")
                            .args(["-0", pull_pid.as_deref().unwrap()])
                            .stderr(std::process::Stdio::null())
                            .status()
                            .unwrap()
                            .success();
                        assert!(!alive, "the cancelled pull is still running");
                        assert!(
                            !pull_exited.exists(),
                            "the pull ran out its own loop: the cancel never stopped it"
                        );
                    }
                }
                if label != "failing hook" {
                    assert_eq!(
                        hooked_at, None,
                        "{label}: a hook ran after the pull failed: {log}"
                    );
                }
                assert!(!rows.iter().any(|row| row.title == "hooked"), "{label}");
                assert!(branch.is_err(), "{label}: the created branch was kept");
            } else {
                if let (Some(pulled_at), Some(hooked_at)) = (pulled_at, hooked_at) {
                    assert!(
                        pulled_at < hooked_at,
                        "{label}: the pull ran after the hook: {log}"
                    );
                }
                result.unwrap_or_else(|error| panic!("{label}: {error:#}\n{log}"));
                let created = rows.iter().find(|row| row.title == "hooked").expect(label);
                assert_eq!(created.status, crate::session::Status::Stopped, "{label}");
                assert!(created.lifecycle_reservation.is_none(), "{label}");
                assert!(branch.is_ok(), "{label}");
                let ran = hook.is_some_and(|hook| {
                    log.lines()
                        .any(|line| line.contains(&format!("bash -c {hook}")))
                });
                assert_eq!(ran, hook.is_some() && !skip, "{label}: {log}");
                // A skip with nothing to skip leaves no setup missing.
                assert_eq!(
                    created.created_without_setup,
                    skip && hook.is_some(),
                    "{label}"
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn create_spawn_refuses_a_row_archived_while_the_hook_runs() {
        use crate::server::test_support as support;
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        let barrier = tempfile::tempdir().unwrap();
        let hook = support::install_blocking_before_session_hook(barrier.path(), "create");
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let (launcher, launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let body: crate::daemon::CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title": "created-4116", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }))
        .unwrap();
        let create = tokio::spawn({
            let state = state.clone();
            async move {
                crate::server::api::sessions::create_session(
                    State(state),
                    Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
                    None,
                    None,
                    None,
                    axum::http::HeaderMap::new(),
                    Ok(Json(body)),
                )
                .await
                .into_response()
            }
        });
        let archived =
            support::archive_while_hook_waits(&hook, "test", |row| row.title == "created-4116")
                .await;
        let response = create.await.unwrap();
        assert!(archived, "before_session hook did not run");
        assert_eq!(response.status(), axum::http::StatusCode::CREATED);
        assert_eq!(
            crate::session::config::AppStateConfig::load()
                .unwrap()
                .sessions_created,
            1
        );
        let stored = support::load_instances_from_disk_for_test("test")
            .into_iter()
            .find(|inst| inst.title == "created-4116")
            .expect("archive retains the created row");
        assert!(stored.is_archived());
        assert!(stored.launch_is_finalized());
        assert_eq!(stored.status, crate::session::Status::Stopped);
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            state.acp_supervisor.worker_state(&stored.id).await,
            crate::daemon::AcpWorkerState::Absent
        );
    }

    /// A finalization failure after the launch hooks rolls back with the
    /// spawn guards already released; holding them deadlocked the rollback on
    /// the non-reentrant instance lock.
    #[tokio::test]
    #[serial_test::serial]
    async fn post_launch_finalization_failure_rolls_back_without_deadlock() {
        use crate::server::test_support as support;
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        let barrier = tempfile::tempdir().unwrap();
        let (ready, release) =
            support::install_blocking_before_session_hook(barrier.path(), "launch");
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let state = support::build_test_app_state(Vec::new());
        support::refresh_canonical_metadata_for_test(&state).await;
        let body: crate::daemon::CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title": "created-5212", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }))
        .unwrap();
        let create = tokio::spawn({
            let state = state.clone();
            async move {
                crate::server::api::sessions::create_session(
                    State(state),
                    Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
                    None,
                    None,
                    None,
                    axum::http::HeaderMap::new(),
                    Ok(Json(body)),
                )
                .await
                .into_response()
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "launch hook never ran"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Dropping the launch reservation fails finalization without being a
        // StartBlocked refusal, so the creation rolls back.
        let storage = crate::session::Storage::new_unwatched("test").unwrap();
        let id = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.title == "created-5212")
            .expect("row published before the launch hook")
            .id;
        {
            let _lock = storage.acquire_instance_lifecycle_lock(&id).unwrap();
            storage
                .update(|rows, _| {
                    for row in rows.iter_mut().filter(|row| row.id == id) {
                        row.lifecycle_reservation = None;
                    }
                    Ok(())
                })
                .unwrap();
        }
        std::fs::write(release, b"release").unwrap();

        let response = tokio::time::timeout(std::time::Duration::from_secs(20), create)
            .await
            .expect("rollback must return instead of waiting on its own guards")
            .unwrap();
        assert!(!response.status().is_success());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let _submission = state.session_service.prompt_submission(&id).await;
            let _guard = state.instance_lock(&id).await.lock_owned().await;
        })
        .await
        .expect("the session must be released for later operations");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn indeterminate_terminal_creation_is_finalized_and_idempotent() {
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;
        use std::os::unix::fs::PermissionsExt;

        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        let app = crate::session::get_app_dir().unwrap();
        crate::session::purge_owners::initialize(&app).unwrap();
        crate::tmux::tool_retirement::initialize(&app).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let creations = root.path().join("creations");
        let sends = root.path().join("sends");
        let quote = crate::session::environment::shell_escape_script_word;
        // Run the real server, but lose only its birth receipt. The pane remains alive.
        let shim = bin.join("tmux");
        std::fs::write(&shim, format!(
            "#!/bin/sh\nfor arg do\ncase \"$arg\" in\nnew-session) printf 'birth\\n' >> {}; {} \"$@\" >/dev/null; exit $?;;\nsend-keys|paste-buffer) printf 'input\\n' >> {};;\nesac\ndone\nexec {} \"$@\"\n",
            quote(&creations.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
            quote(&sends.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
        )).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let input = root.path().join("native-input");
        let body = serde_json::json!({
            "title": "indeterminate-created", "path": "", "tool": "claude",
            "scratch": true, "view": "terminal", "profile": "test",
            "idempotency_key": "indeterminate-creation",
            "command_override": format!("exec cat > {}", quote(&input.to_string_lossy())),
        });
        let first = crate::server::api::sessions::create_session(
            State(state.clone()),
            Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(serde_json::from_value(body.clone()).unwrap())),
        )
        .await
        .into_response();
        assert_eq!(first.status(), axum::http::StatusCode::CREATED);
        let rows = crate::server::test_support::load_instances_from_disk_for_test("test");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        let name = crate::tmux::Session::generate_name(&row.id, &row.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        assert!(crate::tmux::Session::from_name(&name).exists_live());
        assert!(row.lifecycle_reservation.is_none());
        let second = crate::server::api::sessions::create_session(
            State(state.clone()),
            Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(serde_json::from_value(body).unwrap())),
        )
        .await
        .into_response();
        assert_eq!(std::fs::read_to_string(&creations).unwrap(), "birth\n");
        assert!(
            !sends.exists(),
            "unknown readiness grants no input authority"
        );
        assert_eq!(
            crate::server::test_support::load_instances_from_disk_for_test("test")[0].id,
            row.id,
        );
        assert_eq!(second.status(), axum::http::StatusCode::OK);
        assert_eq!(row.status, crate::session::Status::Starting);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn indeterminate_creation_write_failure_cannot_be_hidden_by_a_healthy_reload() {
        deferred_creation_finalization(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn deferred_creation_probe_does_not_block_writes_or_settle_a_new_reservation() {
        deferred_creation_finalization(true).await;
    }

    #[cfg(unix)]
    async fn deferred_creation_finalization(supersede: bool) {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};

        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _environment = crate::session::test_support::EnvGuard::set(&[
            ("HOME", root.path().to_path_buf()),
            ("XDG_CONFIG_HOME", root.path().join(".config")),
            ("CLAUDE_CONFIG_DIR", root.path().join(".claude")),
        ]);
        let _native_helper = crate::session::frozen_test_helper(
            root.path(),
            concat!(
                module_path!(),
                "::indeterminate_creation_write_failure_cannot_be_hidden_by_a_healthy_reload"
            ),
        );
        let _agent = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "claude",
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nexec sleep 60\n",
        );
        let app = crate::session::get_app_dir().unwrap();
        crate::session::purge_owners::initialize(&app).unwrap();
        crate::tmux::tool_retirement::initialize(&app).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();

        // The canonical native fork API pre-pins its child. Plain Fresh/opaque
        // creation has no prior SID and never enters the owned-pane SID probe.
        let mut parent =
            crate::session::Instance::new("attested-fork-source", root.path().to_str().unwrap());
        parent.source_profile = "test".into();
        parent.tool = "claude".into();
        parent.command = "claude".into();
        let parent_sid = crate::session::capture::generate_session_uuid();
        crate::session::seed_claude_transcript(&mut parent, &parent_sid);
        crate::server::test_support::seed_instances_on_disk_for_test("test", vec![parent.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![parent.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        struct OwnCreationCleanup;
        impl Drop for OwnCreationCleanup {
            fn drop(&mut self) {
                if let Ok(rows) = crate::session::Storage::open_unwatched("test")
                    .and_then(|storage| storage.load())
                {
                    for row in rows.into_iter().filter(|row| {
                        row.title == "failed-indeterminate-finalization"
                            && row.idempotency_key.as_deref()
                                == Some("failed-indeterminate-finalization")
                    }) {
                        let name = crate::tmux::Session::generate_name(&row.id, &row.title);
                        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
                    }
                }
            }
        }
        let _cleanup = OwnCreationCleanup;
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let creations = root.path().join("real-births");
        let sends = root.path().join("real-input");
        let probe = root.path().join("post-finalization-owned-probe");
        let release = root.path().join("write-failure-armed");
        let pause = root.path().join("pause-deferred-probe");
        let paused = root.path().join("deferred-probe-paused");
        let proceed = root.path().join("resume-deferred-probe");
        let quote = crate::session::environment::shell_escape_script_word;
        let shim = bin.join("tmux");
        let probe_after_pause = if supersede {
            "printf '%s\\n' 'owned pane observation remains inaccessible' >&2; exit 1"
        } else {
            ":"
        };
        std::fs::write(&shim, format!(
            "#!/bin/sh\nOWNED=; for arg do\ncase \"$arg\" in\nnew-session) printf 'birth\\n' >> {};;\nsend-keys|paste-buffer) printf 'input\\n' >> {};;\n*'#{{window_linked}}'*) OWNED=1;;\nesac\ndone\nif [ -n \"$OWNED\" ] && [ ! -e {} ]; then\n: > {}; while [ ! -e {} ]; do sleep 0.01; done\nprintf '%s\\n' 'owned pane observation temporarily inaccessible' >&2; exit 1\nfi\nif [ -n \"$OWNED\" ] && [ -e {} ]; then\n: > {}; while [ ! -e {} ]; do sleep 0.01; done\n{probe_after_pause}\nfi\nexec {} \"$@\"\n",
            quote(&creations.to_string_lossy()), quote(&sends.to_string_lossy()),
            quote(&probe.to_string_lossy()), quote(&probe.to_string_lossy()),
            quote(&release.to_string_lossy()), quote(&pause.to_string_lossy()),
            quote(&paused.to_string_lossy()), quote(&proceed.to_string_lossy()),
            quote(&real_tmux.to_string_lossy()),
        )).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);
        let body = serde_json::json!({
            "title": "failed-indeterminate-finalization", "path": root.path(), "tool": "claude",
            "view": "terminal", "profile": "test",
            "fork_session_id": parent.id,
            "idempotency_key": "failed-indeterminate-finalization",
        });
        let create_state = state.clone();
        let create_body = body.clone();
        let mut create = tokio::spawn(async move {
            crate::server::api::sessions::create_session(
                State(create_state),
                Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
                None,
                None,
                None,
                axum::http::HeaderMap::new(),
                Ok(Json(serde_json::from_value(create_body).unwrap())),
            )
            .await
            .into_response()
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !probe.exists() {
                if create.is_finished() {
                    let response = (&mut create).await.unwrap();
                    panic!(
                        "canonical native fork finished before its ownership probe: HTTP {}",
                        response.status()
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the real forked birth must reach its post-finalization ownership probe");
        let storage = crate::session::Storage::open_unwatched("test").unwrap();
        let before = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.idempotency_key.as_deref() == Some("failed-indeterminate-finalization"))
            .expect("the real API-created child is durable");
        assert_eq!(before.status, crate::session::Status::Creating);
        let child_sid = before
            .agent_session_id
            .as_deref()
            .expect("the production fork pre-pins its child");
        assert_ne!(child_sid, parent_sid);
        let generation = before.lifecycle_generation;
        assert!(before.lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Launch,
            generation
        ));
        let name = crate::tmux::Session::generate_name(&before.id, &before.title);
        let pane = crate::tmux::test_helpers::only_pane_id(&name);
        let pid = crate::tmux::test_helpers::pane_field(&pane, "#{pane_pid}")
            .parse::<u32>()
            .unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .expect("actual born process");
        assert_eq!(std::fs::read_to_string(&creations).unwrap(), "birth\n");
        let write_failure = storage.fail_writes_for_test();
        let heal_state = state.clone();
        let healed = Arc::new(AtomicBool::new(false));
        let heal_observed = healed.clone();
        let heal_id = before.id.clone();
        let runtime = tokio::runtime::Handle::current();
        let deferred_failure = Arc::new(std::sync::Mutex::new(None));
        let arm_deferred_failure = deferred_failure.clone();
        let failure_store = crate::session::Storage::open_unwatched("test").unwrap();
        let _failure =
            crate::server::session_store::FailedCommitObserver::install(&storage, move || {
                assert!(matches!(
                    *heal_state.canonical_health.blocking_read(),
                    crate::daemon::RuntimeHealth::Degraded { .. }
                ));
                drop(write_failure);
                runtime.block_on(async {
                    let fresh =
                        crate::server::test_support::load_instances_from_disk_for_test("test");
                    let row = fresh.iter().find(|row| row.id == heal_id).unwrap();
                    assert_eq!(row.status, crate::session::Status::Creating);
                    assert!(row.lifecycle_reservation_is_owned(
                        crate::session::LifecycleOperation::Launch,
                        generation
                    ));
                    crate::server::test_support::reload_disk_only_for_test(
                        &heal_state,
                        fresh,
                        Vec::new(),
                    )
                    .await;
                    assert_eq!(
                        *heal_state.canonical_health.read().await,
                        crate::daemon::RuntimeHealth::Healthy
                    );
                });
                *arm_deferred_failure.lock().unwrap() = Some(failure_store.fail_writes_for_test());
                heal_observed.store(true, Ordering::SeqCst);
            });
        std::fs::write(
            &release,
            b"fail only the real finalization transaction, then reload",
        )
        .unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(20), create)
            .await
            .expect("creation must not deadlock on the reloading store")
            .unwrap();
        assert!(
            healed.load(Ordering::SeqCst),
            "the actual failed transaction and healthy reload must both occur"
        );
        assert!(
            crate::process::process_birth_is_live(pid, &birth).unwrap(),
            "an unresolved finalization must not roll back its born process"
        );
        let current = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == before.id)
            .unwrap();
        if first.status() == axum::http::StatusCode::CREATED {
            assert_eq!(current.status, crate::session::Status::Starting,
                "healthy canonical adoption cannot turn a failed durable finalization into 201 Creating");
            assert!(current.lifecycle_reservation.is_none());
        } else {
            assert_eq!(first.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if matches!(
                    *state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Degraded { .. }
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the deferred finalization also fails before storage recovers");
        std::fs::write(&pause, b"pause the next deferred probe").unwrap();
        drop(deferred_failure.lock().unwrap().take().unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !paused.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred replay reached its physical probe");
        let child_id = before.id.clone();
        let parent_id = parent.id.clone();
        let concurrent = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let publication = state.publication.read().await;
            drop(publication);
            tokio::task::spawn_blocking(move || {
                let store = crate::session::Storage::open_unwatched("test")?;
                let _lifecycle = store.acquire_instance_lifecycle_lock(&child_id)?;
                store.update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == parent_id)
                        .unwrap()
                        .title = "independent write during deferred probe".into();
                    if !supersede {
                        return Ok(None);
                    }
                    let row = rows.iter_mut().find(|row| row.id == child_id).unwrap();
                    assert!(row.release_lifecycle_reservation_if_owned(
                        crate::session::LifecycleOperation::Launch,
                        generation,
                    ));
                    Ok(Some(row.try_acquire_lifecycle_reservation(
                        crate::session::LifecycleOperation::Launch,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        crate::time::Timestamp::now(),
                    )?))
                })
            })
            .await
            .unwrap()
        })
        .await;
        std::fs::write(&proceed, b"finish probe").unwrap();
        let replacement = concurrent
            .expect("probe held a publication or storage lock")
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            state.runtime.work.drain(),
        )
        .await
        .expect("a failed probe must not keep retrying a superseded reservation");
        let finalized = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == before.id)
            .unwrap();
        if let Some(replacement) = replacement {
            assert!(finalized.lifecycle_reservation_is_owned(
                crate::session::LifecycleOperation::Launch,
                replacement,
            ));
            assert_eq!(finalized.unproven_native_birth_generation, Some(generation));
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
            return;
        }
        assert_eq!(finalized.status, crate::session::Status::Starting);
        assert!(finalized.lifecycle_reservation.is_none());
        assert!(
            finalized.unproven_native_birth_generation.is_none(),
            "deferred finalization must publish proof for the original live pane"
        );
        let second = crate::server::api::sessions::create_session(
            State(state.clone()),
            Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(serde_json::from_value(body).unwrap())),
        )
        .await
        .into_response();
        assert_eq!(second.status(), axum::http::StatusCode::OK);
        assert_eq!(std::fs::read_to_string(&creations).unwrap(), "birth\n");
        assert!(!sends.exists(), "finalization is not input permission");
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
        assert_eq!(
            crate::process::process_birth_identity(pid).unwrap(),
            Some(birth)
        );
    }

    /// A create that answered has registered every resource the launch owns,
    /// so a delete issued while its ACP handshake is still unanswered must
    /// claim the row. Holding the launch reservation for that wait instead made
    /// the pair unresolvable for as long as the agent took to answer.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_created_structured_session_is_purgeable_before_its_handshake_answers() {
        use crate::server::test_support as support;
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;

        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        support::seed_instances_on_disk_for_test("test", Vec::new());
        // A launcher that never answers pins the detached spawn inside the
        // handshake, so the row is observed in the state a user meets it: the
        // handshake outstanding, the registration window closed.
        let handshaking = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let launcher: crate::acp::supervisor::Launcher = {
            let handshaking = Arc::clone(&handshaking);
            let release = Arc::clone(&release);
            Arc::new(move |_config, _id| {
                let handshaking = Arc::clone(&handshaking);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    handshaking.store(true, std::sync::atomic::Ordering::SeqCst);
                    release.notified().await;
                    Err::<crate::acp::acp_client::AcpClient, _>(
                        crate::acp::acp_client::AcpError::Spawn("test launcher".into()),
                    )
                })
            })
        };
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let body: crate::daemon::CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title": "created-then-purged", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }))
        .unwrap();
        let response = crate::server::api::sessions::create_session(
            State(Arc::clone(&state)),
            Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(body)),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::CREATED);
        let stored = support::load_instances_from_disk_for_test("test")
            .into_iter()
            .find(|row| row.title == "created-then-purged")
            .expect("create persisted its row");
        let id = stored.id.clone();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !handshaking.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the detached spawn reached the ACP handshake");

        let request = crate::session::deletion::DeletionRequest {
            session_id: stored.id.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
            instance: stored,
        };
        let reservation = crate::session::deletion::PurgeTransaction::reserve_unwatched(request)
            .expect("a purge of a just-created session reserves");
        assert!(
            reservation.is_ok(),
            "a delete issued right after a create must not find the row busy"
        );

        // Let the refused handshake settle before the isolated app dir goes
        // away, so the detached task cannot touch a restored one.
        release.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !state
                .acp_event_store
                .replay_from(&id, 0)
                .iter()
                .any(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the refused handshake reports a startup error");
    }
    /// The auto-spawn after a create holds a session the login gate refuses: a
    /// plugin-created one unattended (with the push notice), a user's interactive. The
    /// create itself brings the container up before any launch, so this drives the
    /// admission and the report the auto-spawn makes of its refusal.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_origin_by_site_create() {
        use crate::server::sandbox_login::LaunchOrigin;
        for (created_by_plugin, origin) in [
            (None, LaunchOrigin::Interactive),
            (Some("cron".to_string()), LaunchOrigin::Unattended),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let _auth = crate::session::test_support::unset_claude_auth_routes();
            let (_runtime, calls) =
                crate::session::test_support::probing_container_runtime(home.path());
            let mut row = crate::session::Instance::new("login-hold", "/tmp/aoe-login-hold");
            row.view = crate::session::View::Structured;
            row.created_by_plugin = created_by_plugin.clone();
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let id = row.id.clone();
            let state =
                crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;
            let login = &state.session_service.sandbox_login;
            let mut notices = login.subscribe();
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false)
                    .await
                    .unwrap();
            let (native, _exclusion) =
                crate::server::session_store::NativeSessionStore::open_for_launch(
                    state.clone(),
                    &row,
                    exclusion,
                )
                .await
                .unwrap();

            let error = admit_created_sandbox(native, row)
                .await
                .expect_err("the launch needs the login");
            assert!(
                error.is::<crate::session::SandboxLoginRequired>(),
                "{created_by_plugin:?}: {error:#}"
            );
            report_failed_auto_spawn(&state.session_service, &id, origin, &error);

            assert_eq!(
                login.held_origin(&id),
                Some(origin),
                "{created_by_plugin:?}"
            );
            assert_eq!(
                notices.try_recv().is_ok(),
                origin == LaunchOrigin::Unattended,
                "{created_by_plugin:?}"
            );
            let messages: Vec<String> = state
                .acp_event_store
                .replay_from(&id, 0)
                .into_iter()
                .filter_map(|(_, e)| match e {
                    crate::acp::Event::AgentStartupError { message, .. } => Some(message),
                    _ => None,
                })
                .collect();
            assert_eq!(
                messages,
                vec![crate::session::test_support::login_required("claude").to_string()]
            );
            // No runtime call concerns this session. Other tests may run a container command
            // meanwhile (the fake runtime is on the process PATH), so the file is not
            // required to be empty.
            let own = format!("aoe-sandbox-{}", &id[..8]);
            assert!(
                !std::fs::read_to_string(&calls)
                    .unwrap_or_default()
                    .contains(&own),
                "the admission runs before any runtime call for the session"
            );
        }
    }

    /// The detached spawn after a create re-resolves MCP servers from the session's workspace,
    /// so a multi-repo create must hand the new workspace layout to the supervisor.
    #[tokio::test]
    #[serial_test::serial]
    async fn create_spawn_carries_the_new_workspace() {
        use crate::server::test_support as support;
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;

        fn init_repo(path: &std::path::Path) {
            std::fs::create_dir_all(path).unwrap();
            for args in [
                &["init", "-q"][..],
                &["config", "user.email", "test@example.com"],
                &["config", "user.name", "Test"],
                &["commit", "-q", "--allow-empty", "-m", "init"],
            ] {
                let out = std::process::Command::new("git")
                    .args(args)
                    .current_dir(path)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}: {out:?}");
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        let repos = tempfile::tempdir().unwrap();
        let (alpha, beta) = (repos.path().join("alpha"), repos.path().join("beta"));
        init_repo(&alpha);
        init_repo(&beta);
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let (launcher, seen) = support::workspace_capturing_launcher();
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let body = serde_json::from_value(serde_json::json!({
            "title": "created-workspace", "path": alpha, "tool": "claude",
            "view": "structured", "profile": "test",
            "extra_repo_paths": [beta],
            "worktree_enabled": true, "worktree_branch": "feat/ws", "create_new_branch": true,
        }))
        .unwrap();
        let response = crate::server::api::sessions::create_session(
            State(state.clone()),
            Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(body)),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            axum::http::StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let created = support::load_instances_from_disk_for_test("test")
            .into_iter()
            .find(|inst| inst.title == "created-workspace")
            .expect("create persisted its row");
        assert_eq!(
            created.workspace_info.as_ref().map(|w| w.repos.len()),
            Some(2),
            "the create built a two-repo workspace"
        );

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while seen.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the post-create spawn reaches the launcher");
        // The launcher records before it fails; the creation guard drops only after
        // the detached task has finished its storage and publication work.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while state.session_service.has_profile_creation("test") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the detached create settles before the app dir goes away");
        support::assert_carries_workspace(
            seen.lock().unwrap()[0].as_ref(),
            &created,
            "session_spawn acp_spawn_target",
        );
    }
}
