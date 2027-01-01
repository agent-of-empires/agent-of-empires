//! Backend conversion to wire responses and per-request config resolution.

use super::*;
use crate::session::config::FileRead as Fingerprint;
use crate::session::config::StructuredView;
use crate::session::projection::SessionProjection;
use crate::time::Timestamp;

/// Convert session facts without runtime snapshots.
#[cfg(test)]
pub(crate) fn session_response_from_instance(inst: &Instance) -> SessionResponse {
    let profile_config = std::cell::OnceCell::new();
    let load = || {
        profile_config.get_or_init(|| crate::session::resume_profile_config(&inst.source_profile))
    };
    let agents = crate::acp::AgentRegistry::with_defaults();
    let mut response = session_response_from_instance_with_plan(
        &agents,
        inst,
        None,
        crate::daemon::AcpWorkerState::Absent,
        (None, None),
        None,
    );
    response.context_resume = Some(context_resume_with(inst, load));
    // Only a plugin profile can be shadowed by a custom agent, so only then read the config.
    let key = agent_key(inst);
    if crate::acp::agent_profiles::resolve_undeclared(key).is_none() {
        response.agent_profile =
            crate::acp::agent_profiles::to_wire(&crate::acp::agent_profiles::client_profile(
                crate::plugin::registry(),
                &agents,
                key,
                load().session(),
            ));
    }
    response
}

/// Sets what the row's Group decides about the Hidden section, which the session itself doesn't hold.
pub(crate) fn overlay_hidden(
    session: &mut SessionResponse,
    profiles: &[crate::daemon::ProfileSnapshot],
) {
    session.hidden_group = profiles
        .iter()
        .find(|profile| profile.name == session.profile)
        .and_then(|profile| crate::session::hiding_group(&session.group_path, &profile.groups))
        .map(str::to_owned);
    session.hidden = crate::session::listed_in_hidden(
        session.hidden_at.is_some() || session.hidden_group.is_some(),
        session.archived_at.is_some(),
        session.trashed_at.is_some(),
    );
}

/// The providers a provider switch accepts for a structured `inst`: its agent picked as the
/// switch picks it, under `session`, its repository config over its profile's.
pub(super) fn acp_providers(
    registry: &crate::acp::AgentRegistry,
    inst: &Instance,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
) -> Vec<crate::daemon::AgentProviderInfo> {
    let agent = match inst.agent_name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => crate::acp::agent_registry::pick_acp_agent_name_with_default(
            registry,
            session,
            default_agent,
            &inst.tool,
            None,
        ),
    };
    crate::server::api::system::provider_infos(
        crate::plugin::agent_integration::session_agent_providers(&agent, None, session),
    )
}

/// The agent a row resolves its profile for: `agent_name`, else `tool`.
fn agent_key(inst: &Instance) -> &str {
    inst.agent_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(inst.tool.as_str())
}

/// Convert backend session facts with the request's plan and runtime snapshots.
pub(super) fn session_response_from_instance_with_plan(
    registry: &crate::acp::AgentRegistry,
    inst: &Instance,
    plan_summary: Option<PlanSummary>,
    acp_worker_state: crate::daemon::AcpWorkerState,
    (next_wakeup_at, next_wakeup_reason): (Option<String>, Option<String>),
    // `Some(description)` when the session has an armed `Monitor`, `None`
    // otherwise, mirroring `EventStore::latest_active_monitor`.
    active_monitor: Option<Option<String>>,
) -> SessionResponse {
    let (monitor_active, monitor_description) = match active_monitor {
        Some(description) => (true, description),
        None => (false, None),
    };
    let row = SessionProjection::new(inst, &inst.source_profile);
    // Same agent resolution as `acp_agent`; callers that hold the session config apply it
    // afterwards.
    let agent_profile_wire =
        crate::acp::agent_profiles::to_wire(&crate::acp::agent_profiles::client_profile(
            crate::plugin::registry(),
            registry,
            agent_key(inst),
            &crate::session::config::SessionConfig::default(),
        ));
    let timestamp = |value: Option<Timestamp>| value.map(|t| t.to_rfc3339());
    let status = if inst
        .lifecycle_reservation
        .as_ref()
        .is_some_and(|reservation| reservation.op == crate::session::LifecycleOperation::Purge)
    {
        Status::Deleting
    } else {
        row.status
    };
    let reported_initial_turn = inst.pending_initial_turn.as_ref().filter(|turn| {
        turn.error_code.as_deref()
            != Some(crate::server::session_service::DEFERRED_RATE_LIMIT_REPLAY)
    });
    SessionResponse {
        agent_launch_at: timestamp(inst.capture_started_at.map(Timestamp::from)),
        agent_pane: inst.agent_pane.clone(),
        auxiliary: inst.auxiliary.clone(),
        id: row.id.to_string(),
        idempotency_key: inst.idempotency_key.clone(),
        title: row.title.to_string(),
        project_path: row.project_path.to_string(),
        agent_session_id: inst.agent_session_id.clone(),
        parent_session_id: row.parent_session_id.map(str::to_string),
        artifact_dir: crate::session::artifacts::artifact_dir_path(&inst.id)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        group_path: row.group_path.to_string(),
        sort_index: inst.sort_index,
        tool: row.tool.to_string(),
        detect_as: inst.detect_as.clone(),
        agent_name: inst.agent_name.clone().filter(|name| *name != inst.tool),
        agent_mode: inst.agent_mode.clone(),
        command: row.command.to_string(),
        extra_args: inst.extra_args.clone(),
        status: status.wire_str().to_string(),
        // Only the Daemon's host can check the owner.
        lifecycle_reservation: inst.lifecycle_reservation.clone().map(|reservation| {
            crate::session::LifecycleReservation {
                owner: None,
                ..reservation
            }
        }),
        lifecycle_generation: inst.lifecycle_generation,
        sandbox_cleanup: inst
            .sandbox_cleanup
            .as_ref()
            .map(|record| record.projection(inst)),
        dormant: inst.is_shown_dormant(),
        idle_dormant_since: inst.idle_dormant_since.map(|t| t.to_rfc3339()),
        pane_dead_observed: inst.pane_dead_observed,
        yolo_mode: inst.yolo_mode,
        created_at: row.created_at.to_rfc3339(),
        last_accessed_at: timestamp(row.last_accessed_at),
        idle_entered_at: timestamp(row.idle_entered_at),
        last_idle_at: timestamp(row.last_idle_at),
        last_error: row.last_error.map(str::to_string),
        last_error_evidence: row.last_error_evidence,
        initial_prompt_error: reported_initial_turn.and_then(|turn| turn.error.clone()),
        initial_prompt_error_code: reported_initial_turn.and_then(|turn| turn.error_code.clone()),
        branch: row.worktree.map(|w| w.branch.clone()),
        main_repo_path: row.worktree.map(|w| w.main_repo_path.clone()),
        base_branch: row.worktree.and_then(|w| w.base_branch.clone()),
        base_branch_override: inst.base_branch_override.clone(),
        diff_base_generation: inst.diff_base_generation,
        worktree_created_at: inst
            .worktree_info
            .as_ref()
            .map(|w| w.created_at.to_rfc3339()),
        is_sandboxed: inst.is_sandboxed(),
        mcp_access: inst.mcp_access,
        mcp_links: inst.mcp_links.clone(),
        access_request: None,
        plugin_prompts: Vec::new(),
        sandbox_container_name: inst.sandbox_info.as_ref().map(|s| s.container_name.clone()),
        // Worktree and workspace creation refuse a path that is not a Repository.
        outside_repository: inst.worktree_info.is_none()
            && inst.workspace_info.is_none()
            && outside_repository_cached(&inst.project_path),
        scratch: inst.scratch,
        created_without_setup: inst.created_without_setup,
        urgent: inst.is_urgent(),
        pinned_at: timestamp(row.pinned_at),
        archived_at: timestamp(row.archived_at),
        ignored_at: timestamp(row.ignored_at),
        hidden_at: timestamp(row.hidden_at),
        hidden: crate::session::listed_in_hidden(
            row.hidden_at.is_some(),
            row.archived_at.is_some(),
            row.trashed_at.is_some(),
        ),
        hidden_group: None,
        snoozed_until: timestamp(row.active_snoozed_until),
        // Overlaid in list_sessions; single-session responses leave it out.
        unused_since: None,
        trashed_at: timestamp(row.trashed_at),
        trash_lifecycle_id: inst.trash_lifecycle_id.clone(),
        failed_purge_forced: inst.failed_purge_forced(),
        // Surface the marker; the web gates the visual on the
        // `session.unread_indicator` setting.
        unread: inst.unread,
        has_managed_worktree: row.has_managed_worktree(),
        has_cleanable_worktree: inst.has_managed_worktree_or_workspace(),
        has_worktree: inst.worktree_info.is_some() || inst.workspace_info.is_some(),
        // Overlaid per-profile in list_sessions; see the field doc.
        tie_workdir_to_name: false,
        // Overlaid in list_sessions; single-session responses stay inactive.
        smart_rename: crate::session::smart_rename::SmartRenameState::Inactive,
        // Overlaid in list_sessions; single-session responses stay false.
        default_name: false,
        has_terminal: inst.terminal_info.is_some(),
        profile: row.profile.to_string(),
        cleanup_defaults: CleanupDefaults {
            delete_worktree: true,
            delete_branch: false,
            delete_sandbox: true,
            delete_to_trash: true,
        },
        remote_owner: None,
        remote_owner_key: None,
        notify_on_waiting: inst.notify_on_waiting,
        notify_on_idle: inst.notify_on_idle,
        notify_on_error: inst.notify_on_error,
        view: inst.view,
        // Overlaid by callers, which resolve each profile's config once.
        context_resume: None,
        acp_worker_state,
        acp_worker_start: None,
        pending_approvals: Vec::new(),
        rate_limit: None,
        rate_limit_auto_resume: None,
        rate_limit_failover_to: None,
        rate_limit_pool_exhausted: None,
        queued_count: inst.queued_prompts.len(),
        // Overlaid in list_sessions; single-session responses omit it.
        queue_reason: None,
        // Registry ACP capability (built-in or plugin) resolves here. Custom agents depend
        // on profile config, which the list and create handlers overlay without a per-row read.
        acp_capable: {
            let resolved = inst
                .agent_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(inst.tool.as_str());
            registry.get(resolved).is_some()
        },
        acp_session_id: inst.acp_session_id.clone(),
        import_pending: inst.import_pending == Some(true),
        // Resolved like `acp_capable`: `agent_name` when non-empty, else
        // `tool`. This is the ACP registry key, so it matches the
        // `/api/acp/agents` names the switch-agent modal filters on (#2803).
        acp_agent: {
            let resolved = inst
                .agent_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(inst.tool.as_str());
            (!resolved.is_empty()).then(|| resolved.to_string())
        },
        acp_provider: inst.agent_provider.clone(),
        // Needs the session's config; callers that hold it apply `acp_providers`.
        acp_providers: Vec::new(),
        // Same rules as the create guard, so the web "Fork" action and server
        // acceptance cannot drift. list_sessions overlays custom agents.
        acp_can_fork: crate::session::fork::offers_structured_fork(
            registry,
            inst,
            &crate::session::config::SessionConfig::default(),
        ),
        structured_view_off: false,
        // Same agent resolution as `acp_agent` above; computed once here so
        // the web dashboard and native TUI stop mirroring the gate.
        // Config-free; the list overlay refines it from its cached config.
        keeps_context: crate::agents::acp_transcript_cli_resumable(
            registry,
            &inst.tool,
            &inst.effective_acp_agent_with(crate::session::config::SessionConfig::default),
        ),
        agent_profile: agent_profile_wire,
        // A session converted by `attach_project` (#3103) has a real
        // `workspace_info`, so both repos list here with no special case.
        workspace_repos: row
            .workspace_repos
            .iter()
            .map(|r| WorkspaceRepoSummary {
                name: r.name.clone(),
                source_path: r.source_path.clone(),
                branch: r.branch.clone(),
                worktree_path: r.worktree_path.clone(),
                main_repo_path: r.main_repo_path.clone(),
                managed_by_aoe: r.managed_by_aoe,
                branch_preexisting: r.branch_preexisting,
                base_branch: r.base_branch.clone(),
                base_branch_override: r.base_branch_override.clone(),
                diff_base_generation: r.diff_base_generation,
            })
            .collect(),
        workspace_dir: inst
            .workspace_info
            .as_ref()
            .map(|w| w.workspace_dir.clone()),
        workspace_branch: inst.workspace_info.as_ref().map(|w| w.branch.clone()),
        workspace_created_at: inst
            .workspace_info
            .as_ref()
            .map(|w| w.created_at.to_rfc3339()),
        workspace_cleanup_on_delete: inst.workspace_info.as_ref().map(|w| w.cleanup_on_delete),
        suggestion: inst.suggestion.as_ref().map(|origin| SessionSuggestion {
            provider_id: origin.provider_id.clone(),
            provider_name: crate::plugin::suggestions::provider_name(&origin.provider_id)
                .unwrap_or_else(|| origin.provider_id.clone()),
            id: origin.id.clone(),
            profile: origin.profile.clone(),
            source_url: origin.source_url.clone(),
        }),
        warnings: Vec::new(),
        plan_summary,
        next_wakeup_at,
        next_wakeup_reason,
        monitor_active,
        monitor_description,
        // Overlaid in list_sessions; single-session responses omit it.
        subagents: Vec::new(),
        subagents_total: 0,
    }
}

/// Clients poll the Session list every few seconds, so a probe is reused
/// briefly instead of opening every Working directory on each poll.
fn outside_repository_cached(path: &str) -> bool {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    const TTL: Duration = Duration::from_secs(30);
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);

    if let Some((at, outside)) = cache.lock().ok().and_then(|c| c.get(path).copied()) {
        if at.elapsed() < TTL {
            return outside;
        }
    }
    let outside = crate::git::is_outside_repository(std::path::Path::new(path));
    if let Ok(mut c) = cache.lock() {
        // Sweep on write so paths of deleted Sessions cannot accumulate.
        c.retain(|_, (at, _)| at.elapsed() < TTL);
        c.insert(path.to_string(), (Instant::now(), outside));
    }
    outside
}

/// Project a stored `Plan` into the lightweight `PlanSummary` shape the
/// sidebar consumes. Current step is the first non-Done entry; counts
/// reflect the persisted step state from the agent's last PlanUpdated.
pub(super) fn plan_summary_from_plan(plan: crate::acp::state::Plan) -> PlanSummary {
    use crate::acp::state::PlanStepStatus;
    let total = plan.steps.len() as u32;
    let completed = plan
        .steps
        .iter()
        .filter(|s| matches!(s.status, PlanStepStatus::Done))
        .count() as u32;
    let current_step_title = plan
        .steps
        .iter()
        .find(|s| !matches!(s.status, PlanStepStatus::Done))
        .map(|s| truncate_title(&s.title, 80));
    PlanSummary {
        current_step_title,
        completed,
        total,
    }
}

pub(super) fn truncate_title(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
pub(super) fn context_resume_for(inst: &Instance) -> ContextResumeAvailability {
    let mut resolved = None;
    context_resume_with(inst, || {
        resolved.insert(crate::session::resume_profile_config(&inst.source_profile))
    })
}

/// [`context_resume_for`] reading a terminal row's profile config from the
/// caller, which a projection resolves once per profile.
pub(super) fn context_resume_with<'a>(
    inst: &Instance,
    profile_config: impl FnOnce() -> &'a crate::session::ResumeProfileConfig,
) -> ContextResumeAvailability {
    if inst.is_structured() {
        return if inst.fork_pending.is_some() {
            ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::ForkPending,
            }
        } else if inst.acp_session_id.is_none() {
            ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::NoTarget,
            }
        } else {
            match inst.acp_load_session_capable {
                Some(true) => ContextResumeAvailability::Available,
                Some(false) => ContextResumeAvailability::Unavailable {
                    reason: ContextResumeUnavailableReason::AgentUnsupported,
                },
                None => ContextResumeAvailability::Indeterminate {
                    reason: ContextResumeIndeterminateReason::AgentHandshakeRequired,
                },
            }
        };
    }

    match inst.terminal_context_resume_cached_with(profile_config) {
        TerminalContextResume::Available => ContextResumeAvailability::Available,
        TerminalContextResume::RuntimeCheckRequired => ContextResumeAvailability::Indeterminate {
            reason: ContextResumeIndeterminateReason::RuntimeCheckRequired,
        },
        TerminalContextResume::NoTarget => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::NoTarget,
        },
        TerminalContextResume::AgentUnsupported => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::AgentUnsupported,
        },
        TerminalContextResume::SandboxUnsupported => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::SandboxUnsupported,
        },
        TerminalContextResume::CommandUnsupported => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::CommandUnsupported,
        },
        TerminalContextResume::ForcedFresh => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::ForcedFresh,
        },
        TerminalContextResume::InvalidTarget => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::InvalidTarget,
        },
        TerminalContextResume::ForkPending => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::ForkPending,
        },
        TerminalContextResume::PreviousFailure => ContextResumeAvailability::Unavailable {
            reason: ContextResumeUnavailableReason::PreviousFailure,
        },
    }
}

/// True iff this custom agent can run in structured view: it declares a valid
/// `agent_acp_cmd`, or it inherits a registry-backed base via
/// `agent_detect_as`. Built-in capability is handled separately in the
/// constructor, so this only covers the custom case.
pub(super) fn custom_agent_acp_capable(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    tool: &str,
) -> bool {
    session
        .agent_acp_cmd
        .get(tool)
        .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(tool, cmd).is_ok())
        || registry
            .inherited_base(tool, &session.agent_detect_as)
            .is_some()
}

/// Read `path` once per request, so an input many entries share costs one read.
fn fingerprint<'a>(
    seen: &'a mut HashMap<std::path::PathBuf, Fingerprint>,
    path: &std::path::Path,
) -> &'a Fingerprint {
    seen.entry(path.to_path_buf())
        .or_insert_with(|| crate::session::config::read_file(path))
}

/// [`fingerprint`] for the `.git` entry, which is compared by its bytes alone.
fn git_fingerprint<'a>(
    seen: &'a mut HashMap<std::path::PathBuf, Fingerprint>,
    path: &std::path::Path,
) -> &'a Fingerprint {
    seen.entry(path.to_path_buf())
        .or_insert_with(|| crate::session::config::read_file_bytes(path))
}

/// `(profile, repo config source)` config resolutions kept across requests. Each
/// request revalidates them against the bytes of their input files, so an edit
/// shows on the next publish. See #5665.
/// Never evicts: entries of purged sessions stay until restart, a few KB each.
#[derive(Default)]
pub(crate) struct SessionCfgStore {
    /// `project_path` to its repo config source, with the `.git`, gitdir and gitdir `config` it
    /// was discovered from.
    sources: HashMap<
        String,
        (
            (Fingerprint, Option<std::path::PathBuf>, Fingerprint),
            std::path::PathBuf,
        ),
    >,
    entries: HashMap<(String, std::path::PathBuf), StoredSessionCfg>,
    pub(crate) watch_sources: HashMap<String, std::path::PathBuf>,
}

struct StoredSessionCfg {
    /// Every file the resolve read, with the bytes it parsed.
    inputs: Vec<(std::path::PathBuf, Fingerprint)>,
    config: (SessionConfig, StructuredView, String),
}

/// One request's view of [`SessionCfgStore`], shared across the `list_sessions`
/// overlays so a repo-local override is read from disk once per unique pair
/// rather than once per row. See #2603.
pub(super) struct SessionCfgCache<'a> {
    store: &'a mut SessionCfgStore,
    seen: HashMap<std::path::PathBuf, Fingerprint>,
    checked: std::collections::HashSet<(String, std::path::PathBuf)>,
    default_profile: Option<String>,
    #[cfg(test)]
    pub(super) discoveries: usize,
    /// Where this cache reports its disk reads. The counter belongs to the
    /// request, not to the cache, so every cache the request opens adds to
    /// one total: splitting the shared cache per overlay then shows up as
    /// extra resolutions instead of hiding behind a second private tally.
    /// There is no counter-less constructor for the same reason.
    misses: &'a std::sync::atomic::AtomicUsize,
}

impl<'a> SessionCfgCache<'a> {
    pub(super) fn new(
        store: &'a mut SessionCfgStore,
        misses: &'a std::sync::atomic::AtomicUsize,
    ) -> Self {
        Self {
            store,
            seen: HashMap::new(),
            checked: std::collections::HashSet::new(),
            default_profile: None,
            #[cfg(test)]
            discoveries: 0,
            misses,
        }
    }

    /// Discovery can open the repo through libgit2, so it reruns only when `.git` changes.
    fn source(&mut self, project_path: &str) -> std::path::PathBuf {
        // The empty (scratch) path would probe the launch directory.
        if project_path.is_empty() {
            return std::path::PathBuf::new();
        }
        let project = std::path::Path::new(project_path);
        let git = git_fingerprint(&mut self.seen, &project.join(".git")).clone();
        // Resolve from the `.git` bytes just read, with its gitdir looked up afresh, so a
        // rewrite or a retargeted link is never missed. A linked worktree needs nothing more.
        let gitdir = git
            .content
            .as_ref()
            .ok()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|content| crate::git::GitWorktree::gitfile_target(project, content));
        if let Some(main_repo) = gitdir
            .as_deref()
            .and_then(crate::git::GitWorktree::find_main_repo_from_worktree_gitdir)
        {
            return main_repo;
        }
        // libgit2 cannot open a `.git` file pointing nowhere, so do not race it with a reread.
        let utf8 = |bytes: &std::sync::Arc<[u8]>| std::str::from_utf8(bytes).is_ok();
        if git.content.as_ref().is_ok_and(utf8) && gitdir.is_none() {
            return project.to_path_buf();
        }
        // `core.worktree` there moves the workdir.
        let config = fingerprint(
            &mut self.seen,
            &gitdir
                .clone()
                .unwrap_or_else(|| project.join(".git"))
                .join("config"),
        );
        let discovered_from = (git, gitdir, config.clone());
        if let Some((cached_from, source)) = self.store.sources.get(project_path) {
            if *cached_from == discovered_from {
                return source.clone();
            }
        }
        #[cfg(test)]
        {
            self.discoveries += 1;
        }
        // A failed discovery falls back uncached, so the next request retries it.
        let Some(source) =
            crate::session::config::repo_config::discover_repo_config_source(project)
        else {
            return project.to_path_buf();
        };
        self.store
            .sources
            .insert(project_path.to_string(), (discovered_from, source.clone()));
        source
    }

    /// Resolve `(profile, project_path)`, reading from disk only when an input changed.
    fn entry(
        &mut self,
        profile: &str,
        project_path: &str,
    ) -> &(SessionConfig, StructuredView, String) {
        // Resolving `""` would read the default profile's name from disk, past the fingerprints,
        // so key and resolve by the name itself.
        let profile = match profile {
            "" => self
                .default_profile
                .get_or_insert_with(|| crate::session::config::effective_profile(""))
                .clone(),
            named => named.to_string(),
        };
        let profile = profile.as_str();
        // Linked worktrees read their repo config from the main repo, so they share an entry.
        let key = (profile.to_string(), self.source(project_path));
        if !key.1.as_os_str().is_empty() {
            self.store
                .watch_sources
                .insert(project_path.to_owned(), key.1.clone());
        }
        if self.checked.insert(key.clone()) {
            let seen = &mut self.seen;
            let current = self.store.entries.get(&key).is_some_and(|stored| {
                stored
                    .inputs
                    .iter()
                    .all(|(path, bytes)| fingerprint(seen, path) == bytes)
            });
            if !current {
                self.misses
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Resolve from the fingerprinted bytes, so the stored config matches its inputs.
                let seen = std::cell::RefCell::new(seen);
                let inputs = std::cell::RefCell::new(Vec::new());
                let read = |path: &std::path::Path| {
                    let bytes = fingerprint(&mut seen.borrow_mut(), path).clone();
                    inputs
                        .borrow_mut()
                        .push((path.to_path_buf(), bytes.clone()));
                    bytes
                };
                let config =
                    crate::session::config::repo_config::resolve_config_with_repo_source_or_warn(
                        profile, &key.1, &read,
                    );
                self.store.entries.insert(
                    key.clone(),
                    StoredSessionCfg {
                        inputs: inputs.into_inner(),
                        config: (
                            config.session,
                            config.acp.structured_view,
                            config.acp.resolved_default_agent().to_string(),
                        ),
                    },
                );
            }
        }
        &self.store.entries[&key].config
    }

    pub(super) fn resolve(&mut self, profile: &str, project_path: &str) -> &SessionConfig {
        &self.entry(profile, project_path).0
    }

    pub(super) fn profile_config(
        &mut self,
        profile: &str,
        project_path: &str,
    ) -> (&SessionConfig, &str) {
        let config = self.entry(profile, project_path);
        (&config.0, &config.2)
    }

    pub(super) fn structured_view(&mut self, profile: &str, project_path: &str) -> StructuredView {
        self.entry(profile, project_path).1
    }
}

/// A profile's merged project registry. Canonical keys are built only when a session path
/// matches no entry verbatim; `load_merged` keeps entries unique by canonical key, so a
/// verbatim match is the entry the canonical match would pick.
struct ProfileRegistry {
    projects: Vec<crate::session::Project>,
    keys: Option<Vec<String>>,
    targets: HashMap<String, String>,
}

/// Per-request cache of each profile's merged project registry, so a per-project override
/// lookup (e.g. `smart_rename`) reads the registry once per profile per request rather than
/// once per session row.
pub(super) struct ProjectRegistryCache {
    by_profile: HashMap<String, ProfileRegistry>,
}

impl ProjectRegistryCache {
    pub(super) fn new() -> Self {
        Self {
            by_profile: HashMap::new(),
        }
    }

    fn find(&mut self, profile: &str, project_path: &str) -> Option<&crate::session::Project> {
        use crate::session::projects::{canonical_key, load_merged};
        let registry = self
            .by_profile
            .entry(profile.to_string())
            .or_insert_with(|| ProfileRegistry {
                projects: load_merged(profile).unwrap_or_default(),
                keys: None,
                targets: HashMap::new(),
            });
        if let Some(at) = registry
            .projects
            .iter()
            .position(|p| p.path == project_path)
        {
            return registry.projects.get(at);
        }
        let projects = &registry.projects;
        let keys = registry
            .keys
            .get_or_insert_with(|| projects.iter().map(|p| canonical_key(&p.path)).collect());
        let target = registry
            .targets
            .entry(project_path.to_string())
            .or_insert_with(|| canonical_key(project_path));
        let at = keys.iter().position(|key| key == target)?;
        projects.get(at)
    }

    /// Scratch sessions have no stable path to key a registry entry on, so their override lives
    /// on `session_cfg` (already resolved by the caller) instead of the project registry.
    pub(super) fn smart_rename_override(
        &mut self,
        profile: &str,
        scratch: bool,
        project_path: &str,
        session_cfg: &crate::session::config::SessionConfig,
    ) -> Option<bool> {
        if scratch {
            return session_cfg.scratch_smart_rename.as_override();
        }
        self.find(profile, project_path)
            .and_then(|p| p.overrides.smart_rename)
    }
}
