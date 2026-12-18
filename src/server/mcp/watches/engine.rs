//! Turns committed status and lifecycle changes into the prompts watches owe their watchers.

use std::sync::Arc;

use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;

use super::super::reach::{reach_for, Reach};
use super::delivery::{ended_line, fire_line, Deliver, Line, SubmitDeliver};
use super::logic::{is_finished, on_change, on_resync};
use crate::server::api::sessions::{commit_status_watches_locked, lock_sessions_for_write};
use crate::server::state::AppState;
use crate::session::lifecycle::{LifecycleChange, LifecycleKind};
use crate::session::status_change::StatusChange;
use crate::session::status_watch::StatusWatch;
use crate::session::{Instance, Status};

pub(super) enum Event<'a> {
    Change {
        target: &'a str,
        prev: Status,
        new: Status,
        catch_up: bool,
    },
    /// Compare every target's live status and reach with what the watch last acted on.
    Resync,
}

/// Applies `event` to `watches` and returns what the watcher is owed. Targets that were
/// deleted, trashed, archived or left the watcher's reach end with a line saying so.
pub(super) fn step(
    watches: &mut Vec<StatusWatch>,
    instances: &[Instance],
    reach: &Reach,
    event: &Event<'_>,
) -> Vec<Line> {
    let mut lines = Vec::new();
    for watch in watches.iter_mut() {
        let ids: Vec<String> = match event {
            Event::Change { target, .. } => {
                if !watch.targets.iter().any(|t| t.session_id == *target) {
                    continue;
                }
                vec![(*target).to_string()]
            }
            Event::Resync => watch.targets.iter().map(|t| t.session_id.clone()).collect(),
        };
        for id in ids {
            let inst = instances.iter().find(|i| i.id == id);
            let title = match inst {
                Some(i) if reach.reaches(instances, &id) => i.title.as_str(),
                Some(_) => "unreachable session",
                None => "deleted session",
            };
            let ended = match inst {
                None => Some("was deleted"),
                Some(i) if i.is_trashed() => Some("was trashed"),
                Some(i) if i.is_archived() => Some("was archived"),
                Some(_) if !reach.reaches(instances, &id) => Some("is no longer in your reach"),
                Some(_) => None,
            };
            if let Some(why) = ended {
                watch.targets.retain(|t| t.session_id != id);
                lines.push(ended_line(watch.id, title, &id, why));
                continue;
            }
            let fire = match event {
                Event::Change {
                    prev,
                    new,
                    catch_up,
                    ..
                } => on_change(watch, &id, *prev, *new).map(|mut fire| {
                    fire.catch_up = *catch_up;
                    fire
                }),
                Event::Resync => {
                    let current = inst.map_or(Status::Unknown, |i| i.status);
                    on_resync(watch, &id, current)
                }
            };
            if let Some(fire) = fire {
                lines.push(fire_line(watch.id, title, &fire));
            }
        }
    }
    watches.retain(|w| !is_finished(w));
    lines
}

/// Runs `event` for one watcher: persists the new state of its watches, then delivers.
pub(super) async fn apply<D: Deliver>(
    state: &Arc<AppState>,
    deliver: &D,
    watcher: &str,
    event: &Event<'_>,
) {
    let lines = {
        let _held = lock_sessions_for_write(state, &[watcher]).await;
        let reach = reach_for(state, watcher).await;
        let (lines, changed) = {
            let instances = state.instances.read().await;
            let Some(me) = instances.iter().find(|i| i.id == watcher) else {
                return;
            };
            if !reach.present(&instances) {
                return;
            }
            let mut watches = me.status_watches.clone();
            let lines = step(&mut watches, &instances, &reach, event);
            (lines, (watches != me.status_watches).then_some(watches))
        };
        if let Some(watches) = changed {
            if commit_status_watches_locked(state, watcher, move |stored, _| *stored = watches)
                .await
                .is_err()
            {
                tracing::warn!(target: "http.mcp", session = %watcher, "a watch update was not saved");
                return;
            }
        }
        lines
    };
    if !lines.is_empty() {
        Box::pin(deliver.deliver(watcher, lines)).await;
    }
}

/// Sessions holding a watch, or one on `target`.
async fn watchers(state: &AppState, target: Option<&str>) -> Vec<String> {
    let instances = state.instances.read().await;
    instances
        .iter()
        .filter(|i| {
            i.status_watches
                .iter()
                .any(|w| target.is_none_or(|t| w.targets.iter().any(|x| x.session_id == t)))
        })
        .map(|i| i.id.clone())
        .collect()
}

pub(super) async fn resync<D: Deliver>(state: &Arc<AppState>, deliver: &D) {
    for watcher in watchers(state, None).await {
        apply(state, deliver, &watcher, &Event::Resync).await;
    }
}

pub(crate) async fn resync_one(state: &Arc<AppState>, watcher: &str) {
    apply(
        state,
        &SubmitDeliver::new(state.clone()),
        watcher,
        &Event::Resync,
    )
    .await;
}

async fn on_status<D: Deliver>(state: &Arc<AppState>, deliver: &D, change: &StatusChange) {
    if change.rearms_error() {
        return;
    }
    let event = Event::Change {
        target: &change.instance_id,
        prev: change.old,
        new: change.new,
        catch_up: change.boot_seed,
    };
    for watcher in watchers(state, Some(&change.instance_id)).await {
        apply(state, deliver, &watcher, &event).await;
    }
}

fn reshapes_watches(kind: LifecycleKind) -> bool {
    matches!(
        kind,
        LifecycleKind::Deleted
            | LifecycleKind::Trashed
            | LifecycleKind::Archived
            | LifecycleKind::Restored
            | LifecycleKind::Unarchived
    )
}

pub(super) async fn run<D: Deliver>(
    state: Arc<AppState>,
    deliver: D,
    mut statuses: broadcast::Receiver<StatusChange>,
    mut lifecycle: broadcast::Receiver<LifecycleChange>,
    shutdown: CancellationToken,
) {
    resync(&state, &deliver).await;
    loop {
        tokio::select! {
            recv = statuses.recv() => match recv {
                Ok(change) => Box::pin(on_status(&state, &deliver, &change)).await,
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(target: "http.mcp", lagged = n, "watch engine lagged on status changes");
                    Box::pin(resync(&state, &deliver)).await;
                }
                Err(RecvError::Closed) => return,
            },
            recv = lifecycle.recv() => match recv {
                Ok(change) if reshapes_watches(change.kind) => Box::pin(resync(&state, &deliver)).await,
                Ok(_) => {}
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(target: "http.mcp", lagged = n, "watch engine lagged on lifecycle changes");
                    Box::pin(resync(&state, &deliver)).await;
                }
                Err(RecvError::Closed) => return,
            },
            _ = shutdown.cancelled() => return,
        }
    }
}

pub(crate) fn spawn(state: Arc<AppState>) {
    let deliver = SubmitDeliver::new(state.clone());
    let statuses = state.status_tx.subscribe();
    let lifecycle = state.lifecycle.subscribe();
    let shutdown = state.shutdown.clone();
    state.runtime.work.spawn(
        "watches.engine",
        run(state.clone(), deliver, statuses, lifecycle, shutdown),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::McpAccess;
    use crate::session::status_watch::{FireMode, WatchTarget};
    use Status::{Idle, Running};

    fn session(id: &str, parent: Option<&str>) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.parent_session_id = parent.map(str::to_string);
        inst.source_profile = "default".to_string();
        inst
    }

    fn reach(level: McpAccess) -> Reach {
        Reach {
            caller: "boss".to_string(),
            level,
            sandboxed: false,
            profile: "default".to_string(),
            unresolved: false,
        }
    }

    fn watch(fire: FireMode, targets: &[&str]) -> StatusWatch {
        StatusWatch {
            id: 3,
            statuses: vec![Idle],
            fire,
            targets: targets
                .iter()
                .map(|t| WatchTarget {
                    session_id: (*t).to_string(),
                    last_acted: Some(Running),
                    fired: false,
                })
                .collect(),
        }
    }

    fn world() -> Vec<Instance> {
        vec![
            session("boss", None),
            session("kid", Some("boss")),
            session("kid2", Some("boss")),
            session("stranger", None),
        ]
    }

    fn change(target: &str) -> Event<'_> {
        Event::Change {
            target,
            prev: Running,
            new: Idle,
            catch_up: false,
        }
    }

    #[test]
    fn a_change_to_a_watched_status_fires_and_first_ends_the_watch() {
        let instances = world();
        let mut watches = vec![watch(FireMode::First, &["kid", "kid2"])];
        let lines = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &change("kid"),
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].text.contains("(kid) is now Idle (was Running)"));
        assert!(watches.is_empty());
    }

    #[test]
    fn a_change_to_an_unwatched_target_is_ignored() {
        let instances = world();
        let mut watches = vec![watch(FireMode::Every, &["kid"])];
        let lines = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &change("kid2"),
        );
        assert!(lines.is_empty());
        assert_eq!(watches[0].targets[0].last_acted, Some(Running));
    }

    #[test]
    fn resync_recovers_a_missed_edge_and_fires_once() {
        let mut instances = world();
        instances[1].status = Idle;
        let mut watches = vec![watch(FireMode::Every, &["kid"])];
        let first = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &Event::Resync,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].text.contains("noticed late"));
        let again = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &Event::Resync,
        );
        assert!(again.is_empty());
    }

    #[test]
    fn trashed_deleted_and_unreachable_targets_end_with_one_line_and_no_status() {
        let mut instances = world();
        instances[1].trash();
        instances.retain(|i| i.id != "kid2");
        instances[2].status = Idle;
        let mut watches = vec![watch(FireMode::Each, &["kid", "kid2", "stranger"])];
        let lines = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &Event::Resync,
        );
        let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(text.len(), 3, "{text:?}");
        assert!(text[0].contains("was trashed"));
        assert!(text[1].contains("was deleted"));
        assert!(text[2].contains("is no longer in your reach"));
        assert!(text.iter().all(|t| !t.contains("is now")));
        assert!(watches.is_empty());
        let again = step(
            &mut watches,
            &instances,
            &reach(McpAccess::Tree),
            &Event::Resync,
        );
        assert!(again.is_empty());
    }

    #[test]
    fn each_watch_still_ends_when_a_remaining_target_is_removed() {
        let mut instances = world();
        instances[1].status = Running;
        instances[2].trash();
        let mut watches = vec![watch(FireMode::Each, &["kid", "kid2"])];
        let tree = reach(McpAccess::Tree);
        let ended = step(&mut watches, &instances, &tree, &Event::Resync);
        assert_eq!(ended.len(), 1);
        assert!(ended[0].text.contains("was trashed"));
        assert_eq!(watches.len(), 1);
        let lines = step(&mut watches, &instances, &tree, &change("kid"));
        assert_eq!(lines.len(), 1);
        assert!(watches.is_empty());
    }
}
