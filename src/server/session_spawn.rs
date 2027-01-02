//! Native session creation shared by HTTP and plugin callers.
//! Admitted work owns provisioning, canonical commits and launch completion.

use crate::session::fork::{structured_fork_profile_compatible, ForkFit, ForkProfileMismatch};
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
    pub created_from: crate::daemon::PromptOrigin,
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
    /// The caller's requested mode id, before derivation; hashed for create idempotency.
    pub requested_mode_id: Option<String>,
    pub view: crate::session::View,
    pub agent_name: Option<String>,
    pub agent_model: Option<String>,
    pub agent_effort: Option<String>,
    /// See [`crate::session::Instance::account_pinned`].
    pub account_pinned: bool,
    pub import_acp_session_id: Option<String>,
    pub import_binding: Option<crate::session::ConversationBinding>,
    pub fork_seed: Option<crate::session::ForkSeed>,
    pub mcp_toggles: crate::session::mcp::mcp_toggle::McpToggles,
    pub fork_workspace: Option<crate::session::WorkspaceInfo>,
    /// The rows a Structured fork may read its conversation from.
    pub fork_parents: Vec<Instance>,
    /// Id the new Session takes, when the caller named it before creating.
    pub session_id: Option<String>,
    /// Where the web wizard polls this create's stage and hook output.
    pub progress: Option<Arc<crate::server::create_progress::CreateProgress>>,
    pub cli: Option<crate::daemon::CliCreationOptions>,
    /// When the create was requested; a batch shares one so its creates share one fetch.
    pub requested: Option<std::time::Instant>,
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

/// Takes the fork source's `workspace` when the planned Session runs in its folder.
fn inherit_workspace(instance: &mut Instance, workspace: Option<crate::session::WorkspaceInfo>) {
    use crate::session::path_identity::canonicalize_or_raw;
    if let Some(workspace) = workspace.filter(|workspace| {
        canonicalize_or_raw(&instance.project_path) == canonicalize_or_raw(&workspace.workspace_dir)
    }) {
        instance.workspace_info = Some(workspace);
    }
}

/// `instance` as a fork of `parent`, whose workspace it hands over also picks the config read.
/// `own_workspace` says the plan made one for `instance`, which it keeps.
fn as_fork_of(instance: &Instance, parent: &Instance, own_workspace: bool) -> Instance {
    let mut fork = instance.clone();
    if !own_workspace {
        fork.workspace_info = None;
        inherit_workspace(&mut fork, parent.workspace_info.clone());
    }
    fork.mcp_toggles = parent.mcp_toggles.clone();
    fork
}

/// Gives the stored `row` what `fork` inherits from its source, keeping the MCP toggles in
/// `toggles_set` and the diff bases changed since `planned`. A diff base it replaces moves the row's own generation on, and so
/// does a new target for a diff base update that names no repo.
fn move_to_source(
    row: &mut Instance,
    planned: &Instance,
    fork: &Instance,
    toggles_set: &std::collections::BTreeSet<String>,
) {
    use crate::session::diff_base::diff_base_slot;
    let (before, unnamed) = (unnamed_diff_base(planned), unnamed_diff_base(row));
    let mut toggles = fork.mcp_toggles.clone();
    for key in toggles_set {
        match row.mcp_toggles.get(key) {
            Some(&enabled) => toggles.insert(key.clone(), enabled),
            None => toggles.remove(key),
        };
    }
    let mut workspace = fork.workspace_info.clone();
    for repo in workspace.iter_mut().flat_map(|info| &mut info.repos) {
        let find = |side: &Instance| {
            let same = side.all_repos().iter().find(|it| it.name == repo.name)?;
            Some((same.base_branch_override.clone(), same.diff_base_generation))
        };
        let Some((base, generation)) = find(row) else {
            continue;
        };
        if find(planned) != Some((base.clone(), generation)) {
            repo.base_branch_override = base.clone();
        }
        let replaced = repo.base_branch_override != base;
        repo.diff_base_generation = generation.saturating_add(replaced.into());
    }
    row.mcp_toggles = toggles;
    row.workspace_info = workspace;
    let (Some(old), Some(new)) = (unnamed, unnamed_diff_base(row)) else {
        return;
    };
    if old.0 == new.0 {
        return;
    }
    let carried = before.as_ref() != Some(&old) && (old.0.is_none() || new.0.is_none());
    let (_, base, generation) = old;
    let (slot, counter) = diff_base_slot(row, new.0.map(|_| 0));
    if carried {
        *slot = base;
    }
    *counter = generation.saturating_add(1);
}

/// The repo, diff base and generation an update that names no repo changes, if it is accepted.
fn unnamed_diff_base(side: &Instance) -> Option<(Option<String>, Option<String>, u64)> {
    match side.all_repos() {
        [] => Some((
            None,
            side.base_branch_override.clone(),
            side.diff_base_generation,
        )),
        [repo] => Some((
            Some(repo.name.clone()),
            repo.base_branch_override.clone(),
            repo.diff_base_generation,
        )),
        _ => None,
    }
}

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
            created_from,
            plugin_create_idempotency,
            suggestion,
            pending_initial_turn,
            parent_session_id,
            mcp_access,
            acp_mode_id,
            requested_mode_id: _,
            view,
            agent_name,
            agent_model,
            agent_effort,
            account_pinned,
            import_acp_session_id,
            import_binding,
            fork_seed,
            mcp_toggles,
            fork_workspace,
            fork_parents,
            session_id,
            progress,
            cli,
            requested,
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
            if let Some(import_id) = import_acp_session_id.as_deref().filter(|id| !id.is_empty()) {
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
        plan.requested = requested;
        let instance = &mut plan.result.instance;
        let own_workspace = instance.workspace_info.is_some();
        if !own_workspace {
            inherit_workspace(instance, fork_workspace);
        }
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
        instance.created_from = created_from;
        instance.account_pinned = account_pinned;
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
        instance.runtime = view;
        // Imports resume the existing structured conversation.
        if let Some(import_id) = import_acp_session_id.filter(|id| !id.is_empty()) {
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
            instance.runtime = crate::session::View::Structured;
            instance.acp_session_id = Some(import_id);
            instance.import_pending = Some(true);
        }
        instance.agent_name = agent_name;
        let mut planned_fork = None;
        if instance.is_structured() && !fork_parents.is_empty() {
            let hooks_run = !hook_plan.on_create().is_empty();
            let (mut fitting, mut undecided) = (None, None);
            for parent in &fork_parents {
                let planned = as_fork_of(instance, parent, own_workspace);
                match structured_fork_profile_compatible(parent, &planned) {
                    ForkFit::Fits => {
                        fitting.get_or_insert(planned);
                    }
                    ForkFit::Never => {}
                    ForkFit::OtherFolder if !hooks_run => {}
                    ForkFit::OtherFolder | ForkFit::Unsettled => {
                        undecided.get_or_insert(planned);
                    }
                }
            }
            *instance = fitting.or(undecided).ok_or(ForkProfileMismatch)?;
            planned_fork = Some(instance.clone());
        }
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
                crate::acp::establishment::insert_created_instance(
                    rows, instance, native.storage(),
                )?;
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
            let (agent_key, resolved_config) = spawn_defaults_agent(&instance);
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
                        instance.runtime = crate::session::View::Terminal;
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
                    instance.runtime = crate::session::View::Structured;
            } else if instance.acp_establishment.as_ref()
                .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                .is_some_and(|attempt| attempt.target != crate::acp::establishment::EstablishmentTarget::New)
            {
                validation_error = Some(anyhow::anyhow!(
                    "the selected agent cannot establish the requested structured conversation"
                ));
            } else {
                instance.runtime = crate::session::View::Terminal;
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
                instance.runtime,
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

        let planned_fork = planned_fork.filter(|_| instance.is_structured());
        let settled_fork = |instance: &Instance| {
            fork_parents
                .iter()
                .find_map(|parent| {
                    let fork = as_fork_of(instance, parent, own_workspace);
                    let fit = structured_fork_profile_compatible(parent, &fork);
                    (fit == ForkFit::Fits).then_some(fork)
                })
                .ok_or(ForkProfileMismatch)
        };
        // The checkout exists now, and only a hook can still change the answer.
        if provision_error.is_none() && planned_fork.is_some() && hook_plan.on_create().is_empty() {
            if let Err(mismatch) = settled_fork(&instance) {
                validation_error = Some(mismatch.into());
            }
        }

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
                || (own_workspace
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
                if !instance.is_structured() {
                    if let Some(original) = instance.acp_establishment.as_ref()
                        .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                    {
                        let expected = row.acp_establishment.as_ref()
                            .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                            .cloned().ok_or(crate::acp::establishment::EstablishmentRefusal::Superseded)?;
                        anyhow::ensure!(expected.same_source(original),
                            crate::acp::establishment::EstablishmentRefusal::Superseded);
                        row.discard_acp_creation(native.storage(), &expected)?;
                    }
                }
                row.runtime = instance.runtime;
                row.yolo_mode = instance.yolo_mode;
                row.agent_model = instance.agent_model.clone();
                row.acp_effort = instance.acp_effort.clone();
                row.fork_pending = instance.fork_pending.clone();
                if row.resume_intent == instance.resume_intent {
                    row.resume_binding = instance.resume_binding.clone();
                }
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
                .and_then(|()| creation_guard.check().map_err(anyhow::Error::from))
                // The folder or the profile may have changed during the create.
                .and_then(|()| {
                    let Some(planned) = &planned_fork else {
                        return Ok(());
                    };
                    let fork = settled_fork(&instance)?;
                    if planned.mcp_toggles != fork.mcp_toggles
                        || (!own_workspace && planned.workspace_info != fork.workspace_info)
                    {
                        store.update(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == instance.id)
                                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                            anyhow::ensure!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                                crate::session::LifecycleReservationError::Superseded);
                            move_to_source(row, planned, &fork, &creation_guard.mcp_toggles_set());
                            instance.mcp_toggles = row.mcp_toggles.clone();
                            instance.workspace_info = row.workspace_info.clone();
                            instance.base_branch_override = row.base_branch_override.clone();
                            instance.diff_base_generation = row.diff_base_generation;
                            Ok(())
                        })?;
                    }
                    Ok(())
                }),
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
                let original = instance.acp_establishment.as_ref()
                    .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                    .cloned().ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
                let kind = crate::acp::supervisor::ResumeKind::spawn(instance.acp_session_id.is_some());
                acp_reservation = match runtime.block_on(worker_state.acp_supervisor.begin_resume(&instance.id, kind, crate::process::worker_registry::ResumeAuthority::Explicit)) {
                    Ok(Some(lease)) => Some(lease),
                    Err(crate::acp::supervisor::SupervisorError::CapacityFull { .. }) => None,
                    Ok(None) => {
                        anyhow::bail!("creation worker already claimed before finalization")
                    }
                    Err(error) => return Err(error.into()),
                };
                store.update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == instance.id)
                        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                        crate::session::LifecycleReservationError::Superseded);
                    let expected = row.acp_establishment.as_ref()
                        .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                        .cloned().ok_or(crate::acp::establishment::EstablishmentRefusal::Superseded)?;
                    anyhow::ensure!(expected.same_source(&original),
                        crate::acp::establishment::EstablishmentRefusal::Superseded);
                    let admitted = row.finish_acp_creation(native.storage(), &expected)?;
                    if acp_reservation.is_none() {
                        // No producer owns this attempt. Leave it available for reconciliation.
                        row.release_unissued_acp_selection(native.storage(), &admitted)?;
                    }
                    instance.acp_establishment = row.acp_establishment.clone();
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
                let admission_row = response_instance.clone();
                let sandbox_info = response_instance.sandbox_info.clone();
                let generation = response_instance.lifecycle_generation;
                let establishment = response_instance
                    .acp_establishment
                    .as_ref()
                    .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                    .cloned()
                    .map(Arc::new);
                let spawn_state = state.clone();
                let claude_store_pin = response_instance.selected_claude_store_pin();
                let account = crate::server::acp_reconciler::launch_account(&response_instance);
                let minted_host_env = Some(response_instance.minted_host_env());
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
                    let launch_admission = crate::acp::supervisor::LaunchAdmission {
                        establishment,
                        native_scope: None,
                        store: native.clone(),
                        generation,
                        namespace: Some(spawn_state.profile_namespace.clone()),
                    };
                    let validation = match validation {
                        Ok(()) => {
                            let Some(admitted) = admit_created_sandbox(
                                &service_for_check,
                                &launch_admission,
                                admission_row,
                                reservation.lease(),
                                origin,
                            )
                            .await
                            else {
                                drop(reservation);
                                settle_stopped_sandbox_creation(
                                    &service_for_check,
                                    &launch_admission,
                                    &id,
                                )
                                .await;
                                return;
                            };
                            admitted
                        }
                        refused => refused,
                    };
                    let source_profile_for_spawn = Some(source_profile);
                    let mut launch_cause = None;
                    let spawned = match validation {
                        Err(error) => {
                            drop(reservation);
                            Err(error)
                        }
                        Ok(()) => supervisor
                            .spawn_inner(
                                crate::acp::supervisor::SpawnRequest {
                                    launch_admission: Some(launch_admission),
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
                                    account,
                                    minted_host_env,
                                },
                                reservation,
                            )
                            .await
                            .map_err(|error| {
                                launch_cause = error.startup_cause();
                                anyhow::anyhow!(crate::server::api::structured_spawn_error_message(
                                    &error, &agent
                                ))
                            }),
                    };
                    if let Err(error) = &spawned {
                        report_failed_auto_spawn(&service_for_check, &id, error, launch_cause);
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

/// Reports an auto-spawn after a create that did not start. A login refusal
/// reaches this reporter only after the corresponding hold was installed.
fn report_failed_auto_spawn(
    service: &SessionService,
    id: &str,
    error: &anyhow::Error,
    cause: Option<crate::acp::state::StartupCause>,
) {
    if let Some(blocked) = error.downcast_ref::<crate::session::SandboxLoginRequired>() {
        tracing::warn!(target: "acp.supervisor", session = %id,
            "auto-spawn after create held: {blocked}");
        service.acp_supervisor.publish_login_required(id, blocked);
        return;
    }
    tracing::warn!(target: "acp.supervisor", session = %id,
        "auto-spawn after create failed: {error:#}");
    service.acp_supervisor.publish_startup_error_with_cause(
        id,
        crate::server::acp_sandbox::launch_error_text(error),
        cause.or_else(|| crate::acp::state::StartupCause::of_launch_error(error)),
    );
}

/// Check sandbox login on the published row. `before_start` may call back into aoe,
/// so run it without guards. `None` means a newer owner superseded the auto-spawn.
async fn admit_created_sandbox(
    service: &SessionService,
    admission: &crate::acp::supervisor::LaunchAdmission,
    mut row: Instance,
    lease: &crate::acp::runner_lifecycle::Lease,
    origin: crate::server::sandbox_login::LaunchOrigin,
) -> Option<anyhow::Result<()>> {
    if !row.is_sandboxed() {
        return Some(Ok(()));
    }
    let store = admission.store.clone();
    let refusal = match tokio::task::spawn_blocking(move || row.ensure_sandbox_launchable(&*store))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
    {
        Ok(()) => return Some(Ok(())),
        Err(error) => error,
    };

    let id = lease.session_id();
    let cancelled = lease.cancellation();
    let namespace = admission
        .namespace
        .as_ref()
        .expect("creation admission carries its profile namespace");
    let guards = acquire_spawn_guards(service, namespace, id, cancelled).await;
    if let Some(_guards) = guards.filter(|_| !cancelled.is_cancelled()) {
        // Keep the reservation until the exact unissued attempt is released.
        let release = release_refused_created_sandbox(
            admission.store.clone(),
            admission.establishment.clone(),
            Some(admission.generation),
        )
        .await;
        match release {
            Ok(()) if cancelled.is_cancelled() => return None,
            Ok(()) => {
                if let Some(blocked) =
                    refusal.downcast_ref::<crate::session::SandboxLoginRequired>()
                {
                    service.sandbox_login.hold(id, origin, blocked);
                }
                // Report the refusal after dropping the guards; publishing can wait for space.
                return Some(Err(refusal));
            }
            Err(error)
                if !cancelled.is_cancelled()
                    && !error.is::<crate::session::LifecycleReservationError>() =>
            {
                tracing::warn!(
                    target: "acp.supervisor",
                    session = %id,
                    refusal = %format_args!("{refusal:#}"),
                    error = %format_args!("{error:#}"),
                    "could not confirm release of the unissued creation attempt"
                );
                return Some(Err(anyhow::anyhow!(
                    "The agent did not start. Open this session in the web dashboard and choose Retry if it is offered, or Start fresh."
                )));
            }
            Err(_) => {}
        }
    }

    None
}

async fn settle_stopped_sandbox_creation(
    service: &SessionService,
    admission: &crate::acp::supervisor::LaunchAdmission,
    id: &str,
) {
    // The constructor reservation has dropped, so Stop can finish before we take its guards.
    let namespace = admission.namespace.as_ref().expect("creation namespace");
    let _namespace = namespace.read().await;
    let _submission = service.prompt_submission(id).await;
    let lock = service.instance_lock(id).await;
    let _instance = lock.lock().await;
    if let Err(error) = release_refused_created_sandbox(
        admission.store.clone(),
        admission.establishment.clone(),
        None,
    )
    .await
    {
        if !error.is::<crate::session::LifecycleReservationError>() {
            tracing::warn!(target: "acp.supervisor", session = %id, %error,
                "could not settle the stopped unissued creation");
        }
    }
}

/// The caller holds namespace, submission and instance guards. Commit directly
/// through the native store rather than reentering the namespace read lock.
async fn release_refused_created_sandbox(
    native: Arc<dyn crate::session::SessionStore>,
    attempt: Option<Arc<crate::acp::establishment::EstablishmentAttempt>>,
    generation: Option<u64>,
) -> anyhow::Result<()> {
    use crate::session::{LifecycleReservationError, Status};

    let attempt = attempt.ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
    tokio::task::spawn_blocking(move || {
        let _title = crate::session::acquire_session_title_lock(&attempt.session_id)?;
        let _lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&attempt.session_id)?;
        native.commit_metadata(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == attempt.session_id)
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                generation.map_or(row.status == Status::Stopped, |generation| {
                    row.lifecycle_generation == generation
                }) && attempt.matches_pending_source(row, native.storage())?,
                LifecycleReservationError::Superseded
            );
            row.ensure_startable()?;
            row.release_unissued_acp_selection(native.storage(), &attempt)?;
            anyhow::ensure!(
                row.ready_acp_creation(),
                crate::acp::establishment::EstablishmentRefusal::Unconfirmed
            );
            Ok(())
        })
    })
    .await?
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
    fn a_fork_that_changes_source_keeps_what_was_changed_on_it() {
        let workspace = |api: &str, web: &str| {
            let dir = std::path::Path::new("/ws");
            let mut info = crate::acp::mcp_rewrite::test_support::workspace_info(
                dir,
                &[("api", dir), ("web", dir)],
            );
            for (repo, base) in info.repos.iter_mut().zip([api, web]) {
                repo.base_branch_override = Some(base.into());
                repo.diff_base_generation = 1;
            }
            Some(info)
        };
        let side = |toggles: &[(&str, bool)], workspace_info| {
            let mut side = Instance::new("fork", "/ws");
            side.mcp_toggles = toggles.iter().map(|(k, on)| ((*k).into(), *on)).collect();
            side.workspace_info = workspace_info;
            side
        };
        let planned = side(
            &[
                ("set", true),
                ("cleared", false),
                ("old", false),
                ("restored", false),
            ],
            workspace("old", "old"),
        );
        let mut fork = side(
            &[
                ("set", true),
                ("cleared", false),
                ("new", false),
                ("restored", true),
            ],
            workspace("new", "new"),
        );
        for repo in &mut fork.workspace_info.as_mut().unwrap().repos {
            repo.worktree_path = format!("/link/{}", repo.name);
            repo.diff_base_generation = 0;
        }
        let mut row = side(
            &[
                ("set", false),
                ("added", false),
                ("old", false),
                ("restored", false),
            ],
            workspace("old", "old"),
        );
        row.workspace_info.as_mut().unwrap().repos[1].diff_base_generation = 2;

        let toggles_set = ["set", "cleared", "added", "restored"].map(String::from);
        move_to_source(&mut row, &planned, &fork, &toggles_set.into());

        let want = ["set", "added", "new", "restored"].map(|key| (key.to_string(), false));
        assert_eq!(row.mcp_toggles, want.into());
        let bases = row.all_repos().iter();
        let bases = bases.map(|r| (r.base_branch_override.as_deref(), r.diff_base_generation));
        assert!(bases.eq([(Some("new"), 2), (Some("old"), 2)]));
    }

    #[test]
    fn a_fork_that_changes_source_refuses_tokens_for_its_old_unnamed_diff_base() {
        use crate::session::diff_base::{
            apply_diff_base_update, diff_base_slot, DiffBaseUpdateError,
        };
        let side = |repo: Option<&str>, base: Option<&str>, generation| {
            let mut side = Instance::new("fork", "/ws");
            let dir = std::path::Path::new("/ws");
            side.workspace_info = repo.map(|name| {
                crate::acp::mcp_rewrite::test_support::workspace_info(dir, &[(name, dir)])
            });
            let (slot, counter) = diff_base_slot(&mut side, repo.map(|_| 0));
            (*slot, *counter) = (base.map(str::to_string), generation);
            side
        };
        for (old, new) in [
            (None, Some("api")),
            (Some("api"), None),
            (Some("api"), Some("web")),
        ] {
            let planned = side(old, None, 0);
            let source = new.map(|_| "release");
            let kept = if old.and(new).is_some() {
                source
            } else {
                Some("main")
            };
            for (edit, generation, want) in [(Some("main"), 1, kept), (None, 0, source)] {
                let mut row = side(old, edit, generation);
                move_to_source(
                    &mut row,
                    &planned,
                    &side(new, source, 1),
                    &Default::default(),
                );

                let id = row.id.clone();
                let (_, base, actual) = unnamed_diff_base(&row).unwrap();
                assert_eq!(base.as_deref(), want, "{old:?} to {new:?}");
                let stale = apply_diff_base_update(&mut [row], &id, None, None, Some(generation));
                let expected = generation;
                let refused = DiffBaseUpdateError::GenerationMismatch { expected, actual };
                assert_eq!(stale, Err(refused), "{old:?} to {new:?}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refused_control_admission_answers_create_without_deadlocking_rollback() {
        use crate::server::test_support as support;
        use axum::extract::{Query, State};
        use axum::response::IntoResponse;
        use axum::Json;

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let app_dir = temp.path().join("x".repeat(96));
        std::fs::create_dir(&app_dir).unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&app_dir);
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let launcher: crate::acp::supervisor::Launcher = Arc::new(|_, _| {
            Box::pin(async {
                Err(crate::acp::acp_client::AcpError::Spawn(
                    "control admission must refuse before Native launch".into(),
                ))
            })
        });
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let body: crate::daemon::CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title": "refused-control", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }))
        .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::server::api::sessions::create_session(
                State(Arc::clone(&state)),
                Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
                None,
                None,
                None,
                axum::http::HeaderMap::new(),
                Ok(Json(body)),
            ),
        )
        .await
        .expect("refused control admission must complete rollback")
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        state.shutdown.cancel();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refused_sandbox_creation_releases_while_namespace_writer_is_queued() {
        use crate::acp::establishment::{insert_created_instance, AcpEstablishment};
        use crate::server::session_store::NativeSessionStore;
        use crate::server::test_support as support;
        use crate::session::{Instance, Storage, View};
        use std::time::{Duration, Instant};

        let home = crate::session::test_support::isolate_app_dir();
        let profile = "test";
        support::seed_instances_on_disk_for_test(profile, Vec::new());
        let storage = Storage::open_unwatched(profile).unwrap();
        let mut row = Instance::new("waiting on sandbox login", home.path().to_str().unwrap());
        row.source_profile = profile.into();
        row.runtime = View::Structured;
        let mut rows = Vec::new();
        insert_created_instance(&mut rows, &mut row, &storage).unwrap();
        let prepared = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        let attempt = Arc::new(row.finish_acp_creation(&storage, &prepared).unwrap());
        let generation = row.lifecycle_generation;
        let id = row.id.clone();
        let state = support::build_native_test_app_state(vec![row]).await;
        let store = {
            let state = state.clone();
            tokio::task::spawn_blocking(move || NativeSessionStore::open(state, profile, None))
                .await
                .unwrap()
                .unwrap()
        };
        let namespace = &state.profile_namespace;
        let guards = acquire_spawn_guards(
            &state.session_service,
            namespace,
            &id,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let writer = tokio::spawn(namespace.clone().write_owned());
        let deadline = Instant::now() + Duration::from_secs(5);
        while namespace.try_read().is_ok() {
            assert!(Instant::now() < deadline, "namespace writer never queued");
            tokio::task::yield_now().await;
        }
        let attempt_id = attempt.id;
        tokio::time::timeout(
            Duration::from_secs(5),
            release_refused_created_sandbox(Arc::new(store), Some(attempt), Some(generation)),
        )
        .await
        .expect("release must not reacquire the namespace behind its queued writer")
        .unwrap();
        let stored = storage.load().unwrap().remove(0);
        assert!(stored.ready_acp_creation());
        assert_eq!(
            stored
                .acp_establishment
                .as_ref()
                .and_then(AcpEstablishment::attempt)
                .map(|attempt| attempt.id),
            Some(attempt_id)
        );
        drop(guards);
        writer.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn stop_during_before_start_preserves_the_unissued_creation() {
        use crate::acp::establishment::{insert_created_instance, AcpEstablishment};
        use crate::acp::supervisor::{LaunchAdmission, ResumeKind};
        use crate::process::worker_registry::ResumeAuthority;
        use crate::server::sandbox_login::LaunchOrigin;
        use crate::server::session_store::NativeSessionStore;
        use crate::server::test_support as support;
        use crate::session::{test_support as session_support, Status, Storage, View};
        use axum::extract::{Path, State};
        use axum::response::IntoResponse;
        use std::time::Duration;

        let home = session_support::isolate_app_dir();
        let _auth = session_support::unset_claude_auth_routes();
        let (_runtime, _) = session_support::failing_container_runtime(home.path());
        let project = home.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let ready = home.path().join("hook-ready");
        let release = home.path().join("hook-release");
        let quote = crate::session::environment::shell_escape_script_word;
        crate::session::config::update_config(|config| {
            config.host_hooks.before_start = vec![format!(
                ": > {}; i=0; while [ ! -e {} ] && [ \"$i\" -lt 500 ]; do sleep 0.02; i=$((i + 1)); done; exit 3",
                quote(&ready.to_string_lossy()),
                quote(&release.to_string_lossy()),
            )];
        })
        .unwrap();

        let profile = "test";
        support::seed_instances_on_disk_for_test(profile, Vec::new());
        let storage = Storage::open_unwatched(profile).unwrap();
        let mut row = Instance::new("sandbox creation", project.to_str().unwrap());
        row.source_profile = profile.into();
        row.runtime = View::Structured;
        row.status = Status::Starting;
        session_support::sandbox_needing_login(home.path(), &mut row);
        insert_created_instance(&mut Vec::new(), &mut row, &storage).unwrap();
        let preparing = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        let original = Arc::new(row.finish_acp_creation(&storage, &preparing).unwrap());
        let id = row.id.clone();
        let state = support::build_native_test_app_state(vec![row.clone()]).await;
        let store = tokio::task::spawn_blocking({
            let state = state.clone();
            move || NativeSessionStore::open(state, profile, None)
        })
        .await
        .unwrap()
        .unwrap();
        let admission = LaunchAdmission {
            establishment: Some(original.clone()),
            native_scope: None,
            store: Arc::new(store),
            generation: row.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        };
        let reservation = state
            .acp_supervisor
            .begin_resume(&id, ResumeKind::spawn(false), ResumeAuthority::Explicit)
            .await
            .unwrap()
            .unwrap();
        let cancelled = reservation.cancellation().clone();
        let preflight = tokio::spawn({
            let service = state.session_service.clone();
            async move {
                let result = admit_created_sandbox(
                    &service,
                    &admission,
                    row,
                    reservation.lease(),
                    LaunchOrigin::Interactive,
                )
                .await;
                let id = reservation.lease().session_id().to_owned();
                drop(reservation);
                if result.is_none() {
                    settle_stopped_sandbox_creation(&service, &admission, &id).await;
                }
                result
            }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the before_start hook entered before Stop");
        let stop = tokio::spawn({
            let state = state.clone();
            let id = id.clone();
            async move {
                crate::server::api::sessions::stop_session(
                    State(state),
                    Path(id),
                    axum::body::Bytes::new(),
                )
                .await
                .into_response()
            }
        });
        tokio::time::timeout(Duration::from_secs(3), cancelled.cancelled())
            .await
            .expect("Stop cancelled the creation while the hook was waiting");
        let stopping = storage.load().unwrap().remove(0);
        let rebased = stopping
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap();
        assert_ne!(rebased.generation, original.generation);
        assert_eq!(rebased.generation, stopping.lifecycle_generation);
        assert!(original.same_source(rebased));

        std::fs::write(release, b"release").unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(3), preflight)
            .await
            .expect("cancelled preflight did not settle after Stop")
            .unwrap()
            .is_none());
        let response = tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .expect("Stop finished after the cancelled preflight released its reservation")
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.status, Status::Stopped);
        assert_eq!(stored.lifecycle_generation, stopping.lifecycle_generation);
        assert!(
            stored.ready_acp_creation(),
            "Stop must leave Retry available"
        );
        assert_eq!(
            stored
                .acp_establishment
                .as_ref()
                .and_then(AcpEstablishment::attempt)
                .unwrap()
                .id,
            original.id
        );
        assert!(!state.session_service.sandbox_login.is_held(&id));
        state.shutdown.cancel();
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
                created_from: Default::default(),
                plugin_create_idempotency: None,
                suggestion: None,
                pending_initial_turn: None,
                parent_session_id: None,
                acp_mode_id: None,
                requested_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: Some(tool.into()),
                agent_model: None,
                agent_effort: None,
                account_pinned: false,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_access: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                fork_parents: Vec::new(),
                session_id: None,
                progress: Some(progress.clone()),
                requested: None,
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
                created_from: Default::default(),
                plugin_create_idempotency: None,
                suggestion: None,
                session_id: None,
                pending_initial_turn: None,
                parent_session_id: None,
                mcp_access: None,
                acp_mode_id: None,
                requested_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: None,
                agent_model: None,
                agent_effort: None,
                account_pinned: false,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                fork_parents: Vec::new(),
                progress: None,
                requested: None,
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
            // Cancelled while the pulled image is inspected, so the pull itself reports success.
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
            let pull_release = root.path().join("pull-release");
            let pull_exited = root.path().join("pull-exited");
            let pull_answer = match pull {
                Some("finish") => format!(": > '{}'; exit 0", pull_exited.display()),
                Some("block") => format!(
                    "echo $$ > '{}'; i=0; until [ $i -ge 1200 ]; do sleep 0.05; i=$((i+1)); done; \
                     : > '{}'",
                    pulling.display(),
                    pull_exited.display()
                ),
                Some(answer) => answer.to_string(),
                None => "exit 0".to_string(),
            };
            let inspect_answer = match pull {
                Some("finish") => format!(
                    "[ -e '{}' ] || exit 0; : > '{}'; i=0; \
                     until [ -e '{}' ] || [ $i -ge 1200 ]; do sleep 0.05; i=$((i+1)); done; exit 0",
                    pull_exited.display(),
                    pulling.display(),
                    pull_release.display()
                ),
                _ => "exit 0".to_string(),
            };
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncase \"$*\" in\n\
                 'image inspect'*) {inspect_answer};;\n\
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
                created_from: Default::default(),
                plugin_create_idempotency: None,
                pending_initial_turn: None,
                parent_session_id: None,
                mcp_access: None,
                acp_mode_id: None,
                requested_mode_id: None,
                view: crate::session::View::Terminal,
                agent_name: None,
                agent_model: None,
                agent_effort: None,
                account_pinned: false,
                import_acp_session_id: None,
                import_binding: None,
                fork_seed: None,
                mcp_toggles: Default::default(),
                fork_workspace: None,
                fork_parents: Vec::new(),
                session_id: None,
                progress: Some(Arc::clone(&progress)),
                requested: None,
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
                    // The create gives up its place in the pull before the pull may succeed.
                    while runtime.running_pull_id("test-image").is_some() {
                        assert!(!create.is_finished(), "the create ended before its pull");
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    std::fs::write(&pull_release, "").unwrap();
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

    async fn create_structured(
        state: Arc<crate::server::AppState>,
        title: &str,
    ) -> axum::response::Response {
        use crate::server::api::sessions::{create_session, CreateSessionQuery};
        use axum::response::IntoResponse;
        let body = serde_json::from_value(serde_json::json!({
            "title": title, "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }))
        .unwrap();
        let query = axum::extract::Query(CreateSessionQuery { wait: None });
        let headers = axum::http::HeaderMap::new();
        let state = axum::extract::State(state);
        create_session(
            state,
            query,
            None,
            None,
            None,
            headers,
            Ok(axum::Json(body)),
        )
        .await
        .into_response()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn create_spawn_refuses_a_row_archived_while_the_hook_runs() {
        use crate::server::test_support as support;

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
        let create = tokio::spawn(create_structured(state.clone(), "created-4116"));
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
        let create = tokio::spawn(create_structured(state.clone(), "created-5212"));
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
}
