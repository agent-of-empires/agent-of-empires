//! Listing, recent projects, and workspace ordering endpoints.

use super::*;

/// A structured session's pending approvals that can still be settled. A pending nonce only
/// exists on a running worker, and spawn/attach sweep orphaned nonces out of the durable log,
/// so for any other worker the log's leftovers are phantoms the resolver can only 404 on.
pub(crate) fn settleable_approvals(
    state: &AppState,
    id: &str,
    worker: crate::daemon::AcpWorkerState,
) -> Vec<crate::acp::approvals::Approval> {
    if worker != crate::daemon::AcpWorkerState::Running {
        return Vec::new();
    }
    state.acp_event_store.pending_approval_requests(id)
}

#[derive(serde::Serialize)]
pub struct RecentProjectsResponse {
    pub projects: Vec<crate::session::RecentProjectEntry>,
}

/// Persisted recent projects for the new-session wizard, newest first.
/// Read-time pruning drops entries whose directory no longer exists; the
/// stored file (capped at write time) is left untouched, so a GET stays
/// side-effect free.
pub async fn get_recent_projects() -> Json<RecentProjectsResponse> {
    let projects = crate::session::load_recent_projects()
        .unwrap_or_else(|e| {
            tracing::warn!(target: "http.api.sessions", "failed to load recent projects: {e}");
            Vec::new()
        })
        .into_iter()
        .filter(|p| std::path::Path::new(&p.path).is_dir())
        .collect();
    Json(RecentProjectsResponse { projects })
}

#[cfg(test)]
pub(crate) async fn project_sessions(
    state: &Arc<AppState>,
    worker_states: &HashMap<String, crate::acp::supervisor::WorkerSnapshot>,
    queue_controls: &HashMap<String, crate::acp::state::AcpState>,
) -> anyhow::Result<Vec<SessionResponse>> {
    let recovery = state
        .session_service
        .recovery_snapshots(!state.read_only && !state.cityhall_mode)
        .await?;
    project_sessions_with_recovery(state, worker_states, queue_controls, &recovery).await
}
pub(crate) async fn queue_control_states(
    state: &Arc<AppState>,
) -> HashMap<String, crate::acp::state::AcpState> {
    let ids: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| {
            row.is_structured()
                && !row.is_archived()
                && !row.is_trashed()
                && !row.queued_prompts.is_empty()
        })
        .map(|row| row.id.clone())
        .collect();
    // Publication shares one lane across sessions. A backlog of contended rows
    // must not consume a fresh lock-wait budget for each row.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
    let mut controls = HashMap::with_capacity(ids.len());
    for id in ids {
        let control = match state
            .session_service
            .fold_queue_control_state(&id, deadline)
            .await
        {
            Ok(control) => control,
            Err(error) => {
                tracing::warn!(target: "http.api.sessions", session = %id, %error,
                    "could not read session queue control state");
                None
            }
        };
        // Unknown queue state must not look idle. This fallback is only for display.
        let control = control.unwrap_or_else(|| crate::acp::state::AcpState {
            turn_active: true,
            ..Default::default()
        });
        controls.insert(id, control);
    }
    controls
}

/// Project from worker, queue and recovery state sampled before publication exclusion.
pub(crate) async fn project_sessions_with_recovery(
    state: &Arc<AppState>,
    worker_states: &HashMap<String, crate::acp::supervisor::WorkerSnapshot>,
    queue_controls: &HashMap<String, crate::acp::state::AcpState>,
    recovery: &HashMap<String, crate::server::session_service::RecoverySnapshot>,
) -> anyhow::Result<Vec<SessionResponse>> {
    let instances = state.instances.read().await;
    // Every positional overlay shares this filtered view.
    let scoped_instances: Vec<&Instance> = instances
        .iter()
        // CityHall cannot expose terminal sessions.
        .filter(|inst| !state.cityhall_mode || inst.is_structured())
        .collect();
    let pinned = crate::session::pinned_workspaces(instances.iter());
    let mut resume_configs: std::collections::HashMap<String, crate::session::ResumeProfileConfig> =
        std::collections::HashMap::new();
    let acp_registry = crate::acp::AgentRegistry::with_defaults();
    let mut sessions: Vec<SessionResponse> = scoped_instances
        .iter()
        .copied()
        .map(|inst| {
            let plan_summary = if inst.is_structured() {
                state
                    .acp_event_store
                    .latest_plan(&inst.id)
                    .map(plan_summary_from_plan)
            } else {
                None
            };
            // An archived session is sunk, so its wakeup/monitor badge is
            // meaningless and the per-poll SQLite lookups are skipped.
            // latest_plan stays ungated: a collapsed archived row may still
            // show a plan summary.
            let structured_live = inst.is_structured() && !inst.is_archived() && !inst.is_trashed();
            let (next_wakeup_at, next_wakeup_reason) = if structured_live {
                match state.acp_event_store.latest_pending_wakeup(&inst.id) {
                    Some((at, reason)) => (Some(at.to_rfc3339()), reason),
                    None => (None, None),
                }
            } else {
                (None, None)
            };
            let active_monitor = if structured_live {
                state.acp_event_store.latest_active_monitor(&inst.id)
            } else {
                None
            };
            let worker = worker_states.get(&inst.id);
            let acp_worker_state = worker
                .map(|worker| worker.state)
                .unwrap_or(crate::daemon::AcpWorkerState::Absent);
            let native_parent_id = worker.and_then(|worker| worker.native_session_id.as_deref());
            let mut session = session_response_from_instance_with_plan(
                &acp_registry,
                inst,
                plan_summary,
                acp_worker_state,
                (next_wakeup_at, next_wakeup_reason),
                active_monitor,
            );
            session.acp_worker_start = worker.and_then(|worker| worker.start.clone());
            let unused_since = state.unused.since(inst, &pinned);
            session.unused_since = unused_since.map(|at| at.to_rfc3339());
            session.access_request = state.access_requests.get(&inst.id).map(Box::new);
            session.plugin_prompts = state.plugin_prompts.for_session(&inst.id);
            // Archived and trashed rows render stopped; skip the resume check.
            if !inst.is_archived() && !inst.is_trashed() {
                session.context_resume = Some(context_resume_with(inst, || {
                    resume_configs
                        .entry(inst.source_profile.clone())
                        .or_insert_with(|| {
                            crate::session::resume_profile_config(&inst.source_profile)
                        })
                }));
            }
            if let Some(snapshot) = recovery
                .get(&inst.id)
                .filter(|snapshot| snapshot.matches(inst))
            {
                session.recovery = snapshot.recovery.clone();
                if snapshot.context_resume_available {
                    session.context_resume = Some(ContextResumeAvailability::Available);
                }
                if let Some(recovery) = &session.recovery {
                    session.last_error = Some(recovery.diagnostic.clone());
                    session.last_error_evidence = recovery.evidence;
                    if recovery.actions.restart_same {
                        session.context_resume = Some(ContextResumeAvailability::Available);
                    }
                }
            }
            if structured_live {
                // Only a running worker's live native identity can own active children.
                if let (crate::daemon::AcpWorkerState::Running, Some(native_parent_id)) =
                    (acp_worker_state, native_parent_id)
                {
                    let mut active = state
                        .acp_event_store
                        .active_subagents(&inst.id, native_parent_id);
                    session.subagents_total = active.len();
                    session.subagents = active
                        .split_off(active.len().saturating_sub(5))
                        .into_iter()
                        .map(|child| SubagentSummary {
                            title: child
                                .title
                                .or(child.description)
                                .unwrap_or_else(|| "Subagent".into()),
                            id: child.session_id,
                            state: child.state.wire_str().into(),
                        })
                        .collect();
                }
                session.pending_approvals = settleable_approvals(state, &inst.id, acp_worker_state)
                    .into_iter()
                    .map(|approval| PendingApproval {
                        nonce: approval.nonce.0,
                        target: crate::acp::approvals::summarize_target(
                            &approval.tool_call.kind,
                            &approval.tool_call.args_preview,
                        ),
                        tool_name: approval.tool_call.name,
                        destructive: approval.destructive,
                        choice: approval.choice,
                        accepted_decision: None,
                        retry: false,
                    })
                    .collect();
            } else if !inst.is_archived() && !inst.is_trashed() {
                session.pending_approvals =
                    crate::server::api::acp::pane_published_approval(inst, &state.pane_approvals)
                        .into_iter()
                        .collect();
            }
            session
        })
        .collect();

    // Share resolved config between the ACP-capability and smart-rename
    // overlays, halving disk reads when a profile/project pair repeats in the
    // 3s sidebar poll (#2603). Monotonic, so the delta below is this request's
    // own count and no reset can race a concurrent request.
    let misses_before = state
        .list_sessions_resolver_misses
        .load(std::sync::atomic::Ordering::Relaxed);
    let mut session_cfg_store = state.session_cfg_store.lock().await;
    let mut session_cfg_cache =
        SessionCfgCache::new(&mut session_cfg_store, &state.list_sessions_resolver_misses);
    let mut project_override_cache = ProjectRegistryCache::new();
    let pinned_executions = state
        .acp_supervisor
        .pinned_executions(
            scoped_instances
                .iter()
                .filter(|inst| inst.is_structured())
                .map(|inst| inst.id.clone())
                .collect(),
        )
        .await;

    // Overlay custom-agent ACP and fork capability; built-ins were resolved in
    // the constructor. Distinct `(profile, project_path)` pairs resolve once via
    // the shared cache.
    for (resp, inst) in sessions.iter_mut().zip(scoped_instances.iter().copied()) {
        // The key the constructor resolved built-ins with: `agent_name`, else `tool`.
        let agent_key = inst
            .agent_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&inst.tool);
        let needs_identity = resp
            .acp_agent
            .as_deref()
            .is_some_and(|agent| inst.needs_execution_identity(&acp_registry, agent));
        // Config can replace any adapter but a built-in one, so it decides both ways.
        let configured_fork = inst.is_structured() && acp_registry.builtin_row(agent_key).is_none();
        if !resp.acp_capable || needs_identity || configured_fork {
            let cfg = session_cfg_cache.resolve(
                &inst.source_profile,
                &inst.repo_config_path().to_string_lossy(),
            );
            if !resp.acp_capable {
                resp.acp_capable = custom_agent_acp_capable(&acp_registry, cfg, agent_key);
            }
            resp.acp_can_fork =
                crate::session::fork::offers_structured_fork(&acp_registry, inst, cfg);
            resp.keeps_context = inst.acp_transcript_cli_resumable_with(
                &acp_registry,
                &inst.effective_acp_agent_with(|| cfg),
                cfg,
            );
        }
        // The solo commands of the agent that classifies this session's prompts, resolved as the
        // queue and publication resolve it, so a custom agent's declared reset is advertised.
        if inst.is_structured() {
            use crate::acp::supervisor::SessionAgent;
            let config_path = inst.repo_config_path().to_string_lossy();
            if let Some(recorded) = resp.acp_agent.as_deref() {
                if let Some(pin) = pinned_executions.get(&inst.id) {
                    let (agent, shown) = match &pin.execution.presentation {
                        Some(presentation) => (
                            presentation.agent.as_str(),
                            presentation.display_name.as_str(),
                        ),
                        // Older records cannot prove a wrapper's historical identity.
                        None => (
                            pin.agent.as_str(),
                            pin.execution
                                .launched
                                .as_ref()
                                .and_then(|launched| launched.display_name())
                                .unwrap_or(&pin.agent),
                        ),
                    };
                    resp.acp_agent_display_name = Some(shown.to_string());
                    resp.acp_worker_agent = (agent != recorded).then(|| agent.to_string());
                } else {
                    resp.acp_agent_display_name = Some(
                        acp_registry
                            .display_name(
                                recorded,
                                session_cfg_cache.resolve(&inst.source_profile, &config_path),
                            )
                            .to_string(),
                    );
                }
            }
            let agent = match pinned_executions.get(&inst.id) {
                Some(pin) => SessionAgent::Worker(pin.agent.clone()),
                None => SessionAgent::Next {
                    tool: inst.tool.clone(),
                    explicit: inst.agent_name.clone(),
                },
            };
            let undeclared = match &agent {
                SessionAgent::Worker(key) if acp_registry.builtin_row(key).is_some() => {
                    crate::acp::agent_profiles::resolve_undeclared(key)
                }
                _ => None,
            };
            let profile = match undeclared {
                Some(profile) => profile,
                None => {
                    let (session_cfg, default_agent) =
                        session_cfg_cache.profile_config(&inst.source_profile, &inst.project_path);
                    let key = agent
                        .classify_with(&acp_registry, session_cfg, default_agent)
                        .agent;
                    crate::acp::agent_profiles::client_profile(
                        crate::plugin::registry(),
                        &acp_registry,
                        &key,
                        session_cfg,
                    )
                }
            };
            // A live worker executes what it was pinned with, under a custom agent's live alias.
            let profile = match pinned_executions.get(&inst.id) {
                Some(pin) => {
                    let mut pinned = (*profile).clone();
                    pinned.execution = if crate::acp::agent_profiles::is_builtin(&pin.agent) {
                        pin.execution.clone()
                    } else {
                        let (session_cfg, _) = session_cfg_cache
                            .profile_config(&inst.source_profile, &inst.project_path);
                        crate::acp::agent_profiles::live_execution(
                            pin.execution.clone(),
                            session_cfg,
                            &pin.agent,
                        )
                    };
                    std::sync::Arc::new(pinned)
                }
                None => profile,
            };
            resp.agent_profile = crate::acp::agent_profiles::to_wire(&profile);
        } else if crate::acp::agent_profiles::resolve_undeclared(agent_key).is_none() {
            // A terminal row's tool a plugin declares: a custom agent of that name shadows it.
            let (session_cfg, _) =
                session_cfg_cache.profile_config(&inst.source_profile, &inst.project_path);
            let profile = crate::acp::agent_profiles::client_profile(
                crate::plugin::registry(),
                &acp_registry,
                agent_key,
                session_cfg,
            );
            resp.agent_profile = crate::acp::agent_profiles::to_wire(&profile);
        }
        // Only a terminal session that could switch needs the setting resolved.
        if resp.acp_capable && !inst.is_structured() {
            resp.structured_view_off = !session_cfg_cache
                .structured_view(
                    &inst.source_profile,
                    &inst.repo_config_path().to_string_lossy(),
                )
                .is_offered();
        }
    }

    // Resolve per-profile cleanup defaults with a TTL cache on AppState
    let cache = {
        let guard = state.cleanup_defaults_cache.read().await;
        if guard.stale() {
            None
        } else {
            Some(guard.entries.clone())
        }
    };

    let defaults_map = if let Some(cached) = cache {
        cached
    } else {
        use std::collections::HashMap;
        let mut fresh: HashMap<String, CleanupDefaults> = HashMap::new();
        for session in &sessions {
            fresh.entry(session.profile.clone()).or_insert_with(|| {
                let cfg = crate::session::config::profile_config::resolve_config_or_warn(
                    &session.profile,
                );
                CleanupDefaults {
                    delete_worktree: cfg.worktree.auto_cleanup,
                    delete_branch: cfg.worktree.should_delete_branch_on_cleanup(),
                    delete_sandbox: cfg.sandbox.auto_cleanup,
                    delete_to_trash: cfg.session.delete_to_trash,
                }
            });
        }
        *state.cleanup_defaults_cache.write().await = crate::server::CleanupDefaultsCache {
            refreshed_at: std::time::Instant::now(),
            entries: fresh.clone(),
        };
        fresh
    };

    // Overlay the per-profile tie setting (#1927) so the sidebar can collapse
    // the standalone workdir action. Resolved once per distinct profile.
    {
        use std::collections::HashMap;
        let mut tie_cache: HashMap<String, bool> = HashMap::new();
        for session in &mut sessions {
            if !session.has_managed_worktree {
                continue;
            }
            let tied = *tie_cache.entry(session.profile.clone()).or_insert_with(|| {
                crate::session::config::profile_config::resolve_config_or_warn(&session.profile)
                    .session
                    .tie_workdir_to_name
            });
            session.tie_workdir_to_name = tied;
        }
    }

    // Snapshot canonical quota probes before releasing the registry read lock.
    let park_probes: Vec<(usize, String, String, Option<crate::session::Instance>)> = sessions
        .iter()
        .zip(scoped_instances.iter().copied())
        .enumerate()
        .filter(|(_, (_, inst))| inst.is_structured() && !inst.is_archived() && !inst.is_trashed())
        .map(|(i, (resp, inst))| {
            (
                i,
                inst.id.clone(),
                inst.source_profile.clone(),
                (resp.acp_worker_state != crate::daemon::AcpWorkerState::Running)
                    .then(|| inst.clone()),
            )
        })
        .collect();

    // Overlay the smart-rename indicator. `Running` comes from the live
    // in-flight set, `Pending` from the shared eligibility predicate, so the
    // indicator cannot drift from the runtime gate.
    {
        use crate::session::smart_rename::{
            check_eligible_with_declarations, resolve_smart_rename_config, SmartRenameState,
        };
        use std::collections::HashSet;
        let inflight: HashSet<String> = state
            .smart_rename_inflight
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let attempted: HashSet<String> = state
            .smart_rename_attempted
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for (resp, inst) in sessions.iter_mut().zip(scoped_instances.iter().copied()) {
            resp.default_name = crate::session::civilizations::is_default_civ_name(&inst.title);
            if inflight.contains(&inst.id) {
                resp.smart_rename = SmartRenameState::Running;
                continue;
            }
            // A session whose one-shot already ran, and failed since the name
            // is still default, will not retry, so it is not pending either.
            if attempted.contains(&inst.id) {
                continue;
            }
            let session_cfg = session_cfg_cache.resolve(
                &inst.source_profile,
                &inst.repo_config_path().to_string_lossy(),
            );
            let smart_rename_override = project_override_cache.smart_rename_override(
                &inst.source_profile,
                inst.scratch,
                inst.repo_path(),
                session_cfg,
            );
            let cfg = resolve_smart_rename_config(session_cfg, smart_rename_override);
            let eligible = check_eligible_with_declarations(
                inst.is_structured(),
                cfg.setting_on,
                false,
                &inst.title,
                &inst.tool,
                cfg.rename_agent,
                inst.is_sandboxed(),
                &inst.command,
                session_cfg,
            )
            .is_ok();
            if eligible {
                resp.smart_rename = SmartRenameState::Pending;
            }
        }
    }

    drop(session_cfg_store);
    // Both overlays have run, so the count is final for this request.
    let resolver_misses = state
        .list_sessions_resolver_misses
        .load(std::sync::atomic::Ordering::Relaxed)
        .saturating_sub(misses_before);
    tracing::trace!(
        target: "http.api.sessions",
        rows = sessions.len(),
        resolver_misses,
        "list_sessions resolved session config once per unique profile/project pair"
    );

    // Sessions whose daemon queue holds messages, with what decides why it waits.
    let queue_probes: Vec<(usize, String, String, bool)> = scoped_instances
        .iter()
        .enumerate()
        .filter(|(_, inst)| inst.is_structured() && !inst.is_archived() && !inst.is_trashed())
        .filter_map(|(i, inst)| {
            let first = inst.queued_prompts.first()?;
            Some((
                i,
                inst.id.clone(),
                first.text.clone(),
                inst.is_idle_dormant(),
            ))
        })
        .collect();

    // The park probe touches config files and SQLite, so it runs with the
    // session registry unlocked rather than holding writers behind it.
    drop(scoped_instances);
    drop(instances);
    if !park_probes.is_empty() {
        let store = Arc::clone(&state.acp_event_store);
        let overlays = tokio::task::spawn_blocking(move || {
            use std::collections::HashMap;
            let mut config_cache: HashMap<
                String,
                (bool, crate::server::acp_reconciler::FailoverSettings),
            > = HashMap::new();
            park_probes
                .into_iter()
                .map(|(i, id, profile, workerless)| {
                    use crate::acp::event_store::ControlKnowledge::{Indeterminate, Known};
                    let (auto_resume, failover) =
                        config_cache.entry(profile.clone()).or_insert_with(|| {
                            let cfg = crate::session::resolve_config_or_warn(&profile);
                            (
                                cfg.acp.rate_limit_auto_resume,
                                crate::server::acp_reconciler::FailoverSettings::of(&cfg),
                            )
                        });
                    let probe = || -> anyhow::Result<_> {
                        let park = match store.rate_limit_park(&id)? {
                            Known(park) => park,
                            Indeterminate => return Ok((false, None, None, None)),
                        };
                        let (failover_to, exhausted) = match (workerless.as_ref(), park.as_ref()) {
                            (Some(row), Some(park)) => {
                                match store.rate_limit_redelivery_streak(&id)? {
                                    Known(streak) => {
                                        let target = crate::server::acp_reconciler::failover_target(
                                            row, failover, park, streak, &store,
                                        );
                                        let exhausted = if target.is_none() {
                                            crate::server::acp_reconciler::pool_exhausted(
                                                row, failover, &store,
                                            )
                                        } else {
                                            None
                                        };
                                        (target, exhausted)
                                    }
                                    Indeterminate => (None, None),
                                }
                            }
                            _ => (None, None),
                        };
                        let park = park.map(|park| {
                            park.info
                                .unwrap_or_else(crate::acp::state::RateLimitInfo::undated)
                        });
                        Ok((true, park, failover_to, exhausted))
                    };
                    let (known, park, failover_to, exhausted) = probe().unwrap_or_else(|error| {
                        tracing::warn!(target: "http.api.sessions", session = %id, %error,
                            "could not read session quota state");
                        (false, None, None, None)
                    });
                    (i, *auto_resume, known, park, failover_to, exhausted)
                })
                .collect::<Vec<_>>()
        })
        .await?;
        for (i, auto_resume, known, park, failover_to, exhausted) in overlays {
            sessions[i].rate_limit_auto_resume = Some(auto_resume);
            sessions[i].rate_limit_known = Some(known);
            sessions[i].rate_limit = park;
            sessions[i].rate_limit_failover_to = failover_to;
            sessions[i].rate_limit_pool_exhausted = exhausted;
        }
    }

    // The park overlay completes the pre-publication queue-state snapshot.
    for (i, id, first, idle_dormant) in queue_probes {
        use crate::daemon::AcpWorkerState::{Resuming, Running};
        let worker = crate::acp::dispatch::WorkerLiveness {
            running: matches!(sessions[i].acp_worker_state, Resuming | Running),
            idle_dormant,
            rate_limit_parked: sessions[i].rate_limit.is_some(),
        };
        let Some(control) = queue_controls.get(&id) else {
            continue;
        };
        // The structured row's profile carries the aliases its prompts execute with.
        let solo = crate::acp::agent_profiles::wire_is_solo(&sessions[i].agent_profile, &first);
        sessions[i].queue_reason = crate::acp::dispatch::queue_hold(control, worker, solo);
    }

    // Resolve remote owners with a permanent cache on AppState
    {
        let cache = state.remote_owner_cache.read().await;
        for session in &mut sessions {
            if let Some(defaults) = defaults_map.get(&session.profile) {
                session.cleanup_defaults = defaults.clone();
            }
            let repo_path = session
                .main_repo_path
                .as_deref()
                .unwrap_or(&session.project_path);
            if let Some(resolved) = cache.get(repo_path) {
                session.remote_owner = resolved.as_ref().map(|(owner, _)| owner.clone());
                session.remote_owner_key = resolved.as_ref().map(|(_, key)| key.clone());
            }
        }
    }

    // Fill any uncached repo paths
    let uncached: Vec<String> = sessions
        .iter()
        .filter(|s| s.remote_owner.is_none())
        .map(|s| {
            s.main_repo_path
                .clone()
                .unwrap_or_else(|| s.project_path.clone())
        })
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    if !uncached.is_empty() {
        let mut cache = state.remote_owner_cache.write().await;
        for path in &uncached {
            if !cache.contains_key(path.as_str()) {
                let resolved = crate::git::get_remote_owner_with_key(std::path::Path::new(path));
                cache.insert(path.clone(), resolved);
            }
        }
        for session in &mut sessions {
            let repo_path = session
                .main_repo_path
                .as_deref()
                .unwrap_or(&session.project_path);
            if session.remote_owner.is_none() {
                if let Some(resolved) = cache.get(repo_path) {
                    session.remote_owner = resolved.as_ref().map(|(owner, _)| owner.clone());
                    session.remote_owner_key = resolved.as_ref().map(|(_, key)| key.clone());
                }
            }
        }
    }

    Ok(sessions)
}

#[derive(Default)]
pub(crate) struct SessionFilter {
    pub scope: Option<crate::session::SessionScope>,
    pub group: Option<String>,
    pub children_of: Option<String>,
    /// `(profile, id)` pairs a row must match, so a session that moved profile since they were
    /// read does not pass on its id alone.
    pub ids: Option<std::collections::BTreeSet<(String, String)>>,
    pub profile: Option<String>,
}

impl SessionFilter {
    fn matches(&self, row: &SessionResponse) -> bool {
        self.profile
            .as_deref()
            .is_none_or(|profile| row.profile == profile)
            && crate::session::SessionScope::matches(
                self.scope,
                row.archived_at.is_some(),
                row.trashed_at.is_some(),
            )
            && self.group.as_deref().is_none_or(|group| {
                row.group_path == group
                    || row
                        .group_path
                        .strip_prefix(group)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            && self
                .children_of
                .as_deref()
                .is_none_or(|parent| row.parent_session_id.as_deref() == Some(parent))
            && self
                .ids
                .as_ref()
                .is_none_or(|ids| ids.contains(&(row.profile.clone(), row.id.clone())))
    }
}

struct ScopedSessions<'a> {
    rows: &'a [SessionResponse],
    filter: &'a SessionFilter,
    /// The confined caller: other rows hide their pending request, links and suggestion source.
    owner: Option<&'a str>,
}

impl serde::Serialize for ScopedSessions<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.rows
                .iter()
                .filter(|row| self.filter.matches(row))
                .map(|row| ScopedRow {
                    row,
                    owner: self.owner,
                }),
        )
    }
}

struct ScopedRow<'a> {
    row: &'a SessionResponse,
    owner: Option<&'a str>,
}

impl serde::Serialize for ScopedRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.owner {
            Some(owner) => confined_row(self.row, owner).serialize(serializer),
            None => self.row.serialize(serializer),
        }
    }
}

/// `row` as the confined caller `owner` may see it. Account limits are recorded by every session
/// on the account, so the pool state is hidden on its own row too.
pub(crate) fn confined_row<'a>(
    row: &'a SessionResponse,
    owner: &str,
) -> std::borrow::Cow<'a, SessionResponse> {
    let mut shown = std::borrow::Cow::Borrowed(row);
    if row.rate_limit_pool_exhausted.is_some() {
        shown.to_mut().rate_limit_pool_exhausted = None;
    }
    if owner != row.id
        && (row.access_request.is_some() || !row.mcp_links.is_empty() || row.suggestion.is_some())
    {
        let shown = shown.to_mut();
        shown.access_request = None;
        shown.mcp_links.clear();
        shown.suggestion = None;
    }
    shown
}

/// Each profile's Group paths in `groups.json` order, the Custom order of its Group headers.
struct GroupOrder<'a>(&'a [crate::daemon::ProfileSnapshot]);

impl serde::Serialize for GroupOrder<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|profile| {
            (
                &profile.name,
                profile
                    .groups
                    .iter()
                    .map(|group| &group.path)
                    .collect::<Vec<_>>(),
            )
        }))
    }
}

/// Each profile's hidden Groups with no hidden Group above them, empty ones included, so a Client
/// can offer to unhide a Group that has no row left.
fn hidden_groups(
    profiles: &[crate::daemon::ProfileSnapshot],
) -> std::collections::BTreeMap<&str, Vec<&str>> {
    profiles
        .iter()
        .map(|profile| {
            let paths = profile.groups.iter().map(|group| group.path.as_str());
            let topmost =
                |path: &&str| crate::session::hiding_group(path, &profile.groups) == Some(*path);
            (
                profile.name.as_str(),
                paths.filter(topmost).collect::<Vec<_>>(),
            )
        })
        .filter(|(_, hidden)| !hidden.is_empty())
        .collect()
}

pub(crate) struct SessionsView {
    snapshot: Arc<crate::server::runtime::PublishedSnapshot>,
    filter: SessionFilter,
    confined: bool,
    owner: Option<String>,
}

impl SessionsView {
    /// Drops everything in the envelope that describes sessions beyond the filtered rows: the
    /// workspace, repository and group orders, the hidden groups and the trashed count cover every
    /// session. Rows other than `caller`'s own hide their pending request, links and suggestion
    /// source, which name sessions, search keywords or records the caller may not see.
    pub(crate) fn confined(mut self, caller: String) -> Self {
        self.confined = true;
        self.owner = Some(caller);
        self
    }
}

impl serde::Serialize for SessionsView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Envelope<'a> {
            sessions: ScopedSessions<'a>,
            workspace_ordering: &'a [String],
            repository_order: &'a [String],
            sidebar_view: &'a crate::session::config::SidebarView,
            group_order: GroupOrder<'a>,
            hidden_groups: std::collections::BTreeMap<&'a str, Vec<&'a str>>,
            trashed_count: usize,
            incomplete: bool,
        }
        let rows = &self.snapshot.value.contents.sessions;
        let contents = &self.snapshot.value.contents;
        let (workspace_ordering, repository_order, profiles): (&[String], &[String], &[_]) =
            if self.confined {
                (&[], &[], &[])
            } else {
                (
                    &contents.workspace_ordering,
                    &contents.repository_order,
                    &contents.profiles,
                )
            };
        Envelope {
            sessions: ScopedSessions {
                rows,
                filter: &self.filter,
                owner: self.owner.as_deref(),
            },
            workspace_ordering,
            repository_order,
            sidebar_view: &self.snapshot.value.contents.sidebar_view,
            group_order: GroupOrder(profiles),
            hidden_groups: hidden_groups(profiles),
            trashed_count: if self.confined {
                0
            } else {
                rows.iter().filter(|row| row.trashed_at.is_some()).count()
            },
            incomplete: contents.health != crate::daemon::RuntimeHealth::Healthy,
        }
        .serialize(serializer)
    }
}

impl schemars::JsonSchema for SessionsView {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        <crate::daemon::SessionsEnvelope as schemars::JsonSchema>::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <crate::daemon::SessionsEnvelope as schemars::JsonSchema>::json_schema(generator)
    }
}

pub(crate) async fn list_sessions_envelope(
    state: &Arc<AppState>,
    filter: SessionFilter,
) -> anyhow::Result<SessionsView> {
    Ok(SessionsView {
        snapshot: state.runtime.snapshot(state).await?,
        filter,
        confined: false,
        owner: None,
    })
}

pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<ListSessionsQuery>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let _namespace = if query.profile.is_some() {
        Some(state.profile_namespace.read().await)
    } else {
        None
    };
    let profile = if let Some(requested) = query.profile.as_deref() {
        let selectable =
            match tokio::task::spawn_blocking(crate::server::reload::selectable_profiles).await {
                Ok(Ok(profiles)) => profiles,
                _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
        let Some(selected) = selectable.iter().find(|profile| {
            profile.name == requested || profile.aliases.iter().any(|alias| alias == requested)
        }) else {
            return api_error(
                StatusCode::NOT_FOUND,
                "profile_not_found",
                "Profile is not selectable",
            );
        };
        let inventory = state
            .runtime_read_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(accepted) = inventory
            .inventory
            .iter()
            .find(|profile| profile.identity == selected.identity)
        else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        Some(accepted.name.clone())
    } else {
        None
    };
    let view = match list_sessions_envelope(
        &state,
        SessionFilter {
            scope: query.state,
            profile,
            ..SessionFilter::default()
        },
    )
    .await
    {
        Ok(view) => view,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime snapshot failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    // A snapshot's revision changes exactly when its contents do, so cursor and scope identify the body.
    let cursor = &view.snapshot.value.cursor;
    let etag = format!(
        "\"{}.{}.{:?}\"",
        cursor.epoch, cursor.revision, view.filter.scope
    );
    let response = if crate::server::runtime::if_none_match(&headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(&view).into_response()
    };
    // `no-cache` makes the browser revalidate and serve its stored body on a 304, so a poll of an unchanged list is
    // a header-only exchange that still reaches the page as a 200 carrying the cursor headers.
    let validators = [
        (axum::http::header::ETAG, etag),
        (
            axum::http::header::CACHE_CONTROL,
            "private, no-cache".into(),
        ),
    ];
    crate::server::runtime::mutation_response(cursor, (validators, response))
}

#[derive(serde::Serialize)]
struct SessionsSummary<'a> {
    statuses: std::collections::BTreeMap<&'a str, usize>,
    pending_approvals: usize,
    last_activity: Option<&'a str>,
    last_error: Option<&'a str>,
    incomplete: bool,
}

fn summarize_live_sessions<'a>(
    rows: &'a [SessionResponse],
    health: &crate::daemon::RuntimeHealth,
) -> SessionsSummary<'a> {
    let mut statuses = std::collections::BTreeMap::new();
    let mut pending_approvals = 0;
    let mut last_activity = None;
    let mut last_error = None;
    for row in rows
        .iter()
        .filter(|row| row.archived_at.is_none() && row.trashed_at.is_none())
    {
        *statuses.entry(row.status.as_str()).or_insert(0) += 1;
        pending_approvals += row.pending_approvals.len();
        let accessed = row.last_accessed_at.as_deref().and_then(|text| {
            crate::time::Timestamp::parse_rfc3339(text)
                .ok()
                .map(|at| (at, text))
        });
        if let Some((at, text)) = accessed {
            if last_activity.is_none_or(|(latest, _)| at > latest) {
                last_activity = Some((at, text));
            }
        }
        if let Some(error) = row.last_error.as_deref() {
            let at = accessed.map(|(at, _)| at);
            if last_error.is_none_or(|(latest, _)| at > latest) {
                last_error = Some((at, error));
            }
        }
    }
    SessionsSummary {
        statuses,
        pending_approvals,
        last_activity: last_activity.map(|(_, text)| text),
        last_error: last_error.map(|(_, text)| {
            let end = text.char_indices().nth(200).map_or(text.len(), |(i, _)| i);
            &text[..end]
        }),
        incomplete: *health != crate::daemon::RuntimeHealth::Healthy,
    }
}

#[tracing::instrument(target = "http.api.sessions", skip_all)]
pub async fn get_sessions_summary(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let snapshot = match state.runtime.snapshot(&state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime snapshot failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let contents = &snapshot.value.contents;
    crate::server::runtime::mutation_response(
        &snapshot.value.cursor,
        (
            [(axum::http::header::CACHE_CONTROL, "private, no-cache")],
            Json(summarize_live_sessions(
                &contents.sessions,
                &contents.health,
            )),
        ),
    )
}

// Workspace id derivation. Mirrors the client logic in `useWorkspaces.ts`:
// a session with a branch collapses to `${repoPath}::${branch}`; a
// branchless session gets its own workspace at `${repoPath}::__session__::${id}`.
// `repoPath` strips trailing slashes so the server and client compute the
// same string for the same session row.
fn workspace_id_for_session(s: &SessionResponse) -> String {
    let raw = s.main_repo_path.as_deref().unwrap_or(&s.project_path);
    let repo_path = raw.trim_end_matches('/');
    match &s.branch {
        Some(branch) => format!("{repo_path}::{branch}"),
        None => format!("{repo_path}::__session__::{}", s.id),
    }
}

pub(crate) fn compute_merged_ordering(
    sessions: &[SessionResponse],
    current_order: &[String],
) -> Vec<String> {
    merge_workspace_ordering(
        sessions.iter().map(|session| {
            (
                workspace_id_for_session(session),
                crate::time::Timestamp::parse_rfc3339(&session.created_at).ok(),
            )
        }),
        current_order,
    )
}

/// Unknown workspaces precede the manual order, newest session first; ties keep the later
/// newest row first. `rows` yields each session's workspace and creation time.
pub(crate) fn merge_workspace_ordering(
    rows: impl IntoIterator<Item = (String, Option<crate::time::Timestamp>)>,
    current_order: &[String],
) -> Vec<String> {
    let known: std::collections::HashSet<&str> = current_order.iter().map(String::as_str).collect();
    let mut new_ids: std::collections::HashMap<String, (Option<crate::time::Timestamp>, usize)> =
        std::collections::HashMap::new();
    for (at, (id, created)) in rows.into_iter().enumerate() {
        if known.contains(id.as_str()) {
            continue;
        }
        let newest = new_ids.entry(id).or_insert((created, at));
        if created >= newest.0 {
            *newest = (created, at);
        }
    }
    let mut new_ids: Vec<_> = new_ids.into_iter().collect();
    new_ids.sort_by_key(|(_, newest)| std::cmp::Reverse(*newest));
    new_ids
        .into_iter()
        .map(|(id, _)| id)
        .chain(current_order.iter().cloned())
        .collect()
}

/// Each session's place in the shared Custom order: its workspace's index in `ordering`.
pub(crate) fn rank_by_workspace(sessions: &mut [SessionResponse], ordering: &[String]) {
    let mut rank: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    // A repeated id keeps its first place, the one a Client's move starts from.
    for (at, id) in ordering.iter().enumerate() {
        rank.entry(id.as_str())
            .or_insert_with(|| u32::try_from(at).unwrap_or(u32::MAX));
    }
    for session in sessions {
        session.sort_index = rank
            .get(workspace_id_for_session(session).as_str())
            .copied();
    }
}

const MAX_ORDER_ENTRIES: usize = 4096;
pub(crate) const MAX_ORDER_ENTRY_LEN: usize = 1024;

/// `order` without repeats or workspaces no session in `sessions` belongs to, and within
/// what `PUT /api/workspace-ordering` accepts, so rewriting the full order never grows it.
pub(crate) fn writable_workspace_order(
    sessions: &[SessionResponse],
    order: Vec<String>,
) -> Vec<String> {
    writable_live_order(
        sessions.iter().map(workspace_id_for_session).collect(),
        order,
    )
}

/// `order` without repeats or workspaces outside `live`, within what the endpoint accepts.
pub(crate) fn writable_live_order(
    mut live: std::collections::HashSet<String>,
    mut order: Vec<String>,
) -> Vec<String> {
    order.retain(|id| live.remove(id));
    writable_repository_order(order)
}

/// `order` without repeats, workspaces outside `live` or entries the endpoint refuses, or
/// None when it is still longer than the endpoint accepts, so no placement is cut.
pub(crate) fn bounded_live_order(
    mut live: std::collections::HashSet<String>,
    mut order: Vec<String>,
) -> Option<Vec<String>> {
    order.retain(|id| id.len() <= MAX_ORDER_ENTRY_LEN && live.remove(id));
    (order.len() <= MAX_ORDER_ENTRIES).then_some(order)
}

/// `order` with entries the endpoint refuses dropped and cut to the length it accepts.
pub(crate) fn writable_repository_order(mut order: Vec<String>) -> Vec<String> {
    order.retain(|entry| entry.len() <= MAX_ORDER_ENTRY_LEN);
    order.truncate(MAX_ORDER_ENTRIES);
    order
}

/// The 413 response for an order longer, or with an entry longer, than a write accepts.
pub(crate) fn oversized_order(list: &[String]) -> Option<axum::response::Response> {
    let message = if list.len() > MAX_ORDER_ENTRIES {
        format!(
            "order has {} entries, max is {}",
            list.len(),
            MAX_ORDER_ENTRIES
        )
    } else {
        let bad = list.iter().find(|e| e.len() > MAX_ORDER_ENTRY_LEN)?;
        format!(
            "order entry is {} bytes, max is {}",
            bad.len(),
            MAX_ORDER_ENTRY_LEN
        )
    };
    Some(
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({ "message": message })),
        )
            .into_response(),
    )
}

#[derive(serde::Serialize)]
struct WorkspaceOrderingResponse<'a> {
    order: &'a [String],
    repositories: &'a [String],
}

/// Replace the shared Custom order of the rows, of the Repository headers, or both; an
/// omitted list keeps its value. An empty list clears it back to newest first.
pub async fn update_workspace_ordering(
    State(state): State<Arc<AppState>>,
    body: Result<
        Json<crate::daemon::WorkspaceOrderingPatch>,
        axum::extract::rejection::JsonRejection,
    >,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };

    if let Some(refused) = [&body.order, &body.repositories]
        .into_iter()
        .flatten()
        .find_map(|list| oversized_order(list))
    {
        return refused;
    }
    // A request dropped while it waits for the guards leaves nothing behind; once it holds
    // them, the spawned commit owns them through reconciliation. One conditioned on the sort
    // holds the sort's lane, taken before publication as a sort write takes it.
    let namespace = state.profile_namespace.clone().read_owned().await;
    let lane = match body.base_sort {
        Some(_) => Some(state.sidebar_view_lane.clone().lock_owned().await),
        None => None,
    };
    let publication = state.publication.clone().write_owned().await;
    match tokio::spawn(commit_workspace_ordering(
        state,
        body,
        namespace,
        lane,
        publication,
    ))
    .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Owns an admitted ordering write through reconciliation, so a dropped request cannot
/// release its guards before the canonical metadata catches up with the disk.
async fn commit_workspace_ordering(
    state: Arc<AppState>,
    body: crate::daemon::WorkspaceOrderingPatch,
    namespace: tokio::sync::OwnedRwLockReadGuard<()>,
    lane: Option<tokio::sync::OwnedMutexGuard<()>>,
    publication: tokio::sync::OwnedRwLockWriteGuard<()>,
) -> axum::response::Response {
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    {
        let metadata = state.canonical_metadata.read().await;
        let stale_orders = body.base.as_ref().is_some_and(|base| {
            base.order != metadata.workspace_ordering
                || base.repositories != metadata.repository_order
        });
        let stale_sort = body
            .base_sort
            .is_some_and(|sort| sort != metadata.sidebar_view.sort);
        let stale_groups = body.base_groups.iter().flatten().any(|(name, paths)| {
            let stored = metadata
                .profiles
                .iter()
                .find(|profile| &profile.name == name)
                .map_or(&[][..], |profile| &profile.groups[..]);
            !crate::server::api::groups::same_sibling_order(stored, paths)
        });
        if stale_orders || stale_sort || stale_groups {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "message": "The order changed elsewhere; try again on the refreshed list"
                })),
            )
                .into_response();
        }
    }
    let result = tokio::task::spawn_blocking(move || {
        crate::session::update_workspace_ordering(move |ordering| {
            if let Some(order) = body.order {
                ordering.order = order;
            }
            if let Some(repositories) = body.repositories {
                ordering.repositories = repositories;
            }
            Ok(())
        })
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(std::convert::identity);
    let (_, ordering) = match result {
        Ok(committed) => committed,
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "workspace ordering commit failed");
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::Metadata,
                profiles: Vec::new(),
            };
            state.runtime.request_publish();
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "message": "Failed to persist ordering" })),
            )
                .into_response();
        }
    };
    {
        let mut metadata = state.canonical_metadata.write().await;
        metadata.workspace_ordering = ordering.order;
        metadata.repository_order = ordering.repositories;
    }
    state
        .mutation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.runtime.request_publish();
    drop(publication);
    drop(lane);
    drop(namespace);
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    crate::server::runtime::mutation_response(
        &snapshot.value.cursor,
        Json(WorkspaceOrderingResponse {
            order: &snapshot.value.contents.workspace_ordering,
            repositories: &snapshot.value.contents.repository_order,
        }),
    )
}

/// Change the shared grouping or sort. Clients receive it in the runtime snapshot this
/// write publishes.
pub async fn update_sidebar_view(
    State(state): State<Arc<AppState>>,
    body: Result<Json<crate::daemon::SidebarViewPatch>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(patch) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    if let Some(Some(label)) = &patch.web_plugin_sort {
        let invalid = if label.trim().is_empty() || label.chars().count() > 64 {
            Some("The plugin sort label must be 1 to 64 characters.".to_owned())
        } else {
            crate::server::api::validate_display_label(label, "plugin sort label").err()
        };
        if let Some(message) = invalid {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "message": message })),
            )
                .into_response();
        }
    }
    // Same lock order and admission as the ordering write: namespace, then this write's lane.
    let namespace = state.profile_namespace.clone().read_owned().await;
    let lane = state.sidebar_view_lane.clone().lock_owned().await;
    match tokio::spawn(commit_sidebar_view(state, patch, namespace, lane)).await {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Owns an admitted sidebar view write through reconciliation, like the ordering commit.
async fn commit_sidebar_view(
    state: Arc<AppState>,
    patch: crate::daemon::SidebarViewPatch,
    namespace: tokio::sync::OwnedRwLockReadGuard<()>,
    lane: tokio::sync::OwnedMutexGuard<()>,
) -> axum::response::Response {
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    // Sort writes hold the lane, so the stored sort cannot change before this one commits.
    let stored_sort = state.canonical_metadata.read().await.sidebar_view.sort;
    if patch.base_sort.is_some_and(|sort| sort != stored_sort) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "message": "The sort changed elsewhere; try again on the refreshed list"
            })),
        )
            .into_response();
    }
    let marker = match patch.web_plugin_sort.clone() {
        Some(marker) => Some(marker),
        None if patch.sort.is_some()
            && patch.client == Some(crate::session::config::ClientKind::Web) =>
        {
            Some(None)
        }
        None => None,
    };
    let result = tokio::task::spawn_blocking(move || {
        crate::session::update_app_state(|app| {
            let before = app.sidebar_view();
            if let Some(group_by) = patch.group_by {
                app.group_by = Some(group_by);
            }
            if let Some(sort) = patch.sort {
                app.sort_order = Some(sort);
            }
            let after = app.sidebar_view();
            if (after.group_by, after.sort) != (before.group_by, before.sort) {
                app.sidebar_view_changed_by = patch.client;
            }
            app.sidebar_view()
        })
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(std::convert::identity);
    let view = match result {
        Ok(view) => view,
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "sidebar view commit failed");
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::Metadata,
                profiles: Vec::new(),
            };
            state.runtime.request_publish();
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "message": "Failed to save the sidebar view" })),
            )
                .into_response();
        }
    };
    // Bumped before any early return, so a reload that read state.toml before this write
    // discards itself and the healing reload reads this value.
    state
        .mutation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let publication = state.publication.write().await;
    // The sort is saved, so its marker change applies even if the publish below is refused.
    if let Some(marker) = marker {
        *state
            .web_plugin_sort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = marker;
    }
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    state.canonical_metadata.write().await.sidebar_view = view;
    state.runtime.request_publish();
    drop(publication);
    drop(lane);
    drop(namespace);
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    crate::server::runtime::mutation_response(
        &snapshot.value.cursor,
        Json(snapshot.value.contents.sidebar_view.clone()),
    )
}

#[cfg(test)]
mod summary_tests {
    use super::*;
    use crate::daemon::RuntimeHealth;
    use serde_json::json;

    fn row(status: &str, accessed: Option<&str>, error: Option<&str>) -> SessionResponse {
        serde_json::from_value(json!({
            "id": status, "status": status, "last_accessed_at": accessed, "last_error": error
        }))
        .unwrap()
    }

    #[test]
    fn summary_preserves_empty_nulls_and_runtime_health() {
        let undated = [row("Running", None, Some("undated"))];
        for (rows, health, statuses, error) in [
            (&[][..], RuntimeHealth::Healthy, json!({}), json!(null)),
            (
                &undated[..],
                RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::Metadata,
                    profiles: Vec::new(),
                },
                json!({"Running": 1}),
                json!("undated"),
            ),
        ] {
            assert_eq!(
                serde_json::to_value(summarize_live_sessions(rows, &health)).unwrap(),
                json!({
                    "statuses": statuses, "pending_approvals": 0, "last_activity": null,
                    "last_error": error, "incomplete": health != RuntimeHealth::Healthy
                })
            );
        }
    }

    #[test]
    fn summary_counts_approvals_and_selects_activity_and_error_by_instant() {
        let long_error = "界🙂".repeat(101);
        let mut rows = [
            row("Running", Some("2026-12-30T12:00:00+02:00"), Some("older")),
            row("Waiting", Some("2026-12-30T10:30:00Z"), Some(&long_error)),
            row("Running", Some("2026-12-30T09:00:00-02:00"), None),
            row("Idle", None, Some("undated")),
        ];
        for (i, row) in rows[..2].iter_mut().enumerate() {
            row.pending_approvals = (0..=i)
                .map(|nonce| PendingApproval {
                    nonce: nonce.to_string(),
                    tool_name: "edit".into(),
                    target: "file".into(),
                    destructive: false,
                    choice: false,
                    accepted_decision: None,
                    retry: false,
                })
                .collect();
        }
        assert_eq!(
            serde_json::to_value(summarize_live_sessions(&rows, &RuntimeHealth::Healthy)).unwrap(),
            json!({
                "statuses": {"Running": 2, "Waiting": 1, "Idle": 1}, "pending_approvals": 3,
                "last_activity": "2026-12-30T09:00:00-02:00", "last_error": "界🙂".repeat(100),
                "incomplete": false
            })
        );
    }
}

#[cfg(test)]
mod queue_projection_tests {
    use super::*;
    use crate::acp::dispatch::QueueReason;
    use crate::server::runtime::PublishedSnapshot;
    use crate::server::test_support;

    async fn two_dormant_queues(project: &std::path::Path) -> Arc<AppState> {
        let rows = ["affected", "healthy"]
            .map(|id| {
                let mut row = Instance::new(id, project.to_str().unwrap());
                row.id = id.into();
                row.runtime = crate::session::View::Structured;
                row.status = crate::session::Status::Idle;
                row.mark_idle_dormant();
                test_support::seed_applied_acp_selection_for_test(&mut row);
                row.queued_prompts.push(crate::daemon::QueuedPromptEntry {
                    id: format!("{id}-queued"),
                    seq: 1,
                    text: "waiting to run".into(),
                    attachments: Vec::new(),
                    created_at: crate::time::Timestamp::now().to_rfc3339(),
                    origin_device: None,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                });
                row
            })
            .into();
        test_support::build_native_test_app_state(rows).await
    }

    fn queue_reason(snapshot: &PublishedSnapshot, id: &str) -> Option<QueueReason> {
        let row = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .expect("queued session is included in the published snapshot");
        assert_eq!(row.queued_count, 1);
        row.queue_reason
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn publication_projects_healthy_queue_while_another_native_lock_is_held() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let state = two_dormant_queues(project.path()).await;
        let storage = crate::session::Storage::open_reference("default").unwrap();
        let held = storage.acquire_instance_lifecycle_lock("affected").unwrap();
        // The lock cannot settle before publish returns. The timeout is only a
        // failure bound, not a way to sequence acquisition and publication.
        let published = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.runtime.publish(&state),
        )
        .await;
        drop(held);
        let published = published
            .expect("session lifecycle lock must not block publication")
            .unwrap();
        assert_eq!(
            queue_reason(&published, "affected"),
            Some(QueueReason::TurnActive)
        );
        assert_eq!(queue_reason(&published, "healthy"), None);

        let released = state.runtime.publish(&state).await.unwrap();
        assert_eq!(queue_reason(&released, "affected"), None);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn first_publication_holds_only_the_queue_with_an_unreadable_log() {
        use crate::acp::event_sender::EventMetadata;
        use crate::acp::state::test_support::prompt;

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let state = two_dormant_queues(project.path()).await;
        let event = prompt("historical work with unreadable qualification");
        state
            .acp_event_store
            .record("affected", 1, &event, &EventMetadata::host(&event))
            .unwrap();
        state
            .acp_event_store
            .test_conn()
            .execute(
                "UPDATE acp_events SET qualification_json = '{' WHERE session_id = ?1",
                ["affected"],
            )
            .unwrap();
        assert!(state
            .session_service
            .fold_control_state("affected")
            .await
            .is_err());

        // The first publish is also the startup path; it has no prior snapshot to reuse.
        let published = state.runtime.publish(&state).await.unwrap();
        assert_eq!(
            queue_reason(&published, "affected"),
            Some(QueueReason::TurnActive)
        );
        assert_eq!(queue_reason(&published, "healthy"), None);
    }
}

#[cfg(test)]
mod sidebar_view_tests {
    use super::*;
    use crate::daemon::SidebarViewPatch;
    use crate::session::config::{GroupByMode, SidebarView, SortOrder};

    #[tokio::test]
    #[serial_test::serial]
    async fn a_patch_changes_only_its_own_field_and_reaches_the_snapshot() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        use crate::session::config::ClientKind::{Tui, Web};
        let view = |group_by, sort, changed_by, marker: Option<&str>| SidebarView {
            group_by,
            sort,
            changed_by,
            web_plugin_sort: marker.map(str::to_owned),
        };
        let steps = [
            (
                r#"{"group_by":"group","client":"tui"}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Custom, Some(Tui), None),
            ),
            (
                r#"{"sort":"newest","client":"web"}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Newest, Some(Web), None),
            ),
            // The marker is not a grouping or sort change.
            (
                r#"{"web_plugin_sort":"Cost","client":"web"}"#,
                StatusCode::OK,
                view(
                    GroupByMode::Group,
                    SortOrder::Newest,
                    Some(Web),
                    Some("Cost"),
                ),
            ),
            // A patch that changes nothing keeps who changed it last, and only the web's
            // sort picks clear the marker.
            (
                r#"{"sort":"newest","client":"tui"}"#,
                StatusCode::OK,
                view(
                    GroupByMode::Group,
                    SortOrder::Newest,
                    Some(Web),
                    Some("Cost"),
                ),
            ),
            (
                r#"{"sort":"name","client":"tui"}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Name, Some(Tui), Some("Cost")),
            ),
            (
                r#"{"sort":"name","client":"web"}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Name, Some(Tui), None),
            ),
            (
                r#"{"web_plugin_sort":"Cost"}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Name, Some(Tui), Some("Cost")),
            ),
            (
                r#"{"web_plugin_sort":null}"#,
                StatusCode::OK,
                view(GroupByMode::Group, SortOrder::Name, Some(Tui), None),
            ),
            // A write built on a sort since replaced is refused.
            (
                r#"{"sort":"newest","base_sort":"custom"}"#,
                StatusCode::CONFLICT,
                view(GroupByMode::Group, SortOrder::Name, Some(Tui), None),
            ),
        ];
        for (body, status, expected) in steps {
            let patch: SidebarViewPatch = serde_json::from_str(body).unwrap();
            let response = update_sidebar_view(State(state.clone()), Ok(Json(patch)))
                .await
                .into_response();
            assert_eq!(response.status(), status);
            // A reload of state.toml, as the Daemon's reload installs it, keeps the marker.
            state.canonical_metadata.write().await.sidebar_view = crate::session::Config::load()
                .unwrap()
                .app_state
                .sidebar_view();
            let snapshot = state.runtime.publish(&state).await.unwrap();
            assert_eq!(snapshot.value.contents.sidebar_view, expected);
            assert_eq!(
                crate::session::Config::load()
                    .unwrap()
                    .app_state
                    .sidebar_view(),
                SidebarView {
                    web_plugin_sort: None,
                    ..expected
                }
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_patch_leaves_the_stored_view_unchanged() {
        use crate::server::test_support;
        use tower::ServiceExt;
        let _home = crate::session::test_support::isolate_app_dir();
        let read_only = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| state.read_only = true,
        );
        let cityhall = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| state.cityhall_mode = true,
        );
        let degraded = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        *degraded.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::Metadata,
            profiles: Vec::new(),
        };
        let writable = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        let sort = r#"{"sort":"name"}"#;
        for (name, state, body, status) in [
            ("read-only", read_only, sort, StatusCode::FORBIDDEN),
            ("CityHall", cityhall, sort, StatusCode::FORBIDDEN),
            ("degraded", degraded, sort, StatusCode::SERVICE_UNAVAILABLE),
            (
                "blank plugin sort",
                writable,
                r#"{"sort":"name","web_plugin_sort":" "}"#,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = test_support::build_router_for_test(state)
                .oneshot(
                    axum::http::Request::builder()
                        .method("PATCH")
                        .uri("/api/sidebar-view")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .extension(axum::extract::ConnectInfo(
                            "127.0.0.1:5555".parse::<std::net::SocketAddr>().unwrap(),
                        ))
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{name}");
            assert_eq!(
                crate::session::Config::load()
                    .unwrap()
                    .app_state
                    .sidebar_view()
                    .sort,
                SortOrder::Custom,
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod context_resume_tests {
    use super::*;

    #[test]
    fn context_resume_projects_structured_and_terminal_states() {
        let mut structured = Instance::new("structured", "/tmp/structured");
        structured.runtime = crate::session::View::Structured;
        assert_eq!(
            context_resume_for(&structured),
            ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::NoTarget,
            }
        );

        structured.acp_session_id = Some("opaque-server-target".to_string());
        assert_eq!(
            context_resume_for(&structured),
            ContextResumeAvailability::Indeterminate {
                reason: ContextResumeIndeterminateReason::AgentHandshakeRequired,
            }
        );

        structured.acp_load_session_capable = Some(false);
        assert_eq!(
            context_resume_for(&structured),
            ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::AgentUnsupported,
            }
        );

        structured.acp_load_session_capable = Some(true);
        assert_eq!(
            context_resume_for(&structured),
            ContextResumeAvailability::Indeterminate {
                reason: ContextResumeIndeterminateReason::AgentHandshakeRequired,
            }
        );

        structured.fork_pending = Some("opaque-parent".to_string());
        assert_eq!(
            context_resume_for(&structured),
            ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::ForkPending,
            }
        );

        let mut terminal = Instance::new("terminal", "/tmp/terminal");
        terminal.tool = "claude".to_string();
        terminal.agent_session_id = Some("terminal-context".to_string());
        assert_eq!(
            context_resume_for(&terminal),
            ContextResumeAvailability::Indeterminate {
                reason: ContextResumeIndeterminateReason::RuntimeCheckRequired,
            }
        );
    }
}

#[cfg(test)]
mod workspace_ordering_tests {
    use super::*;
    use crate::session::test_support::{isolate_app_dir_at, AppDirGuard};
    use serial_test::serial;
    use tempfile::tempdir;

    fn setup_test_home(temp: &std::path::Path) -> AppDirGuard {
        isolate_app_dir_at(temp)
    }

    fn mock_response(id: &str, project_path: &str, branch: Option<&str>) -> SessionResponse {
        SessionResponse {
            agent_launch_at: None,
            agent_pane: Default::default(),
            auxiliary: Vec::new(),
            acp_provider: None,
            id: id.to_string(),
            idempotency_key: None,
            title: id.to_string(),
            project_path: project_path.to_string(),
            artifact_dir: String::new(),
            agent_session_id: None,
            parent_session_id: None,
            group_path: String::new(),
            tool: "claude".to_string(),
            detect_as: String::new(),
            agent_name: None,
            agent_mode: None,
            command: String::new(),
            extra_args: String::new(),
            status: "Idle".to_string(),
            lifecycle_reservation: None,
            lifecycle_generation: 0,
            dormant: false,
            idle_dormant_since: None,
            initial_prompt_error: None,
            initial_prompt_error_code: None,
            pane_dead_observed: false,
            yolo_mode: false,
            sort_index: None,
            created_at: "2025-01-01T00:00:00Z".to_string(),
            last_accessed_at: None,
            idle_entered_at: None,
            last_idle_at: None,
            last_error: None,
            last_error_evidence: None,
            recovery: None,
            branch: branch.map(str::to_string),
            main_repo_path: None,
            base_branch: None,
            base_branch_override: None,
            diff_base_generation: 0,
            worktree_created_at: None,
            is_sandboxed: false,
            mcp_access: aoe_daemon_client::McpAccess::Inherit,
            mcp_links: Vec::new(),
            access_request: None,
            plugin_prompts: Vec::new(),
            sandbox_container_name: None,
            outside_repository: false,
            scratch: false,
            created_without_setup: false,
            has_managed_worktree: false,
            has_cleanable_worktree: false,
            has_worktree: false,
            tie_workdir_to_name: false,
            smart_rename: crate::session::smart_rename::SmartRenameState::Inactive,
            default_name: false,
            has_terminal: false,
            profile: "default".to_string(),
            cleanup_defaults: CleanupDefaults {
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                delete_to_trash: true,
            },
            trashed_at: None,
            trash_lifecycle_id: None,
            failed_purge_forced: None,
            remote_owner: None,
            remote_owner_key: None,
            notify_on_waiting: None,
            notify_on_idle: None,
            notify_on_error: None,
            view: crate::session::View::Terminal,
            pending_approvals: Vec::new(),
            acp_worker_state: crate::daemon::AcpWorkerState::Absent,
            acp_worker_start: None,
            context_resume: Some(ContextResumeAvailability::Unavailable {
                reason: ContextResumeUnavailableReason::NoTarget,
            }),
            rate_limit: None,
            rate_limit_known: None,
            rate_limit_auto_resume: None,
            rate_limit_failover_to: None,
            rate_limit_pool_exhausted: None,
            queued_count: 0,
            queue_reason: None,
            acp_capable: false,
            acp_session_id: None,
            import_pending: false,
            acp_agent: None,
            acp_agent_display_name: None,
            acp_worker_agent: None,
            acp_can_fork: false,
            structured_view_off: false,
            keeps_context: false,
            agent_profile: Default::default(),
            workspace_repos: Vec::new(),
            workspace_dir: None,
            workspace_branch: None,
            workspace_created_at: None,
            workspace_cleanup_on_delete: None,
            warnings: Vec::new(),
            plan_summary: None,
            next_wakeup_at: None,
            next_wakeup_reason: None,
            monitor_active: false,
            monitor_description: None,
            suggestion: None,
            subagents: Vec::new(),
            subagents_total: 0,
            urgent: false,
            pinned_at: None,
            archived_at: None,
            ignored_at: None,
            hidden_at: None,
            hidden: false,
            hidden_group: None,
            snoozed_until: None,
            unused_since: None,
            unread: false,
        }
    }

    #[test]
    fn a_confined_caller_never_sees_the_state_of_other_accounts() {
        let mut row = mock_response("s1", "/tmp/repo", None);
        for no_other_account in [false, true] {
            row.rate_limit_pool_exhausted = Some(crate::daemon::PoolExhausted {
                no_other_account,
                next_free: None,
            });
            for owner in ["s1", "s2"] {
                assert_eq!(confined_row(&row, owner).rate_limit_pool_exhausted, None);
            }
        }
    }

    #[test]
    fn workspace_id_keys_on_repo_and_branch() {
        let mut worktree = mock_response("s1", "/tmp/worktree", Some("main"));
        worktree.main_repo_path = Some("/tmp/repo".to_string());
        for (response, expected) in [
            (
                mock_response("s1", "/tmp/repo", Some("feature/x")),
                "/tmp/repo::feature/x",
            ),
            (
                mock_response("abc123", "/tmp/repo", None),
                "/tmp/repo::__session__::abc123",
            ),
            // Matches the client's `normalizePath`, which strips trailing slashes.
            (
                mock_response("s1", "/tmp/repo/", Some("main")),
                "/tmp/repo::main",
            ),
            (worktree, "/tmp/repo::main"),
        ] {
            assert_eq!(workspace_id_for_session(&response), expected);
        }
    }

    #[tokio::test]
    #[serial]
    async fn canonical_quota_metadata_preserves_known_absent_unknown_and_sql_failure() {
        use crate::acp::event_sender::EventMetadata;
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::state::{test_support::prompt, Event, RateLimitInfo};
        for (present, background, shelf, undated) in [
            (false, false, "live", false),
            (true, false, "live", false),
            (false, true, "live", false),
            (true, true, "live", false),
            (true, false, "live", true),
            (true, false, "archived", false),
            (true, false, "trashed", false),
            (false, false, "terminal", false),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempdir().unwrap();
            let mut row = Instance::new("quota metadata", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = if shelf == "terminal" {
                crate::session::View::Terminal
            } else {
                crate::session::View::Structured
            };
            row.status = if background {
                crate::session::Status::Running
            } else {
                crate::session::Status::Idle
            };
            if shelf == "archived" {
                row.archive();
            }
            if shelf == "trashed" {
                row.trash();
            }
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            // Snapshot DATA only: no worker is installed and no runtime or I/O grant is created.
            let mut workers = HashMap::new();
            if present {
                workers.insert(
                    row.id.clone(),
                    crate::acp::supervisor::WorkerSnapshot {
                        state: crate::daemon::AcpWorkerState::Running,
                        start: None,
                        native_session_id: None,
                    },
                );
            }
            let input = prompt("interrupted main");
            state
                .acp_event_store
                .record(&row.id, 1, &input, &EventMetadata::host(&input))
                .unwrap();
            let mut metadata = crate::server::test_support::sql_projection_metadata();
            state
                .acp_event_store
                .record(&row.id, 2, &Event::ThinkingStarted, &metadata)
                .unwrap();
            metadata.operation.as_mut().unwrap().outcome =
                Some(crate::acp::protocol::AcpOriginalRequestResult::Failed);
            metadata.prompt_observation =
                Some(crate::acp::protocol::AcpPromptObservation::Written {
                    window_id: crate::acp::protocol::AcpPromptWindowId::new(),
                });
            let reset = crate::time::Timestamp::now() + crate::time::Duration::hours(1);
            let quota = Event::RateLimit {
                info: RateLimitInfo {
                    status: "limited".into(),
                    resets_at: (!undated).then_some(reset),
                    kind: "usage".into(),
                },
            };
            state
                .acp_event_store
                .record(&row.id, 3, &quota, &metadata)
                .unwrap();
            state
                .acp_event_store
                .record(
                    &row.id,
                    4,
                    &Event::Stopped {
                        reason: "rate_limited".into(),
                        initiator: None,
                    },
                    &metadata,
                )
                .unwrap();
            if background {
                let event = Event::BackgroundAgentLaunched {
                    agent_id: "background".into(),
                    tool_call_id: "background-tool".into(),
                    description: "historical work".into(),
                    prompt: "historical work".into(),
                    model: "test".into(),
                    output_file: String::new(),
                    workflow: None,
                    started_at: crate::time::Timestamp::now(),
                };
                state
                    .acp_event_store
                    .record(&row.id, 5, &event, &EventMetadata::history())
                    .unwrap();
            }
            assert_eq!(
                state
                    .acp_event_store
                    .has_in_flight_main_turn(&row.id)
                    .unwrap(),
                Known(false)
            );
            let controls = queue_control_states(&state).await;
            let projected = project_sessions(&state, &workers, &controls)
                .await
                .expect("canonical projection");
            let response = &projected[0];
            let eligible = shelf == "live";
            assert_eq!(response.rate_limit.is_some(), eligible);
            assert_eq!(response.rate_limit_known, eligible.then_some(true));
            assert_eq!(response.rate_limit_auto_resume, eligible.then_some(false));
            assert_eq!(
                response.acp_worker_state == crate::daemon::AcpWorkerState::Running,
                present
            );
            if eligible {
                assert_eq!(response.status, row.status.wire_str());
                assert_eq!(
                    response.rate_limit.as_ref().unwrap().resets_at,
                    (!undated).then_some(reset)
                );
                state
                    .acp_event_store
                    .test_conn()
                    .execute(
                        "DELETE FROM acp_events WHERE session_id=?1 AND seq<4",
                        [&row.id],
                    )
                    .unwrap();
                state.acp_event_store.control_cache().forget(&row.id);
                let controls = queue_control_states(&state).await;
                let unknown = project_sessions(&state, &workers, &controls).await.unwrap();
                assert_eq!(
                    serde_json::to_value(&unknown[0]).unwrap()["rate_limit_known"],
                    false
                );
                assert_eq!(unknown[0].status, row.status.wire_str());
                let next = state.acp_event_store.highest_seq(&row.id).unwrap() + 1;
                let new_input = prompt("new explicit main intent");
                state
                    .acp_event_store
                    .record(&row.id, next, &new_input, &EventMetadata::host(&new_input))
                    .unwrap();
                let absent = project_sessions(&state, &workers, &controls).await.unwrap();
                assert_eq!(absent[0].rate_limit_known, Some(true));
                assert!(absent[0].rate_limit.is_none());
                state
                    .acp_event_store
                    .test_conn()
                    .execute_batch(
                        "ALTER TABLE acp_rate_limit_budgets RENAME TO hidden_list_budgets",
                    )
                    .unwrap();
                state.acp_event_store.control_cache().forget(&row.id);
                let unreadable = project_sessions(&state, &workers, &controls).await.unwrap();
                assert_eq!(unreadable[0].rate_limit_known, Some(false));
                assert!(unreadable[0].rate_limit.is_none());
                state
                    .acp_event_store
                    .test_conn()
                    .execute_batch(
                        "ALTER TABLE hidden_list_budgets RENAME TO acp_rate_limit_budgets",
                    )
                    .unwrap();
            }
            state.shutdown.cancel();
        }
    }

    #[tokio::test]
    #[serial]
    async fn unreadable_quota_history_does_not_hide_other_sessions() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempdir().unwrap();
        let mut broken = Instance::new("broken", project.path().to_str().unwrap());
        let mut healthy = Instance::new("healthy", project.path().to_str().unwrap());
        broken.runtime = crate::session::View::Structured;
        healthy.runtime = crate::session::View::Structured;
        let state = crate::server::test_support::build_test_app_state(vec![
            broken.clone(),
            healthy.clone(),
        ]);
        state
            .acp_event_store
            .test_conn()
            .execute(
                "INSERT INTO acp_events (session_id, seq, event_json, created_at, discriminant)
                 VALUES (?1, 1, '{', 0, 'RateLimit')",
                [&broken.id],
            )
            .unwrap();

        let sessions = project_sessions(&state, &HashMap::new(), &HashMap::new())
            .await
            .unwrap();
        let broken = sessions.iter().find(|row| row.id == broken.id).unwrap();
        assert_eq!(broken.rate_limit_known, Some(false));
        assert!(broken.rate_limit.is_none());
        let healthy = sessions.iter().find(|row| row.id == healthy.id).unwrap();
        assert_eq!(healthy.rate_limit_known, Some(true));
        assert!(healthy.rate_limit.is_none());
        state.shutdown.cancel();
    }

    #[tokio::test]
    #[serial]
    async fn listing_uses_canonical_rows_and_order_without_persisting() -> anyhow::Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let live = Instance::new("live", "/repo");
        let mut archived = Instance::new("archived", "/repo");
        archived.archive();
        let mut trashed = Instance::new("trashed", "/repo");
        trashed.trash();
        let ids = [live.id.clone(), archived.id.clone(), trashed.id.clone()];
        let state =
            crate::server::test_support::build_test_app_state(vec![live, archived, trashed]);
        async fn json(response: impl IntoResponse) -> serde_json::Value {
            let response = response.into_response();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        let snapshot =
            json(crate::server::runtime::get_runtime_snapshot(State(state.clone())).await).await;
        let response = json(
            list_sessions(
                State(state.clone()),
                axum::extract::Query(ListSessionsQuery {
                    state: None,
                    profile: None,
                }),
                axum::http::HeaderMap::new(),
            )
            .await,
        )
        .await;
        assert_eq!(
            crate::session::load_workspace_ordering()?.order,
            Vec::<String>::new(),
            "GET must not persist implicit workspaces"
        );
        assert_eq!(
            response["workspace_ordering"],
            snapshot["workspace_ordering"]
        );
        assert_eq!(response["sessions"], snapshot["sessions"]);
        let expected_order: Vec<_> = ids
            .iter()
            .rev()
            .map(|id| format!("/repo::__session__::{id}"))
            .collect();
        assert_eq!(
            snapshot["workspace_ordering"],
            serde_json::to_value(expected_order)?
        );
        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn listing_publishes_each_profiles_group_order() -> anyhow::Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state.canonical_metadata.write().await.profiles = ["work", "home"]
            .into_iter()
            .map(|name| crate::daemon::ProfileSnapshot {
                name: name.into(),
                description: None,
                groups: ["zeta", "alpha/b", "alpha"]
                    .into_iter()
                    .map(|path| crate::session::Group::new(path, path))
                    .take(if name == "work" { 3 } else { 1 })
                    .collect(),
                projects: Vec::new(),
            })
            .collect();
        state.runtime.publish(&state).await?;
        let response = list_sessions(
            State(state),
            axum::extract::Query(ListSessionsQuery {
                state: None,
                profile: None,
            }),
            axum::http::HeaderMap::new(),
        )
        .await;
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&bytes)?;
        assert_eq!(
            envelope.group_order,
            std::collections::BTreeMap::from([
                ("home".into(), vec!["zeta".into()]),
                (
                    "work".into(),
                    vec!["zeta".into(), "alpha/b".into(), "alpha".into()]
                ),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn unchanged_listing_answers_not_modified_without_a_body() -> anyhow::Result<()> {
        use axum::http::{header, HeaderMap, HeaderValue};
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let live = Instance::new("live", "/repo");
        let mut trashed = Instance::new("trashed", "/repo");
        trashed.trash();
        let state = crate::server::test_support::build_test_app_state(vec![live, trashed]);
        let get = |scope: Option<crate::session::SessionScope>, etag: Option<&str>| {
            let state = state.clone();
            let mut headers = HeaderMap::new();
            if let Some(etag) = etag {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).unwrap());
            }
            async move {
                list_sessions(
                    State(state),
                    axum::extract::Query(ListSessionsQuery {
                        state: scope,
                        profile: None,
                    }),
                    headers,
                )
                .await
            }
        };
        let untrashed = Some(crate::session::SessionScope::Untrashed);

        let first = get(untrashed, None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG].to_str()?.to_string();
        let revision = first.headers()[crate::daemon::RUNTIME_REVISION_HEADER].clone();
        let body = axum::body::to_bytes(first.into_body(), 1024 * 1024).await?;
        let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body)?;
        assert_eq!(envelope.sessions.len(), 1, "untrashed omits the trash");
        assert_eq!(envelope.trashed_count, 1);

        let again = get(untrashed, Some(&etag)).await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(again.headers()[header::ETAG], etag.as_str());
        assert_eq!(
            again.headers()[crate::daemon::RUNTIME_REVISION_HEADER],
            revision
        );
        assert!(axum::body::to_bytes(again.into_body(), 1024)
            .await?
            .is_empty());

        let other_scope = get(Some(crate::session::SessionScope::Trashed), Some(&etag)).await;
        assert_eq!(
            other_scope.status(),
            StatusCode::OK,
            "an ETag is bound to its scope"
        );

        state.instances.write().await[0].title = "renamed".into();
        state.runtime.publish(&state).await?;
        let changed = get(untrashed, Some(&etag)).await;
        assert_eq!(changed.status(), StatusCode::OK, "a new revision refetches");
        Ok(())
    }

    /// The snapshot ranks each row by its workspace's place in the shared order, unplaced
    /// workspaces first; a write that names only the repositories keeps the row order.
    #[tokio::test]
    #[serial]
    async fn the_shared_order_ranks_snapshot_rows_and_a_partial_write_keeps_the_rest(
    ) -> anyhow::Result<()> {
        let temp = tempdir()?;
        let _guard = setup_test_home(temp.path());
        let rows: Vec<Instance> = ["a", "b", "c", "d"]
            .into_iter()
            .map(|name| Instance::new(name, &format!("/repo/{name}")))
            .collect();
        let workspace =
            |at: usize| format!("/repo/{}::__session__::{}", rows[at].title, rows[at].id);
        let placed = vec![workspace(1), workspace(0)];
        let state = crate::server::test_support::build_test_app_state(rows.clone());
        let put = |patch: crate::daemon::WorkspaceOrderingPatch| {
            let state = state.clone();
            async move {
                let response = update_workspace_ordering(State(state), Ok(Json(patch)))
                    .await
                    .into_response();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };
        put(crate::daemon::WorkspaceOrderingPatch {
            order: Some(placed.clone()),
            ..Default::default()
        })
        .await;
        let response = put(crate::daemon::WorkspaceOrderingPatch {
            repositories: Some(vec!["/repo/b".into(), "/repo/a".into()]),
            ..Default::default()
        })
        .await;

        assert_eq!(crate::session::load_workspace_ordering()?.order, placed);
        assert_eq!(
            response["repositories"],
            serde_json::json!(["/repo/b", "/repo/a"])
        );
        let snapshot = state.runtime.publish(&state).await?.value.clone();
        assert_eq!(snapshot.contents.repository_order, ["/repo/b", "/repo/a"]);
        assert_eq!(
            response["order"],
            serde_json::json!(snapshot.contents.workspace_ordering)
        );
        let rank = |at: usize| {
            snapshot
                .contents
                .sessions
                .iter()
                .find(|session| session.id == rows[at].id)
                .and_then(|session| session.sort_index)
        };
        // d and c are unplaced, newest first; then the persisted b, a.
        for (at, expected) in [(3, 0), (2, 1), (1, 2), (0, 3)] {
            assert_eq!(rank(at), Some(expected), "{}", rows[at].title);
        }
        assert_eq!(snapshot.contents.placed_workspaces, placed);

        state.canonical_metadata.write().await.profiles = vec![crate::daemon::ProfileSnapshot {
            name: "work".into(),
            description: None,
            groups: ["x", "y"]
                .into_iter()
                .map(|path| crate::session::Group::new(path, path))
                .collect(),
            projects: Vec::new(),
        }];
        let groups = |paths: &[&str]| {
            Some(std::collections::BTreeMap::from([(
                "work".to_string(),
                paths.iter().map(|p| p.to_string()).collect(),
            )]))
        };
        // A write built on an order, sort or Group order since replaced is refused; one on
        // the stored values lands, whatever Groups only one side names.
        use crate::session::config::SortOrder;
        let stored_sort = state.canonical_metadata.read().await.sidebar_view.sort;
        let other_sort = if stored_sort == SortOrder::Name {
            SortOrder::Newest
        } else {
            SortOrder::Name
        };
        for (base, base_sort, base_groups, expected) in [
            (Vec::new(), None, None, StatusCode::CONFLICT),
            (placed.clone(), Some(other_sort), None, StatusCode::CONFLICT),
            (
                placed.clone(),
                None,
                groups(&["y", "x"]),
                StatusCode::CONFLICT,
            ),
            (
                placed.clone(),
                Some(stored_sort),
                groups(&["x", "new", "y"]),
                StatusCode::OK,
            ),
        ] {
            let patch = crate::daemon::WorkspaceOrderingPatch {
                order: Some(Vec::new()),
                repositories: None,
                base: Some(crate::daemon::WorkspaceOrderingBase {
                    order: base,
                    repositories: vec!["/repo/b".into(), "/repo/a".into()],
                }),
                base_sort,
                base_groups,
            };
            let response = update_workspace_ordering(State(state.clone()), Ok(Json(patch)))
                .await
                .into_response();
            assert_eq!(response.status(), expected);
        }
        assert!(crate::session::load_workspace_ordering()?.order.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod shared_recovery_tests {
    use super::*;
    use crate::server::managed::with_managed;
    use crate::server::test_support::managed_control_session;
    use crate::session::{
        RuntimeEvidence, SessionRecoveryAction, SessionRecoveryReason, SessionRecoveryRequest,
    };

    async fn projected(state: &Arc<AppState>, id: &str) -> SessionResponse {
        let workers = state.acp_supervisor.worker_states_snapshot().await;
        let controls = queue_control_states(state).await;
        project_sessions(state, &workers, &controls)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
    }

    async fn partial_output(live: &crate::server::test_support::ManagedControlSession) {
        live.native
            .send(serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"partial native output before failure"}
                    }
                }
            }))
            .await;
    }

    async fn auth_failure(
        live: &mut crate::server::test_support::ManagedControlSession,
        request: &serde_json::Value,
    ) {
        live.native
            .send(serde_json::json!({
                "jsonrpc":"2.0","id":request["id"],"error":{
                    "code":-32603,
                    "message":"Sign in required sk-ant-abcdefghijklmnop1234567890",
                    "data":{"details":"Repair agent authentication","trace":"privateTokenMarker"}
                }
            }))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if matches!(live.client.next_event().await.unwrap(),
                    crate::acp::Event::Stopped { reason, .. } if reason == "prompt_rejected")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    fn qualified_background_agent_active(state: &crate::acp::state::AcpState) -> bool {
        state
            .background_agents
            .iter()
            .any(|agent| agent.resource_ref.is_some() && agent.ended_at.is_none())
    }

    async fn background_agent(
        live: &mut crate::server::test_support::ManagedControlSession,
        agent_id: &str,
        output_file: &str,
    ) {
        let notification = serde_json::json!({
            "jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{
                    "sessionUpdate":"tool_call_update","toolCallId":format!("{agent_id}-tool"),
                    "_meta":{"claudeCode":{"toolName":"Agent","toolResponse":{
                        "agentId":agent_id,"description":"background recovery guard",
                        "prompt":"keep working","resolvedModel":"test-model",
                        "outputFile":output_file,"status":"async_launched"
                    }}}
                }
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                live.native.send(notification.clone()).await;
                loop {
                    let event = live
                        .client
                        .next_event()
                        .await
                        .expect("actual original resource publication");
                    if matches!(&event, crate::acp::Event::BackgroundAgentLaunched {
                        agent_id: observed, ..
                    } if observed == agent_id)
                    {
                        break;
                    }
                }
                let folded = live
                    .state
                    .session_service
                    .fold_control_state(live.id())
                    .await
                    .unwrap();
                if folded.background_agents.iter().any(|agent| {
                    agent.agent_id == agent_id
                        && agent.resource_ref.is_some() == !output_file.is_empty()
                        && agent.ended_at.is_none()
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Native background launch reaches its qualified fold");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn same_refuses_unresolved_queue_without_output_uncertainty_and_preserves_all_input() {
        with_managed(|scope| {
            Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "shared-recovery-queued-input", "claude", None)
                        .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let prompt = live.start_prompt("failed explicit input").await;
                live.finish_prompt(&prompt, Some("provider_failure")).await;
                let folded = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(!folded.operation_output_uncertain);
                assert!(
                    projected(&state, &id)
                        .await
                        .recovery
                        .unwrap()
                        .actions
                        .restart_same
                );
                state
                    .session_service
                    .enqueue_prompt(
                        &id,
                        "unresolved-queue".into(),
                        "do not replay this queued input".into(),
                        Vec::new(),
                        None,
                        Default::default(),
                    )
                    .await
                    .unwrap();
                for pending_initial in [false, true] {
                    if pending_initial {
                        state
                            .session_service
                            .set_pending_initial_turn(
                                &id,
                                "retain blocked initial input".into(),
                                Vec::new(),
                                crate::daemon::PromptOrigin::Unknown,
                            )
                            .await;
                    }
                    let recovery = projected(&state, &id).await.recovery.unwrap();
                    assert!(!recovery.actions.restart_same && recovery.actions.fresh);
                    assert!(!recovery.work_in_progress && recovery.uncertainty.is_none());
                    let original = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    let storage =
                        crate::session::Storage::open_unwatched(&original.source_profile).unwrap();
                    let persisted = storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap();
                    let methods = live.native.requests();
                    let owner = live.client.actual().connected_runner();
                    let response = crate::server::api::sessions::restart_session(
                        State(state.clone()),
                        Path(id.clone()),
                        Default::default(),
                        Ok(Some(Json(crate::daemon::RestartSessionBody {
                            recovery: Some(SessionRecoveryRequest {
                                action: SessionRecoveryAction::Same,
                                expected: recovery.expected,
                            }),
                            ..Default::default()
                        }))),
                    )
                    .await;
                    assert_eq!(response.status(), StatusCode::CONFLICT);
                    let current = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    assert_eq!(
                        serde_json::to_value(&current).unwrap(),
                        serde_json::to_value(&original).unwrap()
                    );
                    let saved = storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap();
                    assert_eq!(
                        serde_json::to_value(saved).unwrap(),
                        serde_json::to_value(persisted).unwrap()
                    );
                    assert_eq!(live.client.actual().connected_runner(), owner);
                    assert_eq!(live.native.requests(), methods);
                    assert!(
                        state
                            .session_service
                            .fold_control_state(&id)
                            .await
                            .unwrap()
                            .connection_ready
                    );
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn qualified_background_work_refuses_concurrent_same_and_fresh() {
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = managed_control_session(
                    scope,
                    "shared-recovery-current-background",
                    // Use the transcript tailer, not the SDK's built-in subagent handling.
                    "gemini",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let prompt = live.start_prompt("failed main turn").await;
                live.finish_prompt(&prompt, Some("provider_failure")).await;
                let output = scope.tempdir();
                let transcript = output.path().join("current-background.jsonl");
                std::fs::write(&transcript, "").unwrap();
                background_agent(
                    &mut live,
                    "current-background",
                    transcript.to_str().unwrap(),
                )
                .await;
                let folded = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(!folded.turn_active && qualified_background_agent_active(&folded));
                assert!(state
                    .acp_event_store
                    .unresolved_background_agent_launches(&id)
                    .unwrap()
                    .iter()
                    .find(|launch| launch.agent_id == "current-background")
                    .expect("actual durable original launch")
                    .witness
                    .is_some());
                let recovery = projected(&state, &id).await.recovery.unwrap();
                assert!(
                    recovery.work_in_progress && recovery.actions.attach && recovery.actions.stop
                );
                assert!(
                    !recovery.actions.restart_same
                        && !recovery.actions.fresh
                        && !recovery.actions.retry_operation
                );
                let original = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                let methods = live.native.requests();
                for action in [SessionRecoveryAction::Same, SessionRecoveryAction::Fresh] {
                    let response = crate::server::api::sessions::restart_session(
                        State(state.clone()),
                        Path(id.clone()),
                        Default::default(),
                        Ok(Some(Json(crate::daemon::RestartSessionBody {
                            recovery: Some(SessionRecoveryRequest {
                                action,
                                expected: recovery.expected.clone(),
                            }),
                            ..Default::default()
                        }))),
                    )
                    .await;
                    assert_eq!(response.status(), StatusCode::CONFLICT);
                    let current = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    assert_eq!(
                        serde_json::to_value(&current).unwrap(),
                        serde_json::to_value(&original).unwrap()
                    );
                    assert_eq!(live.native.requests(), methods);
                    let folded = state.session_service.fold_control_state(&id).await.unwrap();
                    assert!(folded.connection_ready && qualified_background_agent_active(&folded));
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn actual_prompt_failure_reaches_canonical_consumers_without_replacing_its_live_native() {
        with_managed(|scope| {
            Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "shared-recovery-error", "claude", None).await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let owner = live.client.actual().connected_runner();
                let prompt = live.start_prompt("original explicit input").await;
                partial_output(&live).await;
                auth_failure(&mut live, &prompt).await;
                let response = projected(&state, &id).await;
                let recovery = response
                    .recovery
                    .as_ref()
                    .expect("current failure is public");
                assert_eq!(response.acp_session_id.as_deref(), Some(live.sid.as_str()));
                assert_eq!(
                    response.last_error.as_deref(),
                    Some(recovery.diagnostic.as_str())
                );
                assert_eq!(response.last_error_evidence, recovery.evidence);
                assert_eq!(recovery.reason, SessionRecoveryReason::OperationFailed);
                assert_eq!(recovery.runtime, RuntimeEvidence::AcpTransportReady);
                assert_eq!(recovery.evidence.unwrap().runtime, RuntimeEvidence::Unknown);
                assert_eq!(recovery.evidence.unwrap().retryable, None);
                assert_eq!(recovery.evidence.unwrap().origin, None);
                assert!(!recovery
                    .diagnostic
                    .contains("sk-ant-abcdefghijklmnop1234567890"));
                assert!(!recovery.diagnostic.contains("privateTokenMarker"));
                assert!(!recovery.work_in_progress);
                assert!(recovery.uncertainty.is_some());
                assert!(
                    recovery.actions.attach
                        && recovery.actions.restart_same
                        && recovery.actions.stop
                        && recovery.actions.fresh
                );
                assert!(!recovery.actions.retry_operation);
                let before = live.native.requests();
                state.acp_control_cache.forget(&id);
                let reloaded = projected(&state, &id).await;
                assert_eq!(reloaded.recovery, response.recovery);
                assert_eq!(live.native.requests(), before);
                assert_eq!(live.client.actual().connected_runner(), owner);

                let refused = crate::server::api::acp_prompt(
                    State(state.clone()),
                    Path(id.clone()),
                    Default::default(),
                    Ok(Json(crate::acp::protocol::PromptRequest {
                        text: "guarded Retry must not send while delivery is uncertain".into(),
                        attachments: Vec::new(),
                        prompt_id: None,
                        no_revive: false,
                        queued_prompt_id: None,
                        recovery_expected: Some(recovery.expected.clone()),
                    })),
                )
                .await
                .into_response();
                assert_eq!(refused.status(), StatusCode::CONFLICT);
                assert_eq!(live.native.requests(), before);

                // Admitting new work supersedes the error, not opening or replaying the view.
                let next = live.start_prompt("new explicitly composed input").await;
                let rejected = crate::server::api::sessions::restart_session(
                    State(state.clone()),
                    Path(id.clone()),
                    Default::default(),
                    Ok(Some(Json(crate::daemon::RestartSessionBody {
                        recovery: Some(SessionRecoveryRequest {
                            action: SessionRecoveryAction::Same,
                            expected: recovery.expected.clone(),
                        }),
                        ..Default::default()
                    }))),
                )
                .await;
                assert_eq!(rejected.status(), StatusCode::CONFLICT);
                let current = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(current.turn_active && current.connection_ready);
                assert!(current.operation_diagnostic.is_none());
                assert_eq!(live.client.actual().connected_runner(), owner);
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| method.as_str() == "session/prompt")
                        .count(),
                    2
                );
                assert_eq!(next["params"]["sessionId"], live.sid);
                live.finish_prompt(&next, None).await;
                assert!(projected(&state, &id).await.recovery.is_none());
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn same_and_fresh_use_real_qualified_control_paths_without_replaying_or_erasing_history()
    {
        for action in [SessionRecoveryAction::Same, SessionRecoveryAction::Fresh] {
            with_managed(move |scope| Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "shared-explicit-recovery", "claude", None).await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let prompt = live.start_prompt("input that must never be replayed").await;
                partial_output(&live).await;
                live.finish_prompt(&prompt, Some("provider_failure")).await;
                if action == SessionRecoveryAction::Same {
                    background_agent(&mut live, "historical-untracked-launch", "").await;
                    let folded = state.session_service.fold_control_state(&id).await.unwrap();
                    assert!(folded.has_active_background_agent());
                    assert!(!qualified_background_agent_active(&folded));
                }
                if action == SessionRecoveryAction::Fresh {
                    state.session_service.set_pending_initial_turn(
                        &id, "blocked automatic continuation".into(), Vec::new(), crate::daemon::PromptOrigin::Unknown,
                    ).await;
                    state.session_service.enqueue_prompt(
                        &id, "pending-user-input".into(), "pending AoE input".into(),
                        Vec::new(), None, Default::default(),
                    ).await.unwrap();
                }
                let selected = projected(&state, &id).await;
                let recovery = selected.recovery.unwrap();
                let original = state.instances.read().await.iter()
                    .find(|row| row.id == id).unwrap().clone();
                if action == SessionRecoveryAction::Fresh {
                    assert!(!recovery.actions.restart_same && recovery.actions.fresh);
                    let before = serde_json::to_value((
                        &original.pending_initial_turn, &original.queued_prompts,
                    )).unwrap();
                    let refused = crate::server::api::sessions::restart_session(
                        State(state.clone()), Path(id.clone()), Default::default(),
                        Ok(Some(Json(crate::daemon::RestartSessionBody {
                            recovery: Some(SessionRecoveryRequest {
                                action: SessionRecoveryAction::Same,
                                expected: recovery.expected.clone(),
                            }),
                            ..Default::default()
                        }))),
                    ).await;
                    assert_eq!(refused.status(), StatusCode::CONFLICT);
                    let current = state.instances.read().await.iter()
                        .find(|row| row.id == id).unwrap().clone();
                    assert_eq!(serde_json::to_value((
                        &current.pending_initial_turn, &current.queued_prompts,
                    )).unwrap(), before);
                    assert!(original.conversation_state().matches_checkpoint(&current));
                    assert_eq!(original.acp_establishment, current.acp_establishment);
                }
                let store = original.agent_session_binding.as_ref()
                    .and_then(|binding| binding.execution.as_ref())
                    .expect("real Native establishment records its selected store")
                    .stores.first().unwrap();
                std::fs::create_dir_all(store).unwrap();
                let history = store.join("old-native-history.jsonl");
                std::fs::write(&history, b"retained native history").unwrap();
                let expected_sid = if action == SessionRecoveryAction::Same {
                    live.sid.clone()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                let next_sid = expected_sid.clone();
                let original_sid = live.sid.clone();
                let project = original.project_path.clone();
                let (config, replacement) = scope.native_peer(
                    project.into(), "claude", "claude",
                    move |request| match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc":"2.0","id":request["id"],
                            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}
                        })),
                        "session/load" => {
                            assert_eq!(action, SessionRecoveryAction::Same);
                            assert_eq!(request["params"]["sessionId"], original_sid);
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessionId":next_sid}}))
                        }
                        "session/new" => {
                            assert_eq!(action, SessionRecoveryAction::Fresh);
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessionId":next_sid}}))
                        }
                        other => panic!("unexpected recovery Native method: {other}"),
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                let response = crate::server::api::sessions::restart_session(
                    State(state.clone()), Path(id.clone()), Default::default(),
                    Ok(Some(Json(crate::daemon::RestartSessionBody {
                        recovery: Some(SessionRecoveryRequest { action, expected: recovery.expected }),
                        ..Default::default()
                    }))),
                ).await;
                assert!(response.status().is_success(), "recovery returned {}", response.status());
                let resumed = scope.observe_external_resume(id.clone(), events).await;
                resumed.ready().await;
                let current = state.instances.read().await.iter()
                    .find(|row| row.id == id).unwrap().clone();
                assert_eq!(current.acp_session_id.as_deref(), Some(expected_sid.as_str()));
                assert_eq!(current.id, id);
                assert!(current.pending_initial_turn.is_none());
                assert!(current.queued_prompts.is_empty());
                state.session_service.drain_pending_initial_turn(&id).await;
                state.session_service.drain_queued_prompts_once(&id).await;
                assert!(projected(&state, &id).await.recovery.is_none());
                assert_eq!(std::fs::read(&history).unwrap(), b"retained native history");
                assert_eq!(live.native.requests().iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
                assert!(!replacement.requests().iter().any(|method| method == "session/prompt"));
                assert_eq!(replacement.requests().iter().filter(|method| method.as_str() == "session/new").count(),
                    usize::from(action == SessionRecoveryAction::Fresh));
                assert_eq!(replacement.requests().iter().filter(|method| method.as_str() == "session/load").count(),
                    usize::from(action == SessionRecoveryAction::Same));
            })).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unreadable_current_owner_revokes_actions_and_preserves_the_real_error_and_identity() {
        with_managed(|scope| {
            Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "shared-unknown-owner", "claude", None).await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let prompt = live.start_prompt("one explicit input").await;
                partial_output(&live).await;
                live.finish_prompt(&prompt, Some("provider_failure")).await;
                state
                    .session_service
                    .set_pending_initial_turn(
                        &id,
                        "retained blocked continuation".into(),
                        Vec::new(),
                        crate::daemon::PromptOrigin::Unknown,
                    )
                    .await;
                state
                    .session_service
                    .enqueue_prompt(
                        &id,
                        "retained-queue".into(),
                        "retained queued input".into(),
                        Vec::new(),
                        None,
                        Default::default(),
                    )
                    .await
                    .unwrap();
                let input_before = {
                    let rows = state.instances.read().await;
                    let row = rows.iter().find(|row| row.id == id).unwrap();
                    serde_json::to_value((&row.pending_initial_turn, &row.queued_prompts)).unwrap()
                };
                let before = projected(&state, &id).await;
                let path = crate::process::worker_registry::record_path(&id).unwrap();
                struct Restore(std::path::PathBuf, Vec<u8>);
                impl Drop for Restore {
                    fn drop(&mut self) {
                        crate::session::atomic_write(&self.0, &self.1).unwrap();
                    }
                }
                let restore = Restore(path.clone(), std::fs::read(&path).unwrap());
                crate::session::atomic_write(&path, b"privateTokenMarker malformed registry")
                    .unwrap();
                let unknown = projected(&state, &id).await;
                let recovery = unknown.recovery.unwrap();
                assert_eq!(recovery.runtime, RuntimeEvidence::Unknown);
                assert_eq!(unknown.acp_session_id, before.acp_session_id);
                assert_eq!(
                    recovery.diagnostic,
                    before.recovery.as_ref().unwrap().diagnostic
                );
                assert_eq!(
                    recovery.evidence,
                    before.recovery.as_ref().unwrap().evidence
                );
                assert_eq!(
                    recovery.uncertainty,
                    before.recovery.as_ref().unwrap().uncertainty
                );
                assert!(recovery.actions.attach);
                assert!(!recovery.actions.retry_operation && !recovery.actions.restart_same);
                assert!(!recovery.actions.stop && !recovery.actions.fresh);
                let methods = live.native.requests();
                let response = crate::server::api::sessions::restart_session(
                    State(state.clone()),
                    Path(id.clone()),
                    Default::default(),
                    Ok(Some(Json(crate::daemon::RestartSessionBody {
                        recovery: Some(SessionRecoveryRequest {
                            action: SessionRecoveryAction::Fresh,
                            expected: before.recovery.unwrap().expected,
                        }),
                        ..Default::default()
                    }))),
                )
                .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let input_after = {
                    let rows = state.instances.read().await;
                    let row = rows.iter().find(|row| row.id == id).unwrap();
                    serde_json::to_value((&row.pending_initial_turn, &row.queued_prompts)).unwrap()
                };
                assert_eq!(input_after, input_before);
                assert_eq!(live.native.requests(), methods);
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    b"privateTokenMarker malformed registry"
                );
                drop(restore);
            })
        })
        .await;
    }
}

#[cfg(test)]
mod profile_selection_tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn physical_profile_aliases_select_canonical_rows_without_creating_an_alias_owner() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut first = Instance::new("first", "/tmp/profile-first");
        first.source_profile = "canonical".into();
        let mut second = Instance::new("second", "/tmp/profile-second");
        second.source_profile = "other".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "canonical",
            vec![first.clone()],
        );
        crate::server::test_support::seed_instances_on_disk_for_test("other", vec![second.clone()]);
        let state =
            crate::server::test_support::build_test_app_state(vec![first.clone(), second.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        let alias = crate::session::get_profile_dir_path("selected-alias").unwrap();
        std::os::unix::fs::symlink(
            crate::session::get_profile_dir_path("canonical").unwrap(),
            &alias,
        )
        .unwrap();
        for (requested, expected_id, expected_profile) in [
            ("selected-alias", first.id.as_str(), "canonical"),
            ("other", second.id.as_str(), "other"),
        ] {
            let response = list_sessions(
                State(state.clone()),
                axum::extract::Query(ListSessionsQuery {
                    state: Some(crate::session::SessionScope::All),
                    profile: Some(requested.into()),
                }),
                axum::http::HeaderMap::new(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: crate::daemon::SessionsEnvelope = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body.sessions.len(), 1);
            assert_eq!(body.sessions[0].id, expected_id);
            assert_eq!(body.sessions[0].profile, expected_profile);
            assert!(body.sessions[0].recovery.is_none());
        }
        let refused = list_sessions(
            State(state),
            axum::extract::Query(ListSessionsQuery {
                state: None,
                profile: Some("missing".into()),
            }),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    }
}
