//! Registering, listing and removing a session's watches.

use std::sync::Arc;

use super::super::reach::Reach;
use crate::server::api::sessions::{commit_status_watches_locked, lock_sessions_for_write};
use crate::server::state::AppState;
use crate::session::status_watch::{FireMode, StatusWatch, WatchTarget};
use crate::session::{Instance, Status};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WatchError {
    InvalidRequest(String),
    OutOfScope,
    NotFound,
    LimitReached,
    Persist,
}

#[derive(Clone, Debug)]
pub(super) struct NewWatch {
    pub targets: Vec<String>,
    pub statuses: Vec<Status>,
    pub fire: FireMode,
    pub fire_if_already: bool,
}

fn live(inst: &Instance) -> bool {
    !inst.is_trashed() && !inst.is_archived()
}

fn invalid(message: impl Into<String>) -> WatchError {
    WatchError::InvalidRequest(message.into())
}

/// The watch `req` would add for the caller, or why it is refused.
pub(super) fn plan_register(
    instances: &[Instance],
    reach: &Reach,
    req: &NewWatch,
) -> Result<StatusWatch, WatchError> {
    if req.statuses.is_empty() {
        return Err(invalid("Name at least one status to watch."));
    }
    if let Some(status) = req.statuses.iter().find(|s| !StatusWatch::watchable(**s)) {
        return Err(invalid(format!(
            "The status {} cannot be watched.",
            status.as_str()
        )));
    }
    let mut targets: Vec<&str> = Vec::new();
    for id in &req.targets {
        if !targets.contains(&id.as_str()) {
            targets.push(id);
        }
    }
    if targets.is_empty() || targets.len() > StatusWatch::MAX_TARGETS {
        return Err(invalid(format!(
            "Watch between 1 and {} sessions.",
            StatusWatch::MAX_TARGETS
        )));
    }
    if targets.contains(&reach.caller.as_str()) {
        return Err(invalid("A session cannot watch itself."));
    }
    let Some(me) = instances.iter().find(|i| i.id == reach.caller) else {
        return Err(WatchError::NotFound);
    };
    let mut seeded = Vec::with_capacity(targets.len());
    for id in targets {
        let target = instances
            .iter()
            .find(|i| i.id == id && live(i))
            .filter(|_| reach.reaches(instances, id))
            .ok_or(WatchError::OutOfScope)?;
        let answers_back = req.fire == FireMode::Every
            && target.status_watches.iter().any(|w| {
                w.fire == FireMode::Every
                    && w.targets.iter().any(|t| t.session_id == reach.caller)
                    && w.statuses.iter().any(|s| req.statuses.contains(s))
            });
        if answers_back {
            return Err(invalid(format!(
                "Session {id} already watches this one for the same statuses with `every`; each \
                 wake-up would wake the other forever."
            )));
        }
        seeded.push(WatchTarget {
            session_id: id.to_string(),
            last_acted: (!req.fire_if_already).then_some(target.status),
            fired: false,
        });
    }
    if me.status_watches.len() >= StatusWatch::MAX_PER_WATCHER {
        return Err(WatchError::LimitReached);
    }
    let highest = me.status_watches.iter().map(|w| w.id).max().unwrap_or(0);
    let id = me.status_watch_last_id.max(highest) + 1;
    Ok(StatusWatch {
        id,
        statuses: req.statuses.clone(),
        fire: req.fire,
        targets: seeded,
    })
}

pub(super) async fn register(
    state: &Arc<AppState>,
    reach: &Reach,
    req: NewWatch,
) -> Result<StatusWatch, WatchError> {
    let _held = lock_sessions_for_write(state, &[reach.caller.as_str()]).await;
    let watch = {
        let instances = state.instances.read().await;
        plan_register(&instances, reach, &req)?
    };
    let stored = watch.clone();
    commit_status_watches_locked(state, &reach.caller, move |watches, last_id| {
        *last_id = stored.id;
        watches.push(stored);
    })
    .await
    .map_err(|_| WatchError::Persist)?
    .ok_or(WatchError::NotFound)?;
    Ok(watch)
}

pub(super) async fn unregister(
    state: &Arc<AppState>,
    watcher: &str,
    watch_id: u64,
) -> Result<(), WatchError> {
    let _held = lock_sessions_for_write(state, &[watcher]).await;
    let removed = commit_status_watches_locked(state, watcher, move |watches, _| {
        let before = watches.len();
        watches.retain(|w| w.id != watch_id);
        before != watches.len()
    })
    .await
    .map_err(|_| WatchError::Persist)?;
    match removed {
        Some(true) => Ok(()),
        _ => Err(WatchError::NotFound),
    }
}

pub(super) async fn list(state: &Arc<AppState>, watcher: &str) -> Vec<StatusWatch> {
    let instances = state.instances.read().await;
    instances
        .iter()
        .find(|i| i.id == watcher)
        .map(|i| i.status_watches.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::McpAccess;

    fn session(id: &str, parent: Option<&str>) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.parent_session_id = parent.map(str::to_string);
        inst.source_profile = "default".to_string();
        inst
    }

    fn reach(caller: &str, level: McpAccess) -> Reach {
        Reach {
            caller: caller.to_string(),
            level,
            sandboxed: false,
            profile: "default".to_string(),
            unresolved: false,
        }
    }

    fn req(targets: &[&str], statuses: &[Status]) -> NewWatch {
        NewWatch {
            targets: targets.iter().map(|t| (*t).to_string()).collect(),
            statuses: statuses.to_vec(),
            fire: FireMode::Every,
            fire_if_already: false,
        }
    }

    fn tree() -> Vec<Instance> {
        vec![
            session("boss", None),
            session("kid", Some("boss")),
            session("kid2", Some("boss")),
            session("stranger", None),
        ]
    }

    #[test]
    fn register_validates() {
        let instances = tree();
        let boss = reach("boss", McpAccess::Tree);
        let idle = [Status::Idle];
        let bad = |r: &NewWatch| plan_register(&instances, &boss, r).unwrap_err();
        assert!(matches!(
            bad(&req(&["kid"], &[])),
            WatchError::InvalidRequest(_)
        ));
        for status in [Status::Unknown, Status::Creating, Status::Deleting] {
            assert!(matches!(
                bad(&req(&["kid"], &[status])),
                WatchError::InvalidRequest(_)
            ));
        }
        assert!(matches!(
            bad(&req(&[], &idle)),
            WatchError::InvalidRequest(_)
        ));
        let many: Vec<String> = (0..51).map(|i| format!("s{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(matches!(
            bad(&req(&many, &idle)),
            WatchError::InvalidRequest(_)
        ));
        assert!(matches!(
            bad(&req(&["boss"], &idle)),
            WatchError::InvalidRequest(_)
        ));
        assert_eq!(
            bad(&req(&["kid", "stranger"], &idle)),
            WatchError::OutOfScope
        );
        assert_eq!(bad(&req(&["nobody"], &idle)), WatchError::OutOfScope);

        let ok = plan_register(&instances, &boss, &req(&["kid", "kid", "kid2"], &idle)).unwrap();
        assert_eq!(ok.targets.len(), 2);
        assert_eq!(ok.id, 1);
    }

    #[test]
    fn trashed_targets_and_the_watch_limit_are_refused() {
        let mut instances = tree();
        instances[1].trash();
        let boss = reach("boss", McpAccess::Full);
        let idle = [Status::Idle];
        assert_eq!(
            plan_register(&instances, &boss, &req(&["kid"], &idle)).unwrap_err(),
            WatchError::OutOfScope
        );
        instances[0].status_watches = (1..=100)
            .map(|id| StatusWatch {
                id,
                statuses: idle.to_vec(),
                fire: FireMode::Every,
                targets: Vec::new(),
            })
            .collect();
        assert_eq!(
            plan_register(&instances, &boss, &req(&["kid2"], &idle)).unwrap_err(),
            WatchError::LimitReached
        );
        instances[0].status_watches.pop();
        let watch = plan_register(&instances, &boss, &req(&["kid2"], &idle)).unwrap();
        assert_eq!(watch.id, 100);

        instances[0].status_watches.clear();
        instances[0].status_watch_last_id = 100;
        let next = plan_register(&instances, &boss, &req(&["kid2"], &idle)).unwrap();
        assert_eq!(next.id, 101);
    }

    #[test]
    fn two_sessions_cannot_watch_each_other_with_every() {
        let mut instances = tree();
        let boss = reach("boss", McpAccess::Tree);
        let idle = [Status::Idle];
        instances[1].status_watches.push(StatusWatch {
            id: 1,
            statuses: idle.to_vec(),
            fire: FireMode::Every,
            targets: vec![WatchTarget {
                session_id: "boss".to_string(),
                last_acted: None,
                fired: false,
            }],
        });
        let looped = plan_register(&instances, &boss, &req(&["kid"], &idle)).unwrap_err();
        assert!(
            matches!(looped, WatchError::InvalidRequest(_)),
            "{looped:?}"
        );
        let mut once = req(&["kid"], &idle);
        once.fire = FireMode::First;
        assert!(plan_register(&instances, &boss, &once).is_ok());
        let other = req(&["kid"], &[Status::Error]);
        assert!(plan_register(&instances, &boss, &other).is_ok());
    }

    #[test]
    fn existing_status_seeds_last_acted_unless_fire_if_already() {
        let mut instances = tree();
        instances[1].status = Status::Idle;
        let boss = reach("boss", McpAccess::Tree);
        let mut r = req(&["kid"], &[Status::Idle]);
        let quiet = plan_register(&instances, &boss, &r).unwrap();
        assert_eq!(quiet.targets[0].last_acted, Some(Status::Idle));
        r.fire_if_already = true;
        let loud = plan_register(&instances, &boss, &r).unwrap();
        assert_eq!(loud.targets[0].last_acted, None);
    }
}
