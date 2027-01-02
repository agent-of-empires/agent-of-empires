//! Shared live-terminal readiness, rescue and WebSocket close helpers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};

use super::AppState;

pub(super) fn legacy_tool_scope(
    rows: &[crate::session::Instance],
    raw_tools: &std::collections::HashMap<String, Vec<String>>,
) -> crate::tmux::LegacyToolScope {
    let mut tool_names: Vec<_> = raw_tools.values().flatten().cloned().collect();
    tool_names.extend(rows.iter().flat_map(|row| {
        row.auxiliary
            .iter()
            .filter_map(|observation| match &observation.target {
                crate::session::AuxiliaryTarget::Tool { tool_name } => Some(tool_name.clone()),
                _ => None,
            })
    }));
    tool_names.sort_unstable();
    tool_names.dedup();
    crate::tmux::LegacyToolScope {
        rows: rows
            .iter()
            .map(|row| {
                (
                    row.source_profile.clone(),
                    row.id.clone(),
                    crate::tmux::Session::generate_name(&row.id, &row.title),
                )
            })
            .collect(),
        tools: tool_names
            .into_iter()
            .map(|name| {
                let prefix = crate::tmux::ToolSession::name_prefix(&name);
                (name, prefix)
            })
            .collect(),
    }
}

pub(super) fn legacy_tool_scope_for_panes(
    rows: &[crate::session::Instance],
    raw_tools: &std::collections::HashMap<String, Vec<String>>,
    panes: Option<&std::collections::HashMap<String, crate::tmux::PaneMetadata>>,
) -> Option<crate::tmux::LegacyToolScope> {
    let panes = panes?;
    panes
        .iter()
        .any(|(name, pane)| {
            name.starts_with(crate::tmux::TOOL_PREFIX)
                && matches!(pane.tool_owner, crate::tmux::ToolPaneOwner::Unmarked)
        })
        .then(|| legacy_tool_scope(rows, raw_tools))
}

pub(super) fn observe_auxiliary(
    id: &str,
    title: &str,
    target: &crate::session::AuxiliaryTarget,
    panes: Option<&std::collections::HashMap<String, crate::tmux::PaneMetadata>>,
    profile: &str,
    legacy_scope: Option<&crate::tmux::LegacyToolScope>,
) -> crate::session::PaneObservation {
    use crate::session::{AuxiliaryTarget, PaneObservation};
    let Some(panes) = panes else {
        return PaneObservation::default();
    };
    let metadata = match target {
        AuxiliaryTarget::Host { index } => {
            crate::tmux::TerminalSession::metadata_in(id, title, *index, panes)
        }
        AuxiliaryTarget::Container { index } => {
            crate::tmux::ContainerTerminalSession::metadata_in(id, title, *index, panes)
        }
        AuxiliaryTarget::Tool { tool_name } => {
            let owned = crate::tmux::ToolSession::metadata_in(id, title, tool_name, panes);
            if owned.is_err() {
                if let Some(scope) = legacy_scope {
                    if let Ok(Some((name, metadata))) = crate::tmux::ToolSession::legacy_metadata_in(
                        id, title, tool_name, profile, panes, scope,
                    ) {
                        if let (Ok(identity), Some(server)) = (
                            crate::tmux::ToolSession::legacy_identity(metadata),
                            metadata.server.as_ref(),
                        ) {
                            return PaneObservation {
                                state: crate::session::PanePresence::Unknown,
                                tmux_session: Some(name.to_owned()),
                                legacy_tool: Some(crate::session::LegacyToolObservation {
                                    identity,
                                    server: server.clone(),
                                }),
                            };
                        }
                    }
                }
            }
            owned
        }
    };
    observe_metadata(metadata)
}

fn observe_metadata(
    metadata: anyhow::Result<Option<(std::borrow::Cow<'_, str>, &crate::tmux::PaneMetadata)>>,
) -> crate::session::PaneObservation {
    use crate::session::{PaneObservation, PanePresence};
    match metadata {
        Ok(Some((name, metadata))) => PaneObservation {
            state: if metadata.pane_dead {
                PanePresence::Dead
            } else {
                PanePresence::Alive
            },
            tmux_session: Some(name.into_owned()),
            legacy_tool: None,
        },
        Ok(None) => PaneObservation {
            state: PanePresence::Absent,
            tmux_session: None,
            legacy_tool: None,
        },
        Err(_) => PaneObservation::default(),
    }
}

fn sample_agent(
    instance: &mut crate::session::Instance,
    panes: Option<&std::collections::HashMap<String, crate::tmux::PaneMetadata>>,
) {
    let metadata = if instance.is_structured() {
        Ok(None)
    } else if let Some(panes) = panes {
        crate::tmux::agent_pane_metadata_in(panes, &instance.id, &instance.title)
    } else {
        instance.agent_pane = Default::default();
        instance.agent_pane_physical = None;
        return;
    };
    instance.agent_pane_physical = metadata.as_ref().ok().and_then(|sample| {
        let (_, pane) = sample.as_ref()?;
        let server = pane.server.as_ref()?;
        let mut identity = crate::tmux::ToolSession::legacy_identity(pane).ok()?;
        // Unlike legacy adoption, exact capture checks the corpse PID if tmux still reports it.
        identity.pane_pid = pane.pane_pid;
        Some(Arc::new(crate::session::LegacyToolObservation {
            identity,
            server: Arc::clone(server),
        }))
    });
    instance.agent_pane = observe_metadata(
        metadata.map(|pane| pane.map(|(name, pane)| (std::borrow::Cow::Borrowed(name), pane))),
    );
}

pub(super) fn seed_pending_tool_targets(
    rows: &mut [crate::session::Instance],
    pending: &[(String, String)],
) {
    for row in rows {
        for (_, tool_name) in pending.iter().filter(|(id, _)| id == &row.id) {
            let target = crate::session::AuxiliaryTarget::Tool {
                tool_name: tool_name.clone(),
            };
            if !row
                .auxiliary
                .iter()
                .any(|observation| observation.target == target)
            {
                row.auxiliary.push(crate::session::AuxiliaryObservation {
                    target,
                    pane: Default::default(),
                });
            }
        }
    }
}

/// Extra paired terminals (`_t<N>`) live for `id`, so a Daemon restart still
/// lists the shells a dashboard opened earlier. [`observe_auxiliary`] then
/// resolves each by its full name shape.
fn live_extra_terminals(
    id: &str,
    panes: &std::collections::HashMap<String, crate::tmux::PaneMetadata>,
) -> Vec<crate::session::AuxiliaryTarget> {
    use crate::session::AuxiliaryTarget;
    use crate::tmux::SessionKind;
    let tail = format!("_{}_t", crate::util::truncate_id(id, 8));
    let mut targets: Vec<_> = panes
        .iter()
        .filter_map(|(name, pane)| {
            let (_, digits) = name.rsplit_once(&tail)?;
            let index = digits
                .parse::<u32>()
                .ok()
                .filter(|index| (1..=MAX_TERMINAL_INDEX).contains(index))?;
            match SessionKind::of(name, pane.session_kind.as_deref())? {
                SessionKind::Terminal => Some(AuxiliaryTarget::Host { index }),
                SessionKind::ContainerTerminal => Some(AuxiliaryTarget::Container { index }),
                _ => None,
            }
        })
        .collect();
    targets.sort_by_key(|target| match target {
        AuxiliaryTarget::Host { index } => (0, *index),
        AuxiliaryTarget::Container { index } => (1, *index),
        AuxiliaryTarget::Tool { .. } => (2, 0),
    });
    targets
}

pub(super) fn sample_panes(
    instance: &mut crate::session::Instance,
    tools: &[String],
    panes: Option<&std::collections::HashMap<String, crate::tmux::PaneMetadata>>,
    legacy_scope: Option<&crate::tmux::LegacyToolScope>,
    pending: Option<&[(String, String)]>,
) {
    use crate::session::{AuxiliaryObservation, AuxiliaryTarget, PanePresence};
    sample_agent(instance, panes);
    let sandboxed = instance.is_sandboxed();
    let extra = panes
        .map(|panes| live_extra_terminals(&instance.id, panes))
        .unwrap_or_default();
    for target in [
        Some(AuxiliaryTarget::Host { index: 0 }),
        sandboxed.then_some(AuxiliaryTarget::Container { index: 0 }),
    ]
    .into_iter()
    .flatten()
    .chain(extra)
    {
        if !instance
            .auxiliary
            .iter()
            .any(|observation| observation.target == target)
        {
            instance.auxiliary.push(AuxiliaryObservation {
                target,
                pane: Default::default(),
            });
        }
    }
    for name in tools.iter().chain(
        pending
            .into_iter()
            .flatten()
            .filter(|(id, _)| id == &instance.id)
            .map(|(_, tool)| tool),
    ) {
        if !instance.auxiliary.iter().any(|observation| matches!(&observation.target, AuxiliaryTarget::Tool { tool_name } if tool_name == name)) {
            instance.auxiliary.push(AuxiliaryObservation {
                target: AuxiliaryTarget::Tool { tool_name: name.clone() },
                pane: Default::default(),
            });
        }
    }
    for observation in &mut instance.auxiliary {
        observation.pane = observe_auxiliary(
            &instance.id,
            &instance.title,
            &observation.target,
            panes,
            &instance.source_profile,
            legacy_scope,
        );
        if pending.is_none() && matches!(&observation.target, AuxiliaryTarget::Tool { .. }) {
            observation.pane.state = PanePresence::Unknown;
        }
    }
    instance.auxiliary.retain(|observation| {
        observation.pane.state != PanePresence::Absent
            || match &observation.target {
                AuxiliaryTarget::Host { index: 0 } => true,
                AuxiliaryTarget::Container { index: 0 } => sandboxed,
                AuxiliaryTarget::Tool { tool_name } => {
                    tools.contains(tool_name)
                        || pending.is_none_or(|owners| {
                            owners
                                .iter()
                                .any(|(id, tool)| id == &instance.id && tool == tool_name)
                        })
                }
                _ => false,
            }
    });
}

pub(super) async fn initial_tool_retirement_inventory(
    state: &Arc<AppState>,
) -> Option<Vec<(String, String)>> {
    let inventory =
        tokio::task::spawn_blocking(crate::tmux::ToolSession::pending_retirement_targets)
            .await
            .map_err(anyhow::Error::from)
            .and_then(|inventory| inventory);
    match inventory {
        Ok(inventory) => Some(inventory),
        Err(error) => {
            tracing::warn!(target: "server.status", %error, "tool retirement ownership is unavailable; retaining read-only runtime inspection");
            let mut health = state.canonical_health.write().await;
            if *health == crate::daemon::RuntimeHealth::Healthy {
                *health = crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::Metadata,
                    profiles: Vec::new(),
                };
            }
            state.runtime.request_publish();
            None
        }
    }
}
pub(super) async fn seed_initial_observations(
    state: &Arc<AppState>,
    pending: Option<&[(String, String)]>,
) -> anyhow::Result<()> {
    let panes = tokio::task::spawn_blocking(crate::tmux::batch_pane_metadata).await?;
    if let Err(error) = &panes {
        tracing::warn!(target: "server.status", %error, "initial pane observations are unavailable");
    }
    let metadata = state.canonical_metadata.read().await;
    let mut rows = state.instances.write().await;
    if let Some(pending) = pending {
        seed_pending_tool_targets(&mut rows, pending);
    }
    let legacy_scope =
        legacy_tool_scope_for_panes(&rows, &metadata.raw_tool_names, panes.as_ref().ok());
    for row in &mut *rows {
        let tools = metadata
            .auxiliary_tools
            .get(&row.source_profile)
            .map(Vec::as_slice)
            .unwrap_or_default();
        sample_panes(
            row,
            tools,
            panes.as_ref().ok(),
            legacy_scope.as_ref(),
            pending,
        );
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("Auxiliary target is unavailable")]
pub(super) struct AuxiliaryTargetUnavailable;

type AuxiliaryLocks = (crate::session::StorageFlock, crate::session::StorageFlock);

/// Capture the immutable tmux identity of a newly created auxiliary pane while
/// the caller still holds its session locks.
pub(super) fn observe_created_pane_identity(
    name: &str,
) -> anyhow::Result<crate::session::LegacyToolObservation> {
    let (observation, _, _) =
        crate::tmux::utils::observe_pane(name, &crate::tmux::TmuxCommandDeadline::new())?
            .ok_or(AuxiliaryTargetUnavailable)?;
    Ok(observation)
}

// Retain these locks through any launch-owned state handoff.
fn sample_auxiliary_after_ensure(
    native: &super::session_store::NativeSessionStore,
    instance: &mut crate::session::Instance,
    target: crate::session::AuxiliaryTarget,
    receipt_for: Option<&str>,
    only_if_running: bool,
    expected_identity: Option<&crate::session::LegacyToolObservation>,
) -> anyhow::Result<(
    AuxiliaryLocks,
    Option<crate::session::LegacyToolObservation>,
)> {
    let generation = instance.lifecycle_generation;
    let title = instance.title.clone();
    let ownership = instance.acquire_auxiliary_locks_in(native)?;
    anyhow::ensure!(
        instance.lifecycle_generation == generation && instance.title == title,
        crate::session::LifecycleReservationError::Superseded
    );
    let panes = crate::tmux::batch_pane_metadata();
    let pane = observe_auxiliary(
        &instance.id,
        &instance.title,
        &target,
        panes.as_ref().ok(),
        &instance.source_profile,
        None,
    );
    let state = pane.state;
    let receipt = receipt_for.map(|name| {
        let metadata = panes
            .as_ref()
            .ok()
            .and_then(|panes| {
                (pane.tmux_session.as_deref() == Some(name))
                    .then(|| panes.get(name))
                    .flatten()
            })
            .ok_or(AuxiliaryTargetUnavailable)?;
        let (receipt, presence, _) =
            crate::tmux::utils::observe_pane(name, &crate::tmux::TmuxCommandDeadline::new())?
                .ok_or(AuxiliaryTargetUnavailable)?;
        anyhow::ensure!(
            presence == crate::tmux::utils::PaneProbe::Alive
                && receipt.identity.session_id == metadata.session_id
                && receipt.identity.pane_id == metadata.pane_id
                && receipt.identity.pane_pid == metadata.pane_pid
                && expected_identity.is_none_or(|expected| {
                    receipt.identity.session_id == expected.identity.session_id
                        && receipt.identity.pane_id == expected.identity.pane_id
                        && receipt.server == expected.server
                }),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok::<_, anyhow::Error>(receipt)
    });
    native.adopt_auxiliary_observations(
        instance,
        std::iter::once(crate::session::AuxiliaryObservation { target, pane }),
    )?;
    panes?;
    let receipt = receipt.transpose();
    if only_if_running {
        use crate::session::PanePresence::{Absent, Dead};
        let ended = matches!(state, Absent | Dead)
            || receipt.is_err() && receipt_for.is_some_and(crate::tmux::utils::pane_ended);
        anyhow::ensure!(!ended, crate::session::PaneNotRunning);
    }
    anyhow::ensure!(
        state == crate::session::PanePresence::Alive,
        AuxiliaryTargetUnavailable
    );
    Ok((ownership, receipt?))
}

/// The receipt of a pane, sampled on its own. A caller that only found the pane running keeps the
/// session locked from that check until here, so that no other request can replace the pane.
pub(super) fn auxiliary_receipt(
    native: &super::session_store::NativeSessionStore,
    instance: &mut crate::session::Instance,
    target: crate::session::AuxiliaryTarget,
    name: &str,
    only_if_running: bool,
    expected_identity: Option<&crate::session::LegacyToolObservation>,
) -> anyhow::Result<crate::session::LegacyToolObservation> {
    let (_ownership, receipt) = sample_auxiliary_after_ensure(
        native,
        instance,
        target,
        Some(name),
        only_if_running,
        expected_identity,
    )?;
    receipt.ok_or_else(|| AuxiliaryTargetUnavailable.into())
}

/// Sample and publish a pane this request started and then waited for.
pub(super) async fn publish_auxiliary_after_ensure(
    state: &Arc<AppState>,
    mut instance: crate::session::Instance,
    target: crate::session::AuxiliaryTarget,
    name: String,
    expected_identity: crate::session::LegacyToolObservation,
) -> anyhow::Result<(
    crate::daemon::RuntimeCursor,
    crate::session::LegacyToolObservation,
)> {
    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&instance.id).await;
    let guard = lock.lock().await;
    let id = instance.id.clone();
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let native = super::session_store::NativeSessionStore::open(
            worker_state,
            &instance.source_profile,
            None,
        )?;
        auxiliary_receipt(
            &native,
            &mut instance,
            target,
            &name,
            false,
            Some(&expected_identity),
        )
    })
    .await?;
    drop(guard);
    drop(namespace);
    publish_receipt(state, &id, result).await
}

/// Publish what sampling a pane adopted, then answer with its receipt.
pub(super) async fn publish_receipt(
    state: &Arc<AppState>,
    id: &str,
    receipt: anyhow::Result<crate::session::LegacyToolObservation>,
) -> anyhow::Result<(
    crate::daemon::RuntimeCursor,
    crate::session::LegacyToolObservation,
)> {
    // A side terminal just opened is a use now, not from the next look on.
    drop(super::unused::open_view(state, id));
    let snapshot = state.runtime.publish(state).await?;
    let receipt = receipt?;
    anyhow::ensure!(
        snapshot.value.contents.health == crate::daemon::RuntimeHealth::Healthy,
        crate::session::NativeStoreUnavailable
    );
    anyhow::ensure!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == id),
        crate::session::LifecycleReservationError::Superseded
    );
    Ok((snapshot.value.cursor.clone(), receipt))
}

pub(super) enum AuxiliaryStopRequest {
    Target(crate::daemon::StopAuxiliaryBody),
    PairedTerminals { index: u32 },
}

pub(super) async fn stop_native_auxiliary(
    state: &Arc<AppState>,
    id: &str,
    request: AuxiliaryStopRequest,
) -> anyhow::Result<crate::daemon::RuntimeCursor> {
    use crate::session::{
        AuxiliaryObservation, AuxiliaryTarget, LifecycleReservationError, SessionStore,
    };
    let paired = matches!(request, AuxiliaryStopRequest::PairedTerminals { .. });
    let (targets, adoption) = match request {
        AuxiliaryStopRequest::Target(body) => {
            anyhow::ensure!(
                body.adoption.is_none() || matches!(&body.target, AuxiliaryTarget::Tool { .. }),
                AuxiliaryTargetUnavailable
            );
            ([Some(body.target), None], body.adoption)
        }
        AuxiliaryStopRequest::PairedTerminals { index } => {
            anyhow::ensure!(index > 0, AuxiliaryTargetUnavailable);
            (
                [
                    Some(AuxiliaryTarget::Host { index }),
                    Some(AuxiliaryTarget::Container { index }),
                ],
                None,
            )
        }
    };
    let tool_only = targets
        .iter()
        .flatten()
        .any(|target| matches!(target, AuxiliaryTarget::Tool { .. }));
    for target in targets.iter().flatten() {
        anyhow::ensure!(
            !matches!(target, AuxiliaryTarget::Host { index } | AuxiliaryTarget::Container { index } if *index > MAX_TERMINAL_INDEX),
            AuxiliaryTargetUnavailable
        );
    }
    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(id).await;
    let guard = lock.lock().await;
    let mut instance = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .ok_or(LifecycleReservationError::Superseded)?;
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let native = super::session_store::NativeSessionStore::open(
            worker_state.clone(),
            &instance.source_profile,
            None,
        )?;
        let _ownership = instance.acquire_auxiliary_locks_in(&native)?;
        anyhow::ensure!(
            !worker_state.shutdown.is_cancelled(),
            crate::session::NativeStoreUnavailable
        );
        let config = tool_only
            .then(|| native.configuration(Some(native.storage().profile())))
            .transpose()?;
        for target in targets.iter().flatten() {
            let known = instance
                .auxiliary
                .iter()
                .any(|observation| &observation.target == target);
            match target {
                AuxiliaryTarget::Container { .. } => {
                    anyhow::ensure!(
                        paired || instance.is_sandboxed() || known,
                        AuxiliaryTargetUnavailable
                    )
                }
                AuxiliaryTarget::Tool { tool_name } => {
                    let config = config.as_ref().expect("tool request configuration");
                    anyhow::ensure!(
                        known
                            || crate::tmux::ToolSession::has_pending_retirement(
                                &instance.id,
                                tool_name
                            )?
                            || config
                                .tools
                                .get(tool_name)
                                .is_some_and(|tool| !tool.background && !tool.command.is_empty()),
                        AuxiliaryTargetUnavailable
                    );
                }
                AuxiliaryTarget::Host { .. } => {}
            }
        }
        let legacy_scope = if let Some(adoption) = &adoption {
            anyhow::ensure!(
                adoption.profile == instance.source_profile
                    && adoption.lifecycle_generation == instance.lifecycle_generation,
                LifecycleReservationError::Superseded
            );
            let loaded = super::reload::load_all_profiles(&worker_state.file_watch)
                .map_err(|error| error.source.context(crate::session::NativeStoreUnavailable))?;
            Some(legacy_tool_scope(
                &loaded.instances,
                &loaded.metadata.raw_tool_names,
            ))
        } else {
            None
        };
        let effect = (|| -> anyhow::Result<()> {
            native.check_available()?;
            for target in targets.iter().flatten() {
                if let AuxiliaryTarget::Tool { tool_name } = target {
                    if crate::tmux::ToolSession::settle_pending_retirement(
                        &instance.id,
                        tool_name,
                        adoption.as_ref(),
                    )? {
                        return Ok(());
                    }
                }
            }
            let panes = crate::tmux::batch_pane_metadata()?;
            for target in targets.iter().flatten() {
                match target {
                    AuxiliaryTarget::Host { index } => crate::tmux::TerminalSession::from_snapshot(
                        &instance.id,
                        &instance.title,
                        *index,
                        &panes,
                    )
                    .map_err(|error| error.context(AuxiliaryTargetUnavailable))?
                    .kill(),
                    AuxiliaryTarget::Container { index } => {
                        crate::tmux::ContainerTerminalSession::from_snapshot(
                            &instance.id,
                            &instance.title,
                            *index,
                            &panes,
                        )
                        .map_err(|error| error.context(AuxiliaryTargetUnavailable))?
                        .kill()
                    }
                    AuxiliaryTarget::Tool { tool_name } => {
                        let (tool, identity) = if let Some(adoption) = &adoption {
                            crate::tmux::ToolSession::adopt_legacy_snapshot(
                                &instance.id,
                                &instance.title,
                                tool_name,
                                &instance.source_profile,
                                adoption,
                                &panes,
                                legacy_scope.as_ref().expect("adoption scope"),
                            )?
                        } else {
                            let tool = crate::tmux::ToolSession::from_snapshot(
                                &instance.id,
                                &instance.title,
                                tool_name,
                                &panes,
                            )
                            .map_err(|error| error.context(AuxiliaryTargetUnavailable))?;
                            let Some(metadata) = panes.get(tool.session_name()) else {
                                continue;
                            };
                            (tool, crate::tmux::ToolSession::legacy_identity(metadata)?)
                        };
                        let server = adoption
                            .as_ref()
                            .map(|adoption| adoption.server.as_ref())
                            .or_else(|| {
                                panes
                                    .get(tool.session_name())
                                    .and_then(|pane| pane.server.as_deref())
                            });
                        tool.kill_verified(&instance.id, tool_name, &identity, server)
                    }
                }?;
            }
            Ok(())
        })();
        let panes = crate::tmux::batch_pane_metadata();
        let mut all_absent = true;
        native.adopt_auxiliary_observations(
            &instance,
            targets.into_iter().flatten().map(|target| {
                let pane = observe_auxiliary(
                    &instance.id,
                    &instance.title,
                    &target,
                    panes.as_ref().ok(),
                    &instance.source_profile,
                    legacy_scope.as_ref(),
                );
                all_absent &= pane.state == crate::session::PanePresence::Absent;
                AuxiliaryObservation { target, pane }
            }),
        )?;
        effect?;
        panes?;
        anyhow::ensure!(all_absent, "Auxiliary target remains present after stop");
        Ok(())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    drop(guard);
    drop(namespace);
    let snapshot = state.runtime.publish(state).await?;
    result?;
    anyhow::ensure!(
        snapshot.value.contents.health == crate::daemon::RuntimeHealth::Healthy,
        crate::session::NativeStoreUnavailable
    );
    anyhow::ensure!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == id),
        LifecycleReservationError::Superseded
    );
    Ok(snapshot.value.cursor.clone())
}

/// Upper bound on the paired-terminal index a client may request. The web
/// dashboard owns the live set of terminal tabs, so a stray or hostile request
/// could otherwise spawn unbounded tmux sessions; this caps the blast radius.
/// 31 is far above any plausible tab count. See #2437.
pub(crate) const MAX_TERMINAL_INDEX: u32 = 31;

/// Close code we send when the live capture loop found the underlying pane
/// gone. The web live hook treats this as "stop retrying immediately, surface
/// the manual reconnect banner" rather than burning the retry budget against a
/// permanently broken pane. Picked from the application-reserved 4000-4999
/// range; not used elsewhere. See #1107.
pub(crate) const CLOSE_CODE_PTY_DEAD: u16 = 4001;

/// WebSocket close code 1001 ("going away"). Sent when the Daemon shuts down or the login that
/// opened the socket ends.
pub(crate) const CLOSE_CODE_GOING_AWAY: u16 = 1001;

/// WebSocket close code 1013 ("try again later"). Sent when the tmux
/// pane is not ready within the bounded readiness window. Browser
/// retries on the fast-start ladder. Distinct from 4001 (permanently dead
/// pane) so logs separate transient warm-up from genuine failure. See #1455.
pub(crate) const CLOSE_CODE_TRY_AGAIN_LATER: u16 = 1013;

/// Total time we'll spend waiting for the tmux session + pane to be
/// attachable before giving up and closing 1013. 2s covers tmux warm-up
/// across the slow machines we've seen reports from while staying short
/// enough that a truly dead pane doesn't hold the upgrade open for the
/// user. See #1455.
const TMUX_READY_TIMEOUT: Duration = Duration::from_millis(2000);

/// Poll interval for the readiness wait. 50ms gives ~40 probes inside
/// the 2s window; each probe shells out to `tmux has-session` and (if
/// that passes) `tmux list-panes`, which is cheap.
const TMUX_READY_POLL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct LiveShellTarget {
    pub(crate) name: String,
    pub(super) receipt: Option<crate::session::LegacyToolObservation>,
}

/// Resolve the paired host shell for live viewing.
pub(crate) async fn respawn_paired_if_dead(
    state: &Arc<AppState>,
    id: &str,
    inst: &crate::session::Instance,
    index: u32,
) -> anyhow::Result<LiveShellTarget> {
    if state.read_only {
        return Ok(LiveShellTarget {
            name: crate::tmux::TerminalSession::resolve_name_indexed(&inst.id, &inst.title, index),
            receipt: None,
        });
    }

    let namespace = state.profile_namespace.read().await;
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
    let worker_state = state.clone();
    anyhow::ensure!(
        instance.source_profile == inst.source_profile,
        crate::session::LifecycleReservationError::Superseded
    );
    let selected = (inst.created_at, inst.lifecycle_generation);
    let target = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let native = super::session_store::NativeSessionStore::open(
            worker_state,
            &instance.source_profile,
            None,
        )?;
        let (terminal, created) = instance.start_terminal_with_size_indexed_in(
            index,
            None,
            &native,
            Some(selected),
            false,
        )?;
        let expected_identity = created
            .then(|| observe_created_pane_identity(terminal.name()))
            .transpose()?;
        let (_ownership, receipt) = sample_auxiliary_after_ensure(
            &native,
            &mut instance,
            crate::session::AuxiliaryTarget::Host { index },
            Some(terminal.name()),
            false,
            expected_identity.as_ref(),
        )?;
        Ok(LiveShellTarget {
            name: terminal.name().to_owned(),
            receipt,
        })
    })
    .await??;
    drop(guard);
    drop(namespace);
    let snapshot = state.runtime.publish(state).await?;
    anyhow::ensure!(
        snapshot.value.contents.health == crate::daemon::RuntimeHealth::Healthy,
        crate::session::NativeStoreUnavailable
    );
    anyhow::ensure!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == id),
        crate::session::LifecycleReservationError::Superseded
    );
    Ok(target)
}

/// Container-terminal counterpart of [`respawn_paired_if_dead`].
pub(crate) async fn respawn_container_if_dead(
    state: &Arc<AppState>,
    id: &str,
    inst: &crate::session::Instance,
    index: u32,
) -> anyhow::Result<LiveShellTarget> {
    if state.read_only {
        let name = crate::tmux::ContainerTerminalSession::resolve_name_indexed(
            &inst.id,
            &inst.title,
            index,
        );
        return Ok(LiveShellTarget {
            name,
            receipt: None,
        });
    }

    let (target, _) =
        ensure_native_container_terminal(state, id, index, None, false, Some(inst)).await?;
    Ok(LiveShellTarget {
        name: target.tmux_session,
        receipt: target.input_pane,
    })
}

pub(crate) async fn ensure_native_container_terminal(
    state: &Arc<AppState>,
    id: &str,
    index: u32,
    size: Option<(u16, u16)>,
    only_if_running: bool,
    selected: Option<&crate::session::Instance>,
) -> anyhow::Result<(crate::daemon::TerminalTarget, crate::daemon::RuntimeCursor)> {
    let selection = selected.map(|row| {
        (
            row.source_profile.clone(),
            row.created_at,
            row.lifecycle_generation,
        )
    });
    let worker_state = state.clone();
    let worker_id = id.to_owned();
    let target = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let handle = tokio::runtime::Handle::current();
        let acquire_scope = || {
            let namespace = handle.block_on(worker_state.profile_namespace.read());
            let lock = handle.block_on(worker_state.instance_lock(&worker_id));
            let instance = handle.block_on(lock.lock_owned());
            (instance, namespace)
        };
        let mut scope = Some(acquire_scope());
        let mut instance = handle
            .block_on(worker_state.instances.read())
            .iter()
            .find(|row| row.id == worker_id)
            .cloned()
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        let native = super::session_store::NativeSessionStore::open(
            worker_state.clone(),
            &instance.source_profile,
            None,
        )?;
        let prior_identity_publisher = instance.identity_publisher_launched;
        let mut minted_env = false;
        let (terminal, created) = instance.start_container_terminal_with_hook_in(
            index,
            size,
            &native,
            only_if_running,
            |row| {
                anyhow::ensure!(
                    selection.is_none_or(|(profile, created, generation)| {
                        row.source_profile == profile
                            && row.created_at == created
                            && row.lifecycle_generation == generation
                    }),
                    crate::session::LifecycleReservationError::Superseded
                );
                Ok(())
            },
            // The namespace and instance guards are given up around the hook and taken back
            // once the session's slot is free.
            crate::session::Releasing::new(
                &mut scope,
                |scope, instance, config| {
                    minted_env = true;
                    drop(scope.take());
                    instance.mint_before_start_env(config)
                },
                |scope, _| {
                    if scope.is_none() {
                        **scope = Some(acquire_scope());
                    }
                    Ok(())
                },
            ),
        )?;
        let expected_identity = created
            .then(|| observe_created_pane_identity(terminal.name()))
            .transpose()?;
        let (_ownership, receipt) = sample_auxiliary_after_ensure(
            &native,
            &mut instance,
            crate::session::AuxiliaryTarget::Container { index },
            Some(terminal.name()),
            only_if_running,
            expected_identity.as_ref(),
        )?;
        let identity = (
            instance.lifecycle_generation,
            instance.source_profile.clone(),
        );
        let target = crate::daemon::TerminalTarget {
            tmux_session: terminal.name().to_owned(),
            status: if created {
                crate::daemon::TerminalTargetStatus::Created
            } else {
                crate::daemon::TerminalTargetStatus::Exists
            },
            lifecycle_generation: identity.0,
            profile: identity.1,
            agent_process_confirmed: false,
            agent_pane_id: None,
            agent_pane_identity: None,
            input_pane: receipt,
        };
        let publication = handle.block_on(worker_state.publication.write());
        let mut rows = handle.block_on(worker_state.instances.write());
        let row = rows
            .iter_mut()
            .find(|row| row.id == worker_id)
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            row.lifecycle_generation == instance.lifecycle_generation
                && row.source_profile == instance.source_profile
                && row.title == instance.title,
            crate::session::LifecycleReservationError::Superseded
        );
        let identity_changed = instance.identity_publisher_launched != prior_identity_publisher;
        if identity_changed {
            row.identity_publisher_launched = instance.identity_publisher_launched;
        }
        if minted_env {
            if let (Some(current), Some(launched)) =
                (row.sandbox_info.as_mut(), instance.sandbox_info)
            {
                current.before_start_env = launched.before_start_env;
            }
        }
        if identity_changed || minted_env {
            worker_state
                .mutation_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            worker_state.runtime.request_publish();
        }
        drop(rows);
        drop(publication);
        Ok(target)
    })
    .await??;
    let snapshot = state.runtime.publish(state).await?;
    anyhow::ensure!(
        snapshot.value.contents.health == crate::daemon::RuntimeHealth::Healthy,
        crate::session::NativeStoreUnavailable
    );
    anyhow::ensure!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == id),
        crate::session::LifecycleReservationError::Superseded
    );
    Ok((target, snapshot.value.cursor.clone()))
}

/// Send a close frame on a socket we're about to drop before the main loop.
pub(crate) async fn close_early(socket: &mut WebSocket, code: u16, reason: &'static str) {
    _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// Outcome of one tmux-readiness probe. `Ready` lets the caller proceed
/// to capture the pane; `NotReady` means try again after the poll
/// interval; `Dead` short-circuits the wait when every pane is reported
/// dead (no point in polling further).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PaneReadiness {
    Ready,
    NotReady,
    Dead,
}

/// Parse `tmux list-panes -F "#{pane_dead}"` output: one line per pane,
/// each line `0` (alive) or `1` (dead). Empty output means the session
/// exists but has no panes yet (not ready). All-dead means the pane has
/// permanently exited.
fn parse_pane_dead_output(output: &str) -> PaneReadiness {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if lines.is_empty() {
        return PaneReadiness::NotReady;
    }
    if lines.contains(&"0") {
        PaneReadiness::Ready
    } else {
        PaneReadiness::Dead
    }
}

/// Poll `tmux has-session` + `tmux list-panes` at TMUX_READY_POLL until
/// the session has at least one alive pane, or until TMUX_READY_TIMEOUT
/// expires. Returns the final outcome so the caller can distinguish a
/// transient warm-up (`NotReady` -> retryable 1013) from a permanently
/// dead pane (`Dead` -> 4001 short-circuit). Bails out early on `Dead`
/// rather than polling further because no amount of waiting will make
/// an exited pane reattachable.
pub(crate) async fn wait_for_tmux_ready(tmux_name: &str) -> PaneReadiness {
    let deadline = Instant::now() + TMUX_READY_TIMEOUT;
    loop {
        match probe_tmux_readiness(tmux_name).await {
            PaneReadiness::Ready => return PaneReadiness::Ready,
            PaneReadiness::Dead => return PaneReadiness::Dead,
            PaneReadiness::NotReady => {
                if Instant::now() >= deadline {
                    return PaneReadiness::NotReady;
                }
                tokio::time::sleep(TMUX_READY_POLL).await;
            }
        }
    }
}

/// One probe iteration: `tmux has-session` then (on success) `tmux
/// list-panes -F "#{pane_dead}"`. Both shell out to the tmux binary;
/// they're cheap (microseconds in the happy path) so the 50ms poll
/// floor dominates wall time, not subprocess overhead.
async fn probe_tmux_readiness(tmux_name: &str) -> PaneReadiness {
    let name = tmux_name.to_string();
    tokio::task::spawn_blocking(move || {
        let has_session = crate::tmux::tmux_command()
            .args(["has-session", "-t", &name])
            .output();
        let has_session_ok = match has_session {
            Ok(o) => o.status.success(),
            Err(_) => false,
        };
        if !has_session_ok {
            return PaneReadiness::NotReady;
        }
        let panes = crate::tmux::tmux_command()
            .args(["list-panes", "-t", &name, "-F", "#{pane_dead}"])
            .output();
        match panes {
            Ok(o) if o.status.success() => {
                parse_pane_dead_output(&String::from_utf8_lossy(&o.stdout))
            }
            _ => PaneReadiness::NotReady,
        }
    })
    .await
    .unwrap_or(PaneReadiness::NotReady)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn stale_shell_socket_cannot_adopt_a_peer_generation() -> anyhow::Result<()> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        for container in [false, true] {
            let mut selected = crate::session::Instance::new("shell selection", "/tmp");
            selected.source_profile = "default".into();
            let index = 0;
            let name = if container {
                selected.sandbox_info = Some(serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "test-image", "container_name": "selection"
                }))?);
                crate::tmux::ContainerTerminalSession::generate_name_indexed(
                    &selected.id,
                    &selected.title,
                    index,
                )
            } else {
                crate::tmux::TerminalSession::generate_name_indexed(
                    &selected.id,
                    &selected.title,
                    index,
                )
            };
            let mut current = selected.clone();
            current.lifecycle_generation += 1;
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
            crate::tmux::Session::from_name(&name).create("/tmp", Some("cat"), "default")?;
            let state =
                crate::server::test_support::build_native_test_app_state(vec![current.clone()])
                    .await;
            let stale = if container {
                respawn_container_if_dead(&state, &selected.id, &selected, index).await
            } else {
                respawn_paired_if_dead(&state, &selected.id, &selected, index).await
            };
            let refused = stale.expect_err("stale socket adopted the peer's terminal");
            assert!(
                refused.is::<crate::session::LifecycleReservationError>(),
                "{refused:#}"
            );
            let terminal = if container {
                respawn_container_if_dead(&state, &current.id, &current, index).await?
            } else {
                respawn_paired_if_dead(&state, &current.id, &current, index).await?
            };
            assert_eq!(terminal.name, name);
        }
        Ok(())
    }

    #[test]
    fn sampling_lists_live_extra_terminals() {
        use crate::session::{AuxiliaryTarget, PanePresence};
        let mut row = crate::session::Instance::new("extras", "/tmp");
        let pane = |kind: &str, dead: bool| crate::tmux::PaneMetadata {
            server: None,
            session_id: "$1".into(),
            pane_id: "%1".into(),
            session_kind: Some(kind.into()),
            tool_owner: crate::tmux::ToolPaneOwner::Unmarked,
            pane_dead: dead,
            pane_current_command: None,
            pane_start_command_is_protected: false,
            pane_pid: None,
            first_window: true,
            pane_title: None,
            window_activity: None,
            window_size: None,
        };
        let host =
            |index| crate::tmux::TerminalSession::generate_name_indexed(&row.id, &row.title, index);
        let other = crate::session::Instance::new("other", "/tmp");
        let panes = std::collections::HashMap::from([
            (host(2), pane("term", false)),
            (host(5), pane("term", true)),
            (host(40), pane("term", false)),
            (
                crate::tmux::TerminalSession::generate_name_indexed(&other.id, &other.title, 3),
                pane("term", false),
            ),
        ]);
        sample_panes(&mut row, &[], Some(&panes), None, None);
        let observed: Vec<_> = row
            .auxiliary
            .iter()
            .map(|observation| (observation.target.clone(), observation.pane.state))
            .collect();
        assert_eq!(
            observed,
            [
                (AuxiliaryTarget::Host { index: 0 }, PanePresence::Absent),
                (AuxiliaryTarget::Host { index: 2 }, PanePresence::Alive),
                (AuxiliaryTarget::Host { index: 5 }, PanePresence::Dead),
            ]
        );
        sample_panes(
            &mut row,
            &[],
            Some(&std::collections::HashMap::new()),
            None,
            None,
        );
        assert_eq!(row.auxiliary.len(), 1, "a gone extra terminal is dropped");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unavailable_tool_journal_preserves_unknown_targets_and_refuses_native_writes(
    ) -> anyhow::Result<()> {
        for case in ["missing", "corrupt", "prior-profile-failure"] {
            let _home = crate::session::test_support::isolate_app_dir();
            if case != "missing" {
                std::fs::write(
                    crate::session::get_app_dir()?.join(crate::tmux::tool_retirement::FILE_NAME),
                    b"{",
                )?;
            }
            let mut row = crate::session::Instance::new("unavailable ownership", "/tmp");
            row.source_profile = "default".into();
            row.auxiliary.push(crate::session::AuxiliaryObservation {
                target: crate::session::AuxiliaryTarget::Tool {
                    tool_name: "removed-tool".into(),
                },
                pane: crate::session::PaneObservation {
                    state: crate::session::PanePresence::Alive,
                    tmux_session: Some("original-tool".into()),
                    legacy_tool: None,
                },
            });
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            let prior = if case == "prior-profile-failure" {
                crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec!["broken-profile".into()],
                }
            } else {
                crate::daemon::RuntimeHealth::Healthy
            };
            *state.canonical_health.write().await = prior.clone();
            assert!(initial_tool_retirement_inventory(&state).await.is_none());
            if prior == crate::daemon::RuntimeHealth::Healthy {
                assert!(matches!(
                    *state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::Metadata,
                        ..
                    }
                ));
            } else {
                assert_eq!(*state.canonical_health.read().await, prior);
            }
            let panes = std::collections::HashMap::new();
            {
                let mut rows = state.instances.write().await;
                sample_panes(&mut rows[0], &[], Some(&panes), None, None);
                let target = rows[0].auxiliary.iter().find(|observation| matches!(
                    &observation.target, crate::session::AuxiliaryTarget::Tool { tool_name } if tool_name == "removed-tool"
                )).expect("unknown original target remains visible");
                assert_eq!(target.pane.state, crate::session::PanePresence::Unknown);
            }
            let error = tokio::task::spawn_blocking(move || {
                crate::server::session_store::NativeSessionStore::open(state, "default", None)
                    .err()
                    .expect("unknown ownership cannot authorize a native write")
            })
            .await?;
            assert!(error.is::<crate::session::NativeStoreUnavailable>());
        }
        Ok(())
    }
    fn prepare_tool_retirement(
        row: &crate::session::Instance,
    ) -> anyhow::Result<(
        crate::tmux::ToolSession,
        crate::tmux::test_helpers::TmuxTestSession,
        crate::process::CapturedProcessTree,
    )> {
        let name = crate::tmux::ToolSession::generate_name(&row.id, &row.title, "probe");
        let guard = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        let tool = crate::tmux::ToolSession::new(&row.id, &row.title, "probe");
        tool.create_with_size("/tmp", "sleep 600", None, "default", &row.id, "probe")?;
        let panes = crate::tmux::batch_pane_metadata()?;
        let identity = crate::tmux::ToolSession::legacy_identity(panes.get(&name).unwrap())?;
        let proof = crate::process::CapturedProcessTree::capture(
            identity.pane_pid.expect("live tool fixture"),
        )?;
        let _interruption =
            crate::tmux::ToolSession::interrupt_retirement_after_prepare_for_test(&row.id);
        assert!(tool
            .kill_verified(&row.id, "probe", &identity, None)
            .unwrap_err()
            .to_string()
            .contains("after durable"));
        Ok((tool, guard, proof))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tool_stop_holds_locks_without_coarse_reservation_or_generation_bump_before_journal_lock(
    ) -> anyhow::Result<()> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir()?;
        crate::tmux::tool_retirement::initialize(&root)?;
        crate::session::config::update_config(|config| {
            config.tools.remove("probe");
        })?;
        let mut row = crate::session::Instance::new("initial stop boundary", "/tmp");
        row.source_profile = "default".into();
        row.auxiliary.push(crate::session::AuxiliaryObservation {
            target: crate::session::AuxiliaryTarget::Tool {
                tool_name: "probe".into(),
            },
            pane: Default::default(),
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let tool = crate::tmux::ToolSession::new(&row.id, &row.title, "probe");
        let _target = crate::tmux::test_helpers::TmuxTestSession::from_name(tool.session_name());
        tool.create_with_size("/tmp", "sleep 600", None, "default", &row.id, "probe")?;
        let created_identity = observe_created_pane_identity(tool.session_name())?;
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let storage = crate::session::Storage::open_unwatched("default")?;
        // A remembered target avoids the admission journal read. Holding the real
        // sidecar therefore pauses the actual handler after acquiring locks,
        // before publication/effects and before any normal-return cleanup can run.
        let journal = crate::session::LockedDataFile::open(
            &root.join(crate::tmux::tool_retirement::FILE_NAME),
        )?;
        let worker_state = state.clone();
        let id = row.id.clone();
        let worker = tokio::spawn(async move {
            stop_native_auxiliary(
                &worker_state,
                &id,
                AuxiliaryStopRequest::Target(crate::daemon::StopAuxiliaryBody {
                    target: crate::session::AuxiliaryTarget::Tool {
                        tool_name: "probe".into(),
                    },
                    adoption: None,
                }),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if storage.instance_lifecycle_lock_is_held_for_test(&row.id) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;
        let committed = storage.load()?.remove(0);
        assert_eq!(committed.lifecycle_generation, row.lifecycle_generation);
        assert!(
            committed.lifecycle_reservation.is_none(),
            "a crash here must not leave fresh coarse Stop ownership ahead of journal recovery"
        );
        assert!(!worker.is_finished());
        assert!(storage.instance_lifecycle_lock_is_held_for_test(&row.id));
        assert!(state.instance_lock(&row.id).await.try_lock().is_err());
        assert!(state.profile_namespace.try_write().is_err());
        let recorded: serde_json::Value = serde_json::from_str(&journal.read()?.unwrap())?;
        assert_eq!(recorded["owners"], serde_json::json!([]));
        drop(journal);
        worker.await??;
        let committed = storage.load()?.remove(0);
        assert_eq!(committed.lifecycle_generation, row.lifecycle_generation);
        assert!(committed.lifecycle_reservation.is_none());
        assert!(!crate::tmux::ToolSession::has_pending_retirement(
            &row.id, "probe"
        )?);
        let stale = publish_auxiliary_after_ensure(
            &state,
            row,
            crate::session::AuxiliaryTarget::Tool {
                tool_name: "probe".into(),
            },
            tool.session_name().to_owned(),
            created_identity,
        )
        .await
        .unwrap_err();
        assert!(
            stale.is::<AuxiliaryTargetUnavailable>(),
            "expected AuxiliaryTargetUnavailable after tool stop, got {stale:#}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial]
    async fn native_tool_stop_recovers_prepared_and_proven_debt_without_coarse_owner_or_replacement_effect(
    ) -> anyhow::Result<()> {
        use crate::tmux::test_helpers::{pane_field, TmuxTestSession};
        struct CohortCleanup {
            root: Option<crate::process::CapturedProcessTree>,
            descendant: Option<crate::process::CapturedProcessTree>,
            pid: u32,
            birth: crate::process::ProcessBirthIdentity,
        }
        impl Drop for CohortCleanup {
            fn drop(&mut self) {
                if crate::process::process_birth_identity(self.pid)
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(&self.birth)
                {
                    if let Ok(tree) = crate::process::CapturedProcessTree::capture(self.pid) {
                        _ = tree.settle(std::time::Duration::ZERO);
                    }
                }
                for tree in [self.root.take(), self.descendant.take()]
                    .into_iter()
                    .flatten()
                {
                    _ = tree.settle(std::time::Duration::ZERO);
                }
            }
        }
        fn live_session_ids(sentinel: &str) -> anyhow::Result<std::collections::HashSet<String>> {
            let mut command = crate::tmux::tmux_query_command();
            command.args(["list-sessions", "-F", "#{session_id}"]);
            let output = crate::tmux::TmuxCommandDeadline::new().run(&mut command)?;
            anyhow::ensure!(
                output.status.success(),
                "independent session census failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let text = String::from_utf8(output.stdout)?;
            let mut ids = std::collections::HashSet::new();
            for id in text.lines() {
                anyhow::ensure!(
                    id.strip_prefix('$').is_some_and(|digits| !digits.is_empty()
                        && digits.bytes().all(|byte| byte.is_ascii_digit())),
                    "malformed session ID"
                );
                anyhow::ensure!(ids.insert(id.to_owned()), "duplicate session ID");
            }
            anyhow::ensure!(ids.contains(sentinel), "private sentinel is missing");
            Ok(ids)
        }
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir()?;
        crate::tmux::tool_retirement::initialize(&root)?;
        crate::session::config::update_config(|config| {
            config.tools.remove("probe");
        })?;
        let sentinel = TmuxTestSession::new("native_retirement_census");
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", sentinel.name(), "sleep 600"])
            .status()?
            .success());
        let sentinel_id = pane_field(sentinel.name(), "#{session_id}");
        for after_proof in [false, true] {
            let mut row = crate::session::Instance::new("native interrupted stop", "/tmp");
            row.source_profile = "default".into();
            row.auxiliary.push(crate::session::AuxiliaryObservation {
                target: crate::session::AuxiliaryTarget::Tool {
                    tool_name: "probe".into(),
                },
                pane: Default::default(),
            });
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let fixture = tempfile::tempdir()?;
            let start = fixture.path().join("start.fifo");
            let wait = fixture.path().join("wait.fifo");
            let pid_file = fixture.path().join("child.pid");
            for fifo in [&start, &wait] {
                nix::unistd::mkfifo(
                    fifo,
                    nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
                )?;
            }
            let script = fixture.path().join("tool.sh");
            std::fs::write(&script, format!(
                "read -r line < '{}'\ntrap '' HUP TERM\nsetsid sh -c 'trap \"\" HUP TERM; echo $$ > \"$1\"; read -r line < \"$2\"' sh '{}' '{}' &\nwait\n",
                start.display(), pid_file.display(), wait.display(),
            ))?;
            let tool = crate::tmux::ToolSession::new(&row.id, &row.title, "probe");
            let _target = TmuxTestSession::from_name(tool.session_name());
            tool.create_with_size(
                fixture.path().to_str().unwrap(),
                &format!("sh '{}'", script.display()),
                None,
                "default",
                &row.id,
                "probe",
            )?;
            let original_id = pane_field(tool.session_name(), "#{session_id}");
            let root_pid = pane_field(tool.session_name(), "#{pane_pid}").parse()?;
            let mut cleanup = CohortCleanup {
                root: Some(crate::process::CapturedProcessTree::capture(root_pid)?),
                descendant: None,
                pid: root_pid,
                birth: crate::process::process_birth_identity(root_pid)?
                    .ok_or_else(|| anyhow::anyhow!("original root vanished before its barrier"))?,
            };
            // Freeze a root-only proof before allowing the resistant child to
            // exist. Removing the original root later must not settle that child.
            std::fs::write(&start, "start\n")?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let descendant = loop {
                if let Ok(pid) = std::fs::read_to_string(&pid_file)
                    .and_then(|text| text.trim().parse::<u32>().map_err(std::io::Error::other))
                {
                    break pid;
                }
                anyhow::ensure!(
                    std::time::Instant::now() < deadline,
                    "child never reached its barrier"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            cleanup.descendant = Some(crate::process::CapturedProcessTree::capture(descendant)?);
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let prepared_interruption = (!after_proof).then(|| {
                crate::tmux::ToolSession::interrupt_retirement_after_prepare_for_test(&row.id)
            });
            let proven_interruption = after_proof.then(|| {
                crate::tmux::ToolSession::interrupt_retirement_before_ack_for_test(&row.id)
            });
            let error = stop_native_auxiliary(
                &state,
                &row.id,
                AuxiliaryStopRequest::Target(crate::daemon::StopAuxiliaryBody {
                    target: crate::session::AuxiliaryTarget::Tool {
                        tool_name: "probe".into(),
                    },
                    adoption: None,
                }),
            )
            .await
            .unwrap_err();
            assert!(format!("{error:#}").contains(if after_proof {
                "after original retirement proof before acknowledgement"
            } else {
                "after durable tool retirement preparation"
            }));
            drop((prepared_interruption, proven_interruption));
            let storage = crate::session::Storage::open_unwatched("default")?;
            let persisted = storage.load()?.remove(0);
            assert_eq!(persisted.lifecycle_generation, row.lifecycle_generation);
            assert!(persisted.lifecycle_reservation.is_none());
            assert!(crate::tmux::ToolSession::has_pending_retirement(
                &row.id, "probe"
            )?);
            let child = cleanup.descendant.as_ref().unwrap();
            assert_eq!(child.all_exited()?, after_proof);
            if !after_proof {
                assert!(crate::tmux::tmux_command()
                    .args(["kill-session", "-t", tool.session_name()])
                    .status()?
                    .success());
                cleanup
                    .root
                    .take()
                    .unwrap()
                    .settle(std::time::Duration::ZERO)?;
                assert!(
                    !child.all_exited()?,
                    "original debt must retain the resistant child"
                );
            }
            assert!(!live_session_ids(&sentinel_id)?.contains(&original_id));
            assert!(crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", tool.session_name(), "sleep 600"])
                .status()?
                .success());
            let replacement_id = pane_field(tool.session_name(), "#{session_id}");
            let replacement = crate::process::CapturedProcessTree::capture(
                pane_field(tool.session_name(), "#{pane_pid}").parse()?,
            )?;
            drop(state);
            // Reconstruct the real native admission state from persisted rows,
            // with no remembered target or usable tool configuration.
            let restarted = crate::server::test_support::build_test_app_state(storage.load()?);
            crate::server::test_support::refresh_canonical_metadata_for_test(&restarted).await;
            assert!(restarted.instances.read().await[0].auxiliary.is_empty());
            stop_native_auxiliary(
                &restarted,
                &row.id,
                AuxiliaryStopRequest::Target(crate::daemon::StopAuxiliaryBody {
                    target: crate::session::AuxiliaryTarget::Tool {
                        tool_name: "probe".into(),
                    },
                    adoption: None,
                }),
            )
            .await
            .unwrap_err();
            assert!(child.all_exited()?);
            assert!(!replacement.all_exited()?);
            let ids = live_session_ids(&sentinel_id)?;
            assert!(!ids.contains(&original_id));
            assert!(ids.contains(&replacement_id));
            assert_eq!(pane_field(tool.session_name(), "#{@aoe_tool_owner}"), "");
            assert!(!crate::tmux::ToolSession::has_pending_retirement(
                &row.id, "probe"
            )?);
            let persisted = storage.load()?.remove(0);
            assert_eq!(persisted.lifecycle_generation, row.lifecycle_generation);
            assert!(persisted.lifecycle_reservation.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stop_recovers_absent_unconfigured_debt_without_stopping_replacement(
    ) -> anyhow::Result<()> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::config::update_config(|config| {
            config.tools.remove("probe");
        })?;
        for (replacement, legacy_replacement) in [(false, false), (true, false), (true, true)] {
            let mut row = crate::session::Instance::new("restart debt", "/tmp");
            row.source_profile = "default".into();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let (tool, _guard, original) = prepare_tool_retirement(&row)?;
            assert!(crate::tmux::tmux_command()
                .args(["kill-session", "-t", tool.session_name()])
                .status()?
                .success());
            crate::tmux::test_helpers::settle_server();
            let replacement_proof = if replacement {
                if legacy_replacement {
                    assert!(crate::tmux::tmux_command()
                        .args(["new-session", "-d", "-s", tool.session_name(), "sleep 600",])
                        .status()?
                        .success());
                } else {
                    tool.create_with_size("/tmp", "sleep 600", None, "default", &row.id, "probe")?;
                }
                let panes = crate::tmux::batch_pane_metadata()?;
                Some(crate::process::CapturedProcessTree::capture(
                    panes.get(tool.session_name()).unwrap().pane_pid.unwrap(),
                )?)
            } else {
                None
            };
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let pending = initial_tool_retirement_inventory(&state).await;
            seed_initial_observations(&state, pending.as_deref()).await?;
            assert!(state.instances.read().await[0].auxiliary.iter().any(|observation| {
                matches!(&observation.target, crate::session::AuxiliaryTarget::Tool { tool_name } if tool_name == "probe")
                    && (replacement || observation.pane.state == crate::session::PanePresence::Absent)
            }));
            // Neither remembered observations nor current configuration admits this
            // request. Only the validated original debt makes explicit Stop reachable.
            state.instances.write().await[0].auxiliary.clear();
            let result = stop_native_auxiliary(
                &state,
                &row.id,
                AuxiliaryStopRequest::Target(crate::daemon::StopAuxiliaryBody {
                    target: crate::session::AuxiliaryTarget::Tool {
                        tool_name: "probe".into(),
                    },
                    adoption: None,
                }),
            )
            .await;
            assert_eq!(result.is_err(), replacement);
            assert!(original.all_exited()?);
            assert!(!crate::tmux::ToolSession::has_pending_retirement(
                &row.id, "probe"
            )?);
            if let Some(proof) = replacement_proof {
                assert!(
                    !proof.all_exited()?,
                    "original acknowledgement must not authorize replacement cleanup"
                );
                if legacy_replacement {
                    assert_eq!(
                        crate::tmux::test_helpers::pane_field(
                            tool.session_name(),
                            "#{@aoe_tool_owner}"
                        ),
                        ""
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn whole_row_cleanup_drains_original_debt_before_tmux_absence() -> anyhow::Result<()> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let row = crate::session::Instance::new("parent cleanup debt", "/tmp");
        let (tool, _guard, original) = prepare_tool_retirement(&row)?;
        assert!(crate::tmux::tmux_command()
            .args(["kill-session", "-t", tool.session_name()])
            .status()?
            .success());
        crate::tmux::utils::kill_ancillary_sessions_for_id(&row.id)?;
        assert!(original.all_exited()?);
        assert!(!crate::tmux::ToolSession::has_pending_retirement(
            &row.id, "probe"
        )?);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn ensure_refuses_changed_original_then_drains_debt_before_new_launch() -> anyhow::Result<()> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::config::update_config(|config| {
            config.tools.insert(
                "probe".into(),
                crate::session::config::ToolSessionConfig {
                    command: "sleep 600".into(),
                    ..Default::default()
                },
            );
        })?;
        let mut row = crate::session::Instance::new("launch debt", "/tmp");
        row.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let store = crate::session::Storage::open_unwatched("default")?;
        let (tool, _guard, original) = prepare_tool_retirement(&row)?;
        let click = row.start_tool_with_size_in("probe", None, &store, None, None, true);
        assert!(click.err().unwrap().is::<crate::session::PaneNotRunning>());
        assert!(!original.all_exited()?, "a click does not finish the stop");
        let foreign = serde_json::to_string(&("foreign", "probe"))?;
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-t",
                tool.session_name(),
                "@aoe_tool_owner",
                &foreign,
            ])
            .status()?
            .success());
        assert!(row
            .start_tool_with_size_in("probe", None, &store, None, None, false)
            .is_err());
        assert!(!original.all_exited()?);
        assert!(crate::tmux::ToolSession::has_pending_retirement(
            &row.id, "probe"
        )?);
        assert!(crate::tmux::tmux_command()
            .args(["kill-session", "-t", tool.session_name()])
            .status()?
            .success());
        crate::tmux::test_helpers::settle_server();
        let (_, created) = row.start_tool_with_size_in("probe", None, &store, None, None, false)?;
        assert!(created);
        assert!(original.all_exited()?);
        assert!(!crate::tmux::ToolSession::has_pending_retirement(
            &row.id, "probe"
        )?);
        Ok(())
    }

    #[test]
    fn legacy_observation_is_confirmable_but_never_ready_until_owned() {
        use crate::session::{AuxiliaryTarget, PanePresence};
        use crate::tmux::{LegacyToolScope, PaneMetadata, ToolPaneOwner, ToolSession};
        let id = "abc12345deadbeef";
        let target = AuxiliaryTarget::Tool {
            tool_name: "yazi".into(),
        };
        let name = ToolSession::generate_name(id, "Before rename", "yazi");
        let scope = LegacyToolScope {
            rows: vec![(
                "work".into(),
                id.into(),
                crate::tmux::Session::generate_name(id, "After rename"),
            )],
            tools: vec![("yazi".into(), ToolSession::name_prefix("yazi"))],
        };
        let metadata = PaneMetadata {
            server: Some(std::sync::Arc::new(crate::session::TmuxServerIdentity {
                socket: "/fixture-tmux.sock".into(),
                pid: 4242,
                birth: crate::process::ProcessBirthIdentity {
                    boot_id: "fixture-boot".into(),
                    start_id: "fixture-server".into(),
                },
            })),
            session_id: "$42".into(),
            pane_id: "%42".into(),
            session_kind: None,
            tool_owner: ToolPaneOwner::Unmarked,
            pane_dead: false,
            pane_current_command: Some("sleep".into()),
            pane_start_command_is_protected: false,
            pane_pid: Some(4242),
            first_window: true,
            pane_title: None,
            window_activity: None,
            window_size: Some((80, 24)),
        };
        let mut panes = std::collections::HashMap::from([(name.clone(), metadata)]);
        let legacy = observe_auxiliary(
            id,
            "After rename",
            &target,
            Some(&panes),
            "work",
            Some(&scope),
        );
        assert_eq!(legacy.state, PanePresence::Unknown);
        assert_eq!(legacy.tmux_session.as_deref(), Some(name.as_str()));
        let identity = legacy.legacy_tool.unwrap().identity;
        assert_eq!(identity.session_id, "$42");
        assert_eq!(identity.pane_id, "%42");
        assert_eq!(identity.pane_pid, Some(4242));
        panes.get_mut(&name).unwrap().tool_owner = ToolPaneOwner::Invalid;
        let invalid = observe_auxiliary(
            id,
            "After rename",
            &target,
            Some(&panes),
            "work",
            Some(&scope),
        );
        assert_eq!(invalid.state, PanePresence::Unknown);
        assert!(invalid.legacy_tool.is_none());
        let metadata = panes.get_mut(&name).unwrap();
        metadata.tool_owner = ToolPaneOwner::Named {
            instance_id: id.into(),
            tool_name: "yazi".into(),
        };
        metadata.session_kind = Some("tool".into());
        let owned = observe_auxiliary(
            id,
            "After rename",
            &target,
            Some(&panes),
            "work",
            Some(&scope),
        );
        assert_eq!(owned.state, PanePresence::Alive);
        assert!(owned.legacy_tool.is_none());
        let missing = observe_auxiliary(id, "After rename", &target, None, "work", Some(&scope));
        assert_eq!(missing.state, PanePresence::Unknown);
        assert!(missing.legacy_tool.is_none());
    }

    #[test]
    fn parse_pane_dead_mixed_is_ready() {
        assert_eq!(parse_pane_dead_output("1\n0\n1\n"), PaneReadiness::Ready);
    }

    fn init_aux_test_env() -> anyhow::Result<Option<crate::session::test_support::AppDirGuard>> {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(None);
        }
        let home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::config::update_config(|c| {
            c.tools.insert(
                "probe".into(),
                crate::session::config::ToolSessionConfig {
                    command: "sleep 600".into(),
                    ..Default::default()
                },
            );
        })?;
        Ok(Some(home))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auxiliary_tab_close_does_not_advance_generation_or_abort_starting_worker(
    ) -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use crate::acp::supervisor::test_support::{gated_launcher, spawn_request, Gate};
        use crate::daemon::StopAuxiliaryBody;
        use crate::process::worker_registry::{delete as delete_worker, ResumeAuthority::Explicit};
        use crate::server::test_support as ts;
        use crate::session::{AuxiliaryTarget, Instance, Storage, View};
        let Some(_home) = init_aux_test_env()? else {
            return Ok(());
        };
        let wait = std::time::Duration::from_secs(5);
        for (idx, is_tool) in [(0, false), (1, true)] {
            let mut row = Instance::new(&format!("aux-close-{idx}"), "/tmp");
            (row.source_profile, row.view) = ("default".into(), View::Structured);
            ts::select_retained_for_test(&mut row);
            let (ctrl, gate, pid) = (
                Arc::new(FakeProcessControl::default()),
                Gate::default(),
                4545 + idx as u32,
            );
            ctrl.alive(pid);
            let state = ts::build_test_app_state_impl(
                vec![row.clone()],
                vec![],
                vec![],
                None,
                false,
                |_| {},
                |s| {
                    s.with_process_control(ctrl.clone())
                        .with_launcher(gated_launcher(&gate, pid))
                },
            );
            ts::seed_native_rows_for_test(&state).await;
            let store = Storage::open_unwatched("default")?;
            let pane = if is_tool {
                row.start_tool_with_size_in("probe", None, &store, None, None, false)?
                    .0
                    .session_name()
                    .to_owned()
            } else {
                row.start_terminal_with_size_indexed_in(1, None, &store, None, false)?
                    .0
                    .name()
                    .to_owned()
            };
            let _guard = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.clone());
            let mut req = spawn_request(&row.id);
            (req.source_profile, req.expected_lifecycle_generation) =
                (Some("default".into()), row.lifecycle_generation);
            let sup = Arc::clone(&state.acp_supervisor);
            let spawner = tokio::spawn(async move { sup.spawn(req, Explicit).await });
            tokio::time::timeout(wait, gate.entered.notified()).await?;
            // Closing twice also verifies repeat-close idempotency.
            for _ in 0..2 {
                let stop = if is_tool {
                    AuxiliaryStopRequest::Target(StopAuxiliaryBody {
                        target: AuxiliaryTarget::Tool {
                            tool_name: "probe".into(),
                        },
                        adoption: None,
                    })
                } else {
                    AuxiliaryStopRequest::PairedTerminals { index: 1 }
                };
                stop_native_auxiliary(&state, &row.id, stop).await?;
            }
            assert!(!crate::tmux::batch_pane_metadata()?.contains_key(&pane));
            assert_eq!(
                ts::load_instances_from_disk_for_test("default")[0].lifecycle_generation,
                row.lifecycle_generation
            );
            gate.open.notify_one();
            tokio::time::timeout(wait, spawner).await???;
            assert!(state.acp_supervisor.is_running(&row.id).await);
            drop(state);
            delete_worker(&row.id).ok();
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stale_publish_after_auxiliary_stop_and_recreate_is_superseded() -> anyhow::Result<()> {
        use crate::daemon::StopAuxiliaryBody;
        use crate::server::test_support as ts;
        use crate::session::{AuxiliaryTarget, Instance, LifecycleReservationError, Storage};
        use crate::tmux::test_helpers::TmuxTestSession;
        let Some(_home) = init_aux_test_env()? else {
            return Ok(());
        };
        // Keep the tmux server alive across the stop so the recreated pane gets a fresh id.
        let anchor = TmuxTestSession::new("aux-recreate-anchor");
        crate::tmux::Session::from_name(anchor.name()).create(
            "/tmp",
            Some("sleep 600"),
            "default",
        )?;
        let mut row = Instance::new("aux-recreate", "/tmp");
        let state = ts::build_native_test_app_state(vec![row.clone()]).await;
        row.source_profile = "default".into();
        let store = Storage::open_unwatched("default")?;
        let target = AuxiliaryTarget::Tool {
            tool_name: "probe".into(),
        };
        let pane = row
            .start_tool_with_size_in("probe", None, &store, None, None, false)?
            .0
            .session_name()
            .to_owned();
        let _guard = TmuxTestSession::from_name(pane.clone());
        let first = observe_created_pane_identity(&pane)?;
        let body = StopAuxiliaryBody {
            target: target.clone(),
            adoption: None,
        };
        stop_native_auxiliary(&state, &row.id, AuxiliaryStopRequest::Target(body)).await?;
        let mut next = ts::load_instances_from_disk_for_test("default").remove(0);
        let (recreated, created) =
            next.start_tool_with_size_in("probe", None, &store, None, None, false)?;
        assert!(created && recreated.session_name() == pane);
        let second = observe_created_pane_identity(&pane)?;
        assert_ne!(second.identity.pane_id, first.identity.pane_id);
        let err = publish_auxiliary_after_ensure(&state, row, target.clone(), pane.clone(), first)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LifecycleReservationError>(),
            Some(&LifecycleReservationError::Superseded)
        );
        let (_, published) =
            publish_auxiliary_after_ensure(&state, next, target, pane, second.clone()).await?;
        assert_eq!(published.identity.pane_id, second.identity.pane_id);
        Ok(())
    }
}
