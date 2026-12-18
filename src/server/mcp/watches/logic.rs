//! Edge detection and fire modes, free of I/O.

use crate::session::status_watch::{FireMode, StatusWatch};
use crate::session::Status;

/// A prompt a watch owes its watcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Fire {
    pub target: String,
    pub new: Status,
    pub prev: Option<Status>,
    /// Found by comparing, not by seeing the transition: after a restart or a lagged broadcast.
    pub catch_up: bool,
}

pub(super) fn is_finished(watch: &StatusWatch) -> bool {
    if watch.targets.is_empty() {
        return true;
    }
    match watch.fire {
        FireMode::Every => false,
        FireMode::First => watch.targets.iter().any(|t| t.fired),
        FireMode::Each => watch.targets.iter().all(|t| t.fired),
    }
}

fn open_for(watch: &StatusWatch, target: &str) -> bool {
    match watch.fire {
        FireMode::Every => true,
        FireMode::Each => watch
            .targets
            .iter()
            .any(|t| t.session_id == target && !t.fired),
        FireMode::First => !watch.targets.iter().any(|t| t.fired),
    }
}

/// A committed move of `target` from `prev` to `new`.
pub(super) fn on_change(
    watch: &mut StatusWatch,
    target: &str,
    prev: Status,
    new: Status,
) -> Option<Fire> {
    if !watch.targets.iter().any(|t| t.session_id == target) {
        return None;
    }
    let seen = watch
        .targets
        .iter()
        .any(|t| t.session_id == target && t.last_acted == Some(new));
    let fires = open_for(watch, target) && !seen && prev != new && watch.statuses.contains(&new);
    let entry = watch.targets.iter_mut().find(|t| t.session_id == target)?;
    entry.last_acted = Some(new);
    if !fires {
        return None;
    }
    entry.fired = true;
    Some(Fire {
        target: target.to_string(),
        new,
        prev: Some(prev),
        catch_up: false,
    })
}

/// `target`'s live status, compared with the one this watch last acted on.
pub(super) fn on_resync(watch: &mut StatusWatch, target: &str, current: Status) -> Option<Fire> {
    let last = watch
        .targets
        .iter()
        .find(|t| t.session_id == target)?
        .last_acted;
    if last == Some(current) {
        return None;
    }
    let fires = open_for(watch, target) && watch.statuses.contains(&current);
    let entry = watch.targets.iter_mut().find(|t| t.session_id == target)?;
    entry.last_acted = Some(current);
    if !fires {
        return None;
    }
    entry.fired = true;
    Some(Fire {
        target: target.to_string(),
        new: current,
        prev: last,
        catch_up: last.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::status_watch::WatchTarget;
    use Status::{Error, Idle, Running, Waiting};

    fn watch(fire: FireMode, statuses: &[Status], targets: &[&str]) -> StatusWatch {
        StatusWatch {
            id: 1,
            statuses: statuses.to_vec(),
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

    #[test]
    fn edge_fires_only_on_entering_a_watched_status() {
        let cases = [
            (&[Idle][..], Running, Idle, true),
            (&[Idle][..], Idle, Idle, false),
            (&[Idle][..], Running, Waiting, false),
            (&[Idle, Error][..], Idle, Error, true),
        ];
        for (set, prev, new, expect) in cases {
            let mut w = watch(FireMode::Every, set, &["a"]);
            let fire = on_change(&mut w, "a", prev, new);
            assert_eq!(fire.is_some(), expect, "{set:?} {prev:?}->{new:?}");
            if let Some(f) = fire {
                assert_eq!((f.new, f.prev, f.catch_up), (new, Some(prev), false));
            }
        }
    }

    #[test]
    fn unknown_target_never_fires() {
        let mut w = watch(FireMode::Every, &[Idle], &["a"]);
        assert_eq!(on_change(&mut w, "b", Running, Idle), None);
    }

    #[test]
    fn fire_modes() {
        let mut every = watch(FireMode::Every, &[Idle], &["a"]);
        assert!(on_change(&mut every, "a", Running, Idle).is_some());
        assert!(on_change(&mut every, "a", Idle, Running).is_none());
        assert!(on_change(&mut every, "a", Running, Idle).is_some());
        assert!(!is_finished(&every));

        let mut each = watch(FireMode::Each, &[Idle], &["a", "b"]);
        assert!(on_change(&mut each, "a", Running, Idle).is_some());
        assert!(on_change(&mut each, "a", Running, Idle).is_none());
        assert!(!is_finished(&each));
        assert!(on_change(&mut each, "b", Running, Idle).is_some());
        assert!(is_finished(&each));

        let mut first = watch(FireMode::First, &[Idle], &["a", "b"]);
        assert!(on_change(&mut first, "a", Running, Idle).is_some());
        assert!(is_finished(&first));
        assert!(on_change(&mut first, "b", Running, Idle).is_none());
    }

    #[test]
    fn resync_fires_once_for_an_unacted_status() {
        let mut w = watch(FireMode::Every, &[Idle], &["a"]);
        w.targets[0].last_acted = None;
        let fire = on_resync(&mut w, "a", Idle).expect("catch-up");
        assert!(!fire.catch_up);
        assert_eq!(fire.prev, None);
        assert_eq!(on_resync(&mut w, "a", Idle), None);

        let mut done = watch(FireMode::Each, &[Idle], &["a"]);
        done.targets[0].fired = true;
        assert_eq!(on_resync(&mut done, "a", Idle), None);
        assert_eq!(done.targets[0].last_acted, Some(Idle));
    }

    #[test]
    fn a_change_already_seen_by_a_resync_does_not_fire_again() {
        let mut w = watch(FireMode::Every, &[Idle], &["a"]);
        assert!(on_resync(&mut w, "a", Idle).is_some());
        assert_eq!(on_change(&mut w, "a", Running, Idle), None);
        assert!(on_change(&mut w, "a", Idle, Running).is_none());
        assert!(on_change(&mut w, "a", Running, Idle).is_some());
    }

    #[test]
    fn resync_records_unwatched_status_without_firing() {
        let mut w = watch(FireMode::Every, &[Idle], &["a"]);
        assert_eq!(on_resync(&mut w, "a", Waiting), None);
        assert_eq!(w.targets[0].last_acted, Some(Waiting));
        assert!(on_change(&mut w, "a", Waiting, Idle).is_some());
    }

    #[test]
    fn removing_a_target_can_finish_each() {
        let mut w = watch(FireMode::Each, &[Idle], &["a", "b"]);
        assert!(on_change(&mut w, "a", Running, Idle).is_some());
        w.targets.retain(|t| t.session_id != "b");
        assert!(is_finished(&w));
        w.targets.clear();
        assert!(is_finished(&watch(FireMode::Every, &[Idle], &[])));
    }
}
