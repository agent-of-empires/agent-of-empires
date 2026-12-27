//! Auto start: after a publish, or for a kind whose switch was just turned on,
//! starts the items of opted-in criteria through `start_suggestion`, the same
//! path a click takes.
//!
//! An item is started only when the Start button would need nothing from the
//! user: one linked project, no hooks review, no YOLO preset or always-YOLO agent.
//! Anything else stays a suggestion with a note. Each item is attempted at most
//! once; see `plugin::suggestions::auto`.
use std::collections::HashMap;

use super::*;

/// How the sweep logs and the note it saves begin.
const SKIPPED: &str = "Not auto started: ";

pub(crate) fn spawn(state: &Arc<AppState>) {
    let Some(host) = state.plugin_host.clone() else {
        return;
    };
    let state = state.clone();
    let shutdown = state.shutdown.clone();
    let runner = state.clone();
    runner
        .runtime
        .work
        .spawn("server.suggestions_auto_start", async move {
            // A publish starts a new refresh and refills every allowance; a
            // switch turned on sweeps its kind from what that refresh has left.
            let mut allowance = Allowance::default();
            let mut wakes = host.auto_start_wakes();
            loop {
                tokio::select! {
                    () = host.wait_suggestions_published() => {
                        sweep(&state, &mut allowance).await;
                    }
                    wake = wakes.recv() => match wake {
                        Ok((provider_id, criterion)) => {
                            sweep_pass(
                                &state,
                                &mut allowance,
                                Some((provider_id, criterion)),
                            )
                            .await;
                        }
                        // A dropped wake costs a delay, not a start: the next
                        // publish sweeps every kind.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    },
                    () = shutdown.cancelled() => return,
                }
            }
        });
}

/// Sessions each criterion may still start in the current refresh, by
/// `(provider, criterion)`. A pass for one switch spends from it, so turning a
/// switch on never refills what a publish already spent.
#[derive(Default)]
pub(crate) struct Allowance(HashMap<(String, String), u32>);

impl Allowance {
    /// Left for `key`, `cap` until this refresh spends from it.
    fn left(&mut self, key: (String, String), cap: u32) -> &mut u32 {
        self.0.entry(key).or_insert(cap)
    }
}

/// What a prefill would need from the user, as the note saying so; `Ok` with the
/// Project's path when nothing. Read again at the create, because the item or
/// its preset can change while the sweep awaits a start.
pub(super) fn eligible(
    prefill: &serde_json::Value,
    session: &crate::session::config::SessionConfig,
) -> Result<String, String> {
    let Some(path) = prefill["project"]["path"].as_str() else {
        return Err("no Project is linked to it".into());
    };
    if let Some(reason) = yolo_refusal(prefill, session) {
        return Err(reason.into());
    }
    if prefill["extra_projects"]
        .as_array()
        .is_some_and(|extras| !extras.is_empty())
    {
        return Err("more than one Project is linked to it".into());
    }
    Ok(path.to_string())
}

/// Why the prefill would start in YOLO mode, if it would: its preset or an
/// agent that always runs in YOLO mode.
pub(super) fn yolo_refusal(
    prefill: &serde_json::Value,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static str> {
    if prefill["yolo"].as_bool().unwrap_or(false) {
        return Some("its preset runs the agent in YOLO mode, which needs your approval");
    }
    let tool = prefill["tool"].as_str().unwrap_or_default();
    // An override replaces the plugin's command, and its launch declaration with it.
    let declared = session
        .agent_command_override
        .get(tool)
        .is_none_or(|command| command.trim().is_empty())
        .then(|| {
            crate::plugin::agent_integration::declared_agent(
                crate::plugin::registry(),
                tool,
                session
                    .custom_agents
                    .iter()
                    .filter(|(_, command)| !command.trim().is_empty())
                    .map(|(name, _)| name.as_str()),
            )
        })
        .flatten();
    let launch = declared
        .as_ref()
        .and_then(|agent| agent.contribution().launch.as_ref());
    // Either view, since the spawn may fall back from Structured to Terminal.
    let always_yolo = [
        crate::session::View::Terminal,
        crate::session::View::Structured,
    ]
    .into_iter()
    .any(|view| {
        crate::plugin::agent_integration::runs_always_yolo(
            launch,
            tool,
            view,
            &session.agent_acp_cmd,
            &session.agent_detect_as,
        )
    });
    always_yolo.then_some("its agent always runs in YOLO mode, which needs your approval")
}

/// The settings an auto start launches its agent with: the profile's, with the
/// linked Project's repo config.
pub(super) fn launch_session(
    profile: &str,
    prefill: &serde_json::Value,
) -> crate::session::config::SessionConfig {
    match prefill["project"]["path"].as_str() {
        Some(path) => crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            profile,
            std::path::Path::new(path),
        ),
        None => crate::session::config::profile_config::resolve_config_or_warn(profile),
    }
    .session
}

/// What Start would need from the user, as the note saying so; `Ok` with the
/// Project's path when nothing.
fn needs_nothing(
    host: &crate::plugin::host::PluginHost,
    provider: &Provider,
    id: &str,
    profile: &str,
) -> Result<String, String> {
    let prefill = match prefill_for(host, provider, id, None) {
        Ok(Some(Ok(prefill))) => prefill,
        Ok(Some(Err(PrepareRefusal::Stale))) | Ok(None) => {
            return Err("it is no longer open".into())
        }
        Ok(Some(Err(PrepareRefusal::PromptTooLong))) => {
            return Err(format!(
                "its prompt exceeds {} bytes",
                crate::session::MAX_INITIAL_PROMPT_BYTES
            ))
        }
        Ok(Some(Err(PrepareRefusal::Registry(error)))) => {
            return Err(format!("the projects could not be read ({error})"))
        }
        Err(error) => return Err(error.to_string()),
    };
    let path = eligible(&prefill, &launch_session(profile, &prefill))?;
    let review = super::super::sessions::review_start_trust(profile, std::path::Path::new(&path))
        .map_err(|error| error.to_string())?;
    if review.hooks_need_trust || review.mcp_need_trust {
        return Err("the project's hooks need a review first".into());
    }
    Ok(path)
}

/// The admitted Project of an auto start, as the Session's own path: the same
/// path a start in place uses. A worktree Session's own path is the worktree it
/// was given, so a row adopted without one falls back to the repo it came from.
fn project_of(instance: &crate::session::Instance) -> &str {
    instance
        .worktree_info
        .as_ref()
        .map_or(instance.project_path.as_str(), |worktree| {
            worktree.main_repo_path.as_str()
        })
}

/// Whether an auto-started Session holds one of its Project's slots. Under
/// `retained`, every un-archived Session the kind started holds one until
/// archived or trashed, except rows without a Project path, which keep live
/// counting. Otherwise:
///
/// A create still in flight in this process holds its slot from the row alone:
/// the Session is absent from the inventory, or reads `Idle`, until its first
/// turn begins. So does a Session whose initial turn is still queued, whatever
/// its status: the window a sweep could otherwise count zero in is the one
/// where the turn has been handed off but not yet delivered, and a failed
/// launch retries that turn once a worker is live again. A turn that failed
/// delivery is not queued work, and a Session the user stopped or parked has
/// nobody to deliver it, so neither holds a slot: once the turn has begun the
/// Session's own status decides. A row whose create is not in flight here is a
/// crash's, and the Session's own state decides instead.
fn holds_slot(
    start: &suggestions::AutoSession,
    instances: &[crate::session::Instance],
    retained: bool,
    deliverable: &impl Fn(&str, &crate::session::PendingInitialTurn) -> bool,
) -> bool {
    if start.pending && suggestions::is_starting(&start.session_id) {
        return true;
    }
    let Some(instance) = instances
        .iter()
        .find(|instance| instance.id == start.session_id)
    else {
        return false;
    };
    if retained && start.project_path.is_some() {
        return !instance.is_trashed() && !instance.is_archived();
    }
    if instance.is_trashed() || instance.is_archived() || instance.is_snoozed() {
        return false;
    }
    instance.counts_toward_plugin_session_cap()
        || (!instance.is_idle_dormant()
            && (queued_first_turn(instance, deliverable) || handed_off_first_turn(instance)))
}

/// A first turn still queued for delivery, which its create or a retry will
/// soon send. A stopped Session or a turn the drains suppress holds nothing.
fn queued_first_turn(
    instance: &crate::session::Instance,
    deliverable: &impl Fn(&str, &crate::session::PendingInitialTurn) -> bool,
) -> bool {
    instance.status != crate::session::Status::Stopped
        && instance
            .pending_initial_turn
            .as_ref()
            .is_some_and(|turn| turn.error.is_none() && deliverable(&instance.id, turn))
}

/// A delivered first turn whose completion has not been observed yet.
fn handed_off_first_turn(instance: &crate::session::Instance) -> bool {
    instance
        .first_turn_handoff
        .as_ref()
        .is_some_and(|handoff| handoff.delivered && !handoff.expired())
        && matches!(
            instance.status,
            crate::session::Status::Idle
                | crate::session::Status::Unknown
                | crate::session::Status::Starting
                | crate::session::Status::Creating
        )
}

/// The Sessions of `started` that hold a slot, counted per Project. Under
/// `retained`, every un-archived Session with a Project path holds one until
/// archived or trashed; rows without one keep live counting. Otherwise a
/// Session the daemon no longer runs, or one parked by the user, holds no slot.
fn in_flight_per_project(
    started: &[suggestions::AutoSession],
    instances: &[crate::session::Instance],
    retained: bool,
    deliverable: &impl Fn(&str, &crate::session::PendingInitialTurn) -> bool,
) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for start in started
        .iter()
        .filter(|start| holds_slot(start, instances, retained, deliverable))
    {
        let instance = instances
            .iter()
            .find(|instance| instance.id == start.session_id);
        // The path the sweep admitted it under, not the one the Session ended up
        // in: a worktree Session is counted against the Project it came from.
        let project = match (start.project_path.as_deref(), instance) {
            (Some(path), _) => path,
            (None, Some(instance)) => project_of(instance),
            // A pending row with neither is not one this build wrote.
            (None, None) => continue,
        };
        *counts.entry(project.to_string()).or_insert(0) += 1;
    }
    counts
}

/// The Sessions whose attribution is stale: the daemon no longer has them, or a
/// claim a crash left behind. A claim this process is still provisioning keeps
/// its row, however long its create runs.
fn stale_attributions(
    started: &[suggestions::AutoSession],
    instances: &[crate::session::Instance],
) -> Vec<String> {
    started
        .iter()
        .filter(|start| {
            if instances.iter().any(|i| i.id == start.session_id) {
                return false;
            }
            !start.pending || !suggestions::is_starting(&start.session_id)
        })
        .map(|start| start.session_id.clone())
        .collect()
}

/// The Sessions whose attribution is stale, or `None` when the inventory they
/// were read against is not a complete one. A reload merges its inventory before
/// it publishes the health that clears it, so both are read under the
/// publication guard: a Session missing from that merge is not a gone one.
async fn stale_in_a_complete_inventory(
    state: &AppState,
    started: &[suggestions::AutoSession],
) -> Option<Vec<String>> {
    let _publication = state.publication.read().await;
    let instances = state.instances.read().await;
    let gone = stale_attributions(started, &instances);
    (*state.canonical_health.read().await == crate::daemon::RuntimeHealth::Healthy).then_some(gone)
}

/// The error code and message of a refused or failed start.
async fn failure(response: axum::response::Response) -> (String, String) {
    let (status, body) = super::response_json(response)
        .await
        .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, json!({})));
    (
        body["error"].as_str().unwrap_or_default().to_string(),
        body["message"].as_str().map_or_else(
            || format!("the Session could not be created ({status})"),
            String::from,
        ),
    )
}

async fn run<T: Send + 'static>(
    host: &Arc<crate::plugin::host::PluginHost>,
    f: impl FnOnce(&rusqlite::Connection, &str) -> T + Send + 'static,
) -> Option<T> {
    let host = host.clone();
    match tokio::task::spawn_blocking(move || host.with_suggestions_db(f)).await {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(target: "plugin.suggestions", %error, "auto start task failed");
            None
        }
    }
}

/// One pass over every provider with a criterion on auto start, as after a
/// publish, which starts a new refresh and so refills every allowance.
pub(crate) async fn sweep(state: &Arc<AppState>, allowance: &mut Allowance) {
    *allowance = Allowance::default();
    sweep_pass(state, allowance, None).await;
}

/// One pass over every criterion, or over `only` alone when a switch was just
/// turned on.
async fn sweep_pass(
    state: &Arc<AppState>,
    allowance: &mut Allowance,
    only: Option<(String, String)>,
) {
    // CityHall refuses `/api/suggestions/start`, so the sweep must not start what that route would refuse.
    if state.read_only || state.cityhall_mode {
        return;
    }
    let Some(host) = state.plugin_host.clone() else {
        return;
    };
    let profile = host.suggestions_profile();
    let Some(Ok(enabled)) = run(&host, suggestions::auto_starts).await else {
        return;
    };
    let Some(Ok(switched_on)) = run(&host, suggestions::enabled_providers).await else {
        return;
    };
    for provider in suggestions::providers() {
        if only
            .as_ref()
            .is_some_and(|(only_provider, _)| *only_provider != provider.id)
        {
            continue;
        }
        if !switched_on.contains(&provider.id) {
            tracing::debug!(
                target: "plugin.suggestions",
                provider = %provider.id, "auto start skipped: the provider is switched off"
            );
            continue;
        }
        // Every push wakes a sweep and a started session can push again, so no cap would bind.
        if provider.id == suggestions::AGENT_PROVIDER_ID {
            continue;
        }
        let mut criteria: Vec<(String, suggestions::AutoStart)> = enabled
            .iter()
            .filter(|((provider_id, _), _)| *provider_id == provider.id)
            .map(|((_, criterion), start)| (criterion.clone(), *start))
            .filter(|(criterion, _)| {
                only.as_ref()
                    .is_none_or(|(_, only_criterion)| only_criterion == criterion)
            })
            .collect();
        criteria.sort_by(|(left, _), (right, _)| left.cmp(right));
        if criteria.is_empty() {
            continue;
        }
        let mut skips: Vec<(String, String)> = Vec::new();
        // A pass that could not read a complete inventory has no full picture of
        // the items, so its notes are not the whole set.
        let mut swept = true;
        for (criterion, start) in &criteria {
            swept &= sweep_criterion(
                state,
                &host,
                &provider,
                &profile,
                (criterion, *start),
                allowance,
                &mut skips,
            )
            .await;
        }
        // A pass for one kind leaves the notes the other kinds' last pass wrote.
        let (provider_id, prune) = (provider.id.clone(), only.is_none() && swept);
        run(&host, move |conn, profile| {
            suggestions::set_auto_skips(conn, profile, &provider_id, &skips, prune)
        })
        .await;
    }
}

async fn sweep_criterion(
    state: &Arc<AppState>,
    host: &Arc<crate::plugin::host::PluginHost>,
    provider: &Provider,
    profile: &str,
    (criterion, start): (&str, suggestions::AutoStart),
    allowance: &mut Allowance,
    skips: &mut Vec<(String, String)>,
) -> bool {
    let suggestions::AutoStart {
        cap,
        in_flight: in_flight_limit,
        retained,
    } = start;
    let live_ids: std::collections::HashSet<String> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|inst| !inst.is_trashed())
            .map(|inst| inst.id.clone())
            .collect()
    };
    let candidates = {
        let (provider_id, criterion) = (provider.id.clone(), criterion.to_string());
        run(host, move |conn, profile| {
            let provider = find_provider(&provider_id)?;
            suggestions::auto_candidates(conn, profile, &provider, &criterion, &|id| {
                live_ids.contains(id)
            })
            .ok()
        })
        .await
        .flatten()
        .unwrap_or_default()
    };
    // What this kind already has running in each Project, plus what this pass
    // starts, since a publish is not due before these creates land.
    let started = {
        let (provider_id, key) = (provider.id.clone(), criterion.to_string());
        match run(host, move |conn, profile| {
            suggestions::auto_sessions(conn, profile, &provider_id, &key)
        })
        .await
        {
            Some(Ok(started)) => started,
            // Counting nothing here would start above the limit for every Project,
            // so the kind starts none this pass.
            failed => {
                tracing::warn!(
                    target: "plugin.suggestions",
                    criterion,
                    "auto start skipped: the Sessions it started could not be read: {failed:?}"
                );
                return false;
            }
        }
    };
    // A degraded reload reads part of the Session inventory at most: taking a
    // missing Session for a gone one would drop its attribution, and a create
    // would be refused after the once-only ledger had spent the item.
    let Some(gone) = stale_in_a_complete_inventory(state, &started).await else {
        tracing::warn!(
            target: "plugin.suggestions",
            criterion,
            "auto start skipped: the Session inventory is incomplete"
        );
        return false;
    };
    if !gone.is_empty() {
        run(host, move |conn, profile| {
            suggestions::forget_auto_sessions(conn, profile, &gone)
        })
        .await;
    }
    // What this pass starts itself, since a publish is not due before these
    // creates land.
    let mut reserved: HashMap<String, usize> = HashMap::new();
    let remaining = allowance.left((provider.id.clone(), criterion.to_string()), cap);
    for item in candidates {
        let checked = {
            let (host, provider, id, profile) = (
                host.clone(),
                find_provider(&provider.id),
                item.id.clone(),
                profile.to_string(),
            );
            tokio::task::spawn_blocking(move || match provider {
                Some(provider) => needs_nothing(&host, &provider, &id, &profile),
                None => Err("its plugin is no longer active".into()),
            })
            .await
        };
        let mut project = None;
        let skip = match checked {
            Ok(Ok(path)) => {
                if *remaining == 0 {
                    Some(format!("the limit of {cap} per refresh was reached"))
                } else {
                    // Read at each admission: a Session that started running
                    // while this pass awaited a create holds a slot too.
                    let held = {
                        let instances = state.instances.read().await;
                        let deliverable = |id: &str, turn: &crate::session::PendingInitialTurn| {
                            state.session_service.turn_is_deliverable(id, turn)
                        };
                        in_flight_per_project(&started, &instances, retained, &deliverable)
                            .get(&path)
                            .copied()
                            .unwrap_or(0)
                    } + reserved.get(&path).copied().unwrap_or(0);
                    if held >= in_flight_limit as usize {
                        Some(if retained {
                            format!(
                                "the limit of {in_flight_limit} in flight in that Project was reached; archiving or trashing finished Sessions frees a slot"
                            )
                        } else {
                            format!(
                                "the limit of {in_flight_limit} in flight in that Project was reached"
                            )
                        })
                    } else {
                        project = Some(path);
                        None
                    }
                }
            }
            Ok(Err(reason)) => Some(reason),
            Err(error) => Some(error.to_string()),
        };
        if let Some(reason) = skip {
            tracing::debug!(
                target: "plugin.suggestions",
                provider = %provider.id, item = %item.id, %reason, "auto start skipped"
            );
            skips.push((item.id, format!("{SKIPPED}{reason}")));
            continue;
        }
        // Recorded before the create: a crash or a failed create must not start it twice.
        // The claim rechecks the exact occurrence the sweep selected, so a
        // publish between admission and claim cannot spend it on another item.
        let occurrence = suggestions::trigger_hash(&item);
        let selected = item.clone();
        let claim_provider = provider.clone();
        let claim_criterion = criterion.to_string();
        let attempt = run(host, move |conn, profile| {
            suggestions::claim_auto_occurrence(
                conn,
                profile,
                &claim_provider,
                &claim_criterion,
                &selected,
            )
            .unwrap_or(None)
        })
        .await
        .flatten();
        let Some(attempt) = attempt else {
            continue;
        };
        *remaining -= 1;
        // The admitted path travels with the start, so a relink between the two
        // reads is refused rather than charged to the wrong Project.
        let auto = project
            .as_ref()
            .map(|project_path| suggestions::AutoOrigin {
                criterion: criterion.to_string(),
                project_path: project_path.clone(),
                attempt: Some(attempt),
                occurrence: Some(occurrence),
            });
        let response = super::start_suggestion_with(
            state,
            Ok(Json(StartBody {
                expected_profile: None,
                provider_id: provider.id.clone(),
                id: item.id.clone(),
                project: None,
                approve_hooks: false,
                review_fingerprint: None,
            })),
            auto,
            None,
            None,
        )
        .await;
        let status = response.status();
        if status == StatusCode::CREATED {
            if let Some(path) = project {
                *reserved.entry(path).or_insert(0) += 1;
            }
            tracing::debug!(
                target: "plugin.suggestions",
                provider = %provider.id, item = %item.id, "auto started"
            );
            continue;
        }
        // A create that failed after persisting the Session, as a publish can,
        // still holds its slot; only a refusal leaves nothing behind.
        if !status.is_client_error() {
            if let Some(path) = project {
                *reserved.entry(path).or_insert(0) += 1;
            }
        }
        let (code, reason) = failure(response).await;
        // Started by hand between the check and the create.
        if code == "already_started" {
            continue;
        }
        // A rename can move the attempt while the start still asks for the old id.
        if code == "stale_suggestion" {
            let provider_id = provider.id.clone();
            run(host, move |conn, profile| {
                suggestions::release_auto_attempt(conn, profile, &provider_id, attempt)
            })
            .await;
            continue;
        }
        // The item or its preset started needing the user between admission and
        // the create. The attempt stays spent, so record the reason with it: the
        // next full pass has no candidate for this item left and would prune the
        // note away.
        if code == "eligibility_changed" {
            let note = format!("{SKIPPED}{reason}");
            skips.push((item.id.clone(), note.clone()));
            let provider_id = provider.id.clone();
            run(host, move |conn, profile| {
                suggestions::fail_auto_attempt(conn, profile, &provider_id, attempt, &note)
            })
            .await;
            continue;
        }
        // The Project was relinked between admission and the create, so nothing
        // was made. Free the attempt instead of spending it on that race, and
        // say why the item stayed a suggestion.
        if code == "project_changed" {
            skips.push((
                item.id.clone(),
                format!("{SKIPPED}its Project changed; the next refresh tries it again"),
            ));
            let provider_id = provider.id.clone();
            run(host, move |conn, profile| {
                suggestions::release_auto_attempt(conn, profile, &provider_id, attempt)
            })
            .await;
            continue;
        }
        tracing::debug!(
            target: "plugin.suggestions",
            provider = %provider.id, item = %item.id, %reason, "auto start failed"
        );
        let provider_id = provider.id.clone();
        let note = format!("Auto start failed: {reason}. Start it by hand.");
        run(host, move |conn, profile| {
            suggestions::fail_auto_attempt(conn, profile, &provider_id, attempt, &note)
        })
        .await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A switch turned on mid-refresh spends what the last publish left; it does
    /// not hand the kind its cap again. Only a publish refills.
    #[test]
    fn an_allowance_last_a_refresh_and_a_publish_refills_it() {
        let key = (String::from("acme.github"), String::from("assigned"));
        let mut allowance = Allowance::default();
        *allowance.left(key.clone(), 3) -= 2;
        assert_eq!(
            *allowance.left(key.clone(), 3),
            1,
            "a second pass keeps the rest"
        );
        assert_eq!(
            *allowance.left(key.clone(), 5),
            1,
            "a cap change does not refill"
        );
        allowance = Allowance::default();
        assert_eq!(*allowance.left(key.clone(), 3), 3, "a publish refills");
    }

    /// An agent that always runs in YOLO mode is never started unattended, even
    /// when its preset leaves YOLO off. A plugin agent says so in its launch declaration.
    #[test]
    #[serial_test::serial]
    fn an_always_yolo_agent_is_not_auto_started() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::test_support::install_agent_plugin(
            "acme.yolo",
            "id = \"acme.yolo\"\nname = \"Y\"\nversion = \"1.0.0\"\napi_version = 21\n\
             [[agent_integrations]]\ntool = \"zzyolo\"\ncommand = \"zzyolo\"\n\
             [agent_integrations.launch.yolo]\nkind = \"always\"\n",
        );
        let prefill = |tool: &str| serde_json::json!({ "project": { "path": "/repo" }, "tool": tool, "yolo": false });
        let session = Default::default();
        assert!(eligible(&prefill("pi"), &session).is_err());
        assert!(eligible(&prefill("zzyolo"), &session).is_err());
        assert_eq!(eligible(&prefill("claude"), &session), Ok("/repo".into()));
    }

    fn running(id: &str, project_path: Option<&str>) -> suggestions::AutoSession {
        suggestions::AutoSession {
            session_id: id.into(),
            project_path: project_path.map(str::to_string),
            pending: false,
        }
    }

    fn running_instance(id: &str, main_repo: Option<&str>) -> crate::session::Instance {
        let mut instance = crate::session::Instance::new("live", "/tmp/aoe-worktree/live");
        instance.id = id.into();
        instance.status = crate::session::Status::Running;
        instance.worktree_info = main_repo.map(|main_repo_path| crate::session::WorktreeInfo {
            branch: "b".into(),
            main_repo_path: main_repo_path.into(),
            managed_by_aoe: false,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        instance
    }

    /// A worktree Session is counted against the Project its start was admitted
    /// under, even when that Project is itself a linked worktree of the repo the
    /// Session records.
    #[test]
    fn a_worktree_session_counts_under_the_project_it_was_admitted_for() {
        let started = [running("w", Some("/repos/linked-worktree"))];
        let instances = [running_instance("w", Some("/repos/main"))];
        assert_eq!(
            in_flight_per_project(&started, &instances, false, &|_, _| true),
            HashMap::from([(String::from("/repos/linked-worktree"), 1)])
        );
    }

    fn pending(id: &str) -> suggestions::AutoSession {
        suggestions::AutoSession {
            session_id: id.into(),
            project_path: Some("/repos/main".into()),
            pending: true,
        }
    }

    /// A create in flight holds its Project's slot from the row alone, and so
    /// does a Session whose first turn was queued or delivered and not finished.
    #[test]
    fn an_admitted_session_holds_its_project_until_its_first_turn_ends() {
        let held = |start: &suggestions::AutoSession, instances: &[crate::session::Instance]| {
            in_flight_per_project(std::slice::from_ref(start), instances, false, &|_, _| true)
        };
        let one = HashMap::from([(String::from("/repos/main"), 1)]);

        // The create has not persisted the Session yet, so the inventory is empty.
        let start = pending("s");
        let creating = suggestions::mark_starting("s");
        assert_eq!(held(&start, &[]), one, "a create in flight holds the slot");
        drop(creating);
        assert_eq!(
            held(&start, &[]),
            HashMap::new(),
            "a claim no create here is running is a crash's"
        );

        // Persisted, but Idle until its task reaches the worker.
        let mut idle = running_instance("s", None);
        idle.status = crate::session::Status::Idle;
        idle.pending_initial_turn = Some(crate::session::PendingInitialTurn::for_test("fix it"));
        let settled = suggestions::AutoSession {
            pending: false,
            ..pending("s")
        };
        assert_eq!(
            held(&settled, std::slice::from_ref(&idle)),
            one,
            "an Idle Session with an undelivered task holds the slot"
        );

        // A stopped Session's queued turn has nobody to deliver it, even without
        // the structured stop's dormant marker.
        let mut stopped = idle.clone();
        stopped.status = crate::session::Status::Stopped;
        assert_eq!(
            held(&settled, std::slice::from_ref(&stopped)),
            HashMap::new(),
            "a stopped Session frees the slot its queued turn would hold"
        );

        // Handed off before completion can arrive: the marker holds the slot.
        idle.pending_initial_turn = None;
        idle.arm_first_turn_handoff("turn");
        idle.mark_first_turn_delivered();
        assert_eq!(
            held(&settled, std::slice::from_ref(&idle)),
            one,
            "a handed-off turn holds the slot until it finishes"
        );

        // An early idle-looking poll before the turn starts keeps the slot until
        // the delivery bound expires.
        idle.status = crate::session::Status::Idle;
        idle.note_terminal_first_turn_status(crate::session::Status::Starting);
        assert_eq!(
            held(&settled, std::slice::from_ref(&idle)),
            one,
            "an early Idle does not replace the delivered turn"
        );

        // The turn began and ended.
        idle.status = crate::session::Status::Running;
        idle.note_terminal_first_turn_status(crate::session::Status::Idle);
        idle.status = crate::session::Status::Idle;
        idle.note_terminal_first_turn_status(crate::session::Status::Running);
        assert_eq!(
            held(&settled, std::slice::from_ref(&idle)),
            HashMap::new(),
            "the turn's own completion frees the slot"
        );

        // A turn that starts and ends between terminal polls still frees it once
        // the delivery bound expires.
        let mut missed = running_instance("s", None);
        missed.status = crate::session::Status::Idle;
        missed.arm_first_turn_handoff("turn");
        missed.mark_first_turn_delivered();
        missed.first_turn_handoff.as_mut().unwrap().delivered_at = Some(
            std::time::Instant::now()
                .checked_sub(crate::session::FirstTurnHandoff::MAX_AGE)
                .unwrap(),
        );
        assert_eq!(
            held(&settled, std::slice::from_ref(&missed)),
            HashMap::new(),
            "the expired claim frees a turn the poll never saw active"
        );
        missed.note_terminal_first_turn_status(crate::session::Status::Idle);
        assert!(missed.first_turn_handoff.is_none());

        // An unclassifiable status releases the claim at the same bound.
        let mut unknown = running_instance("s", None);
        unknown.status = crate::session::Status::Unknown;
        unknown.arm_first_turn_handoff("turn");
        unknown.mark_first_turn_delivered();
        assert_eq!(
            held(&settled, std::slice::from_ref(&unknown)),
            one,
            "a fresh Unknown claim holds the slot"
        );
        unknown.first_turn_handoff.as_mut().unwrap().delivered_at = Some(
            std::time::Instant::now()
                .checked_sub(crate::session::FirstTurnHandoff::MAX_AGE)
                .unwrap(),
        );
        assert_eq!(
            held(&settled, std::slice::from_ref(&unknown)),
            HashMap::new(),
            "an expired Unknown claim releases the slot"
        );
        unknown.note_terminal_first_turn_status(crate::session::Status::Unknown);
        assert!(unknown.first_turn_handoff.is_none());

        // A completed structured turn releases its marker on the Idle event.
        let mut structured = running_instance("s", None);
        structured.status = crate::session::Status::Idle;
        structured.arm_first_turn_handoff("turn");
        structured.mark_first_turn_delivered();
        structured.note_structured_first_turn_status();
        assert_eq!(
            held(&settled, std::slice::from_ref(&structured)),
            HashMap::new(),
            "a structured completion releases the slot"
        );

        // A stopped Session frees the slot its handoff held.
        let mut handed = running_instance("s", None);
        handed.status = crate::session::Status::Idle;
        handed.arm_first_turn_handoff("turn");
        handed.mark_first_turn_delivered();
        handed.status = crate::session::Status::Stopped;
        assert_eq!(
            held(&settled, std::slice::from_ref(&handed)),
            HashMap::new(),
            "a stopped Session frees the slot its handoff held"
        );

        // A turn that failed delivery is not queued work, so it holds nothing.
        let mut failed = running_instance("s", None);
        failed.status = crate::session::Status::Idle;
        failed.pending_initial_turn = Some(crate::session::PendingInitialTurn::for_test("fix it"));
        failed.pending_initial_turn.as_mut().unwrap().error =
            Some("the agent never reached its prompt".into());
        assert_eq!(
            held(&settled, std::slice::from_ref(&failed)),
            HashMap::new(),
            "an undeliverable turn frees the slot"
        );

        // A failed launch retries its queued turn once a worker is live, so it
        // keeps the slot its retry will need.
        failed.status = crate::session::Status::Error;
        failed.pending_initial_turn.as_mut().unwrap().error = None;
        assert_eq!(
            held(&settled, std::slice::from_ref(&failed)),
            one,
            "an Error Session with a deliverable turn keeps its slot"
        );

        // A suppressed consumed turn is not queued work either.
        assert_eq!(
            in_flight_per_project(
                std::slice::from_ref(&settled),
                std::slice::from_ref(&failed),
                false,
                &|_, _| false,
            ),
            HashMap::new(),
            "a turn the drains suppress frees the slot"
        );

        // A stop leaves the turn queued but dormant, and nothing delivers it.
        failed.status = crate::session::Status::Stopped;
        failed.mark_idle_dormant();
        assert_eq!(
            held(&settled, std::slice::from_ref(&failed)),
            HashMap::new(),
            "a stopped Session frees the slot its turn would have held"
        );

        // A Session the user parked keeps no slot, even with a task queued.
        let mut parked = idle;
        parked.pending_initial_turn = Some(crate::session::PendingInitialTurn::for_test("fix it"));
        parked.trash();
        assert_eq!(
            held(&settled, std::slice::from_ref(&parked)),
            HashMap::new()
        );
    }

    /// A row adopted without a Project path is keyed as the Session is laid out,
    /// and a Session that is parked or gone holds no slot.
    #[test]
    fn an_adopted_row_falls_back_to_the_sessions_own_path() {
        let started = [
            running("worktree", None),
            running("in-place", None),
            running("trashed", None),
            running("gone", Some("/repos/main")),
        ];
        let mut parked = running_instance("trashed", Some("/repos/main"));
        parked.trash();
        let instances = [
            running_instance("worktree", Some("/repos/main")),
            running_instance("in-place", None),
            parked,
        ];
        assert_eq!(
            in_flight_per_project(&started, &instances, false, &|_, _| true),
            HashMap::from([
                (String::from("/repos/main"), 1),
                (String::from("/tmp/aoe-worktree/live"), 1),
            ])
        );
    }

    /// Under `retained`, finished Sessions hold their Project's slot until the
    /// user archives or trashes them.
    #[test]
    fn retained_counts_finished_sessions_until_archived_or_trashed() {
        let started = [
            running("idle", Some("/tmp/aoe-worktree/live")),
            running("archived", Some("/tmp/aoe-worktree/live")),
            running("trashed", Some("/tmp/aoe-worktree/live")),
        ];
        let mut idle = running_instance("idle", None);
        idle.status = crate::session::Status::Idle;
        let mut archived = running_instance("archived", None);
        archived.archive();
        let mut trashed = running_instance("trashed", None);
        trashed.trash();
        let instances = [idle, archived, trashed];
        assert_eq!(
            in_flight_per_project(&started, &instances, true, &|_, _| true),
            HashMap::from([(String::from("/tmp/aoe-worktree/live"), 1)])
        );
        assert_eq!(
            in_flight_per_project(&started, &instances, false, &|_, _| true),
            HashMap::new(),
            "live counting still frees an idle Session"
        );
    }

    /// An ambiguous adopted row (no recorded Project path) keeps live counting
    /// even under `retained`, so a finished Session it may have mis-attributed
    /// does not exhaust the Project's limit.
    #[test]
    fn an_ambiguous_adopted_row_uses_live_counting_even_when_retained() {
        let started = [running("idle", None)];
        let mut idle = running_instance("idle", None);
        idle.status = crate::session::Status::Idle;
        let instances = [idle];
        assert_eq!(
            in_flight_per_project(&started, &instances, true, &|_, _| true),
            HashMap::new(),
            "an ambiguous adopted row frees its slot once the Session idles"
        );
    }
}
