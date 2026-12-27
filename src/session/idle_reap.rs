//! Pure decision logic for auto-stopping idle plain TUI/tmux sessions
//! (`session.auto_stop_idle_secs`).

use std::collections::HashSet;
use std::sync::Arc;

use crate::time::Timestamp;

use super::{Instance, Status, Storage};
use crate::file_watch::FileWatchService;

/// A plain session the reaper intends to auto-stop, with the inputs the caller needs to claim it
/// (`profile` to open the right storage, the resolved `threshold_secs` for the in-lock re-check).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleReapCandidate {
    pub session_id: String,
    pub profile: String,
    pub threshold_secs: u32,
}

/// Select the plain (non-structured view) sessions eligible for idle auto-stop.
pub fn idle_reap_candidates(
    instances: &[Instance],
    now: Timestamp,
    attached: &HashSet<String>,
    resolve_threshold: impl Fn(&str) -> u32,
) -> Vec<IdleReapCandidate> {
    let mut candidates = Vec::new();
    for inst in instances {
        if inst.is_structured() {
            continue;
        }
        let profile = inst.effective_profile();
        let threshold_secs = resolve_threshold(&profile);
        if threshold_secs == 0 {
            continue;
        }
        let is_attached = inst
            .tmux_session()
            .ok()
            .is_some_and(|s| attached.contains(s.name()));
        let is_fallback = crate::tmux::is_bundled_fallback_without_pane_detector(
            &crate::tmux::status_rules::detection_tool(
                &inst.source_profile,
                &inst.tool,
                &inst.detect_as,
            ),
        );
        let status = if is_fallback {
            inst.shown_status()
        } else {
            inst.status
        };
        if should_auto_stop_session(
            now,
            status,
            inst.idle_entered_at,
            inst.last_accessed_at,
            is_attached,
            threshold_secs,
        ) {
            candidates.push(IdleReapCandidate {
                session_id: inst.id.clone(),
                profile,
                threshold_secs,
            });
        }
    }
    candidates
}

/// Decide whether a plain (non-structured view) session should be auto-stopped for inactivity.
pub fn should_auto_stop_session(
    now: Timestamp,
    status: Status,
    idle_entered_at: Option<Timestamp>,
    last_accessed_at: Option<Timestamp>,
    is_attached: bool,
    threshold_secs: u32,
) -> bool {
    if threshold_secs == 0 {
        return false;
    }
    if status != Status::Idle {
        return false;
    }
    if is_attached {
        return false;
    }
    let Some(entered) = idle_entered_at else {
        return false;
    };
    let anchor = match last_accessed_at {
        Some(accessed) if accessed > entered => accessed,
        _ => entered,
    };
    match std::time::Duration::try_from(now - anchor) {
        Ok(elapsed) => elapsed.as_secs() >= threshold_secs as u64,
        // Negative duration (anchor in the future / clock skew): not eligible.
        Err(_) => false,
    }
}

/// Atomically claim an idle session for auto-stop, under the per-profile storage file lock so
/// concurrent reapers against the same on-disk state cannot double-stop it. `on_claim` runs under
/// that lock, before anyone can read the stop.
pub fn claim_idle_stop(
    profile: &str,
    file_watch: Arc<FileWatchService>,
    session_id: &str,
    now: Timestamp,
    threshold_secs: u32,
    on_claim: impl FnOnce(),
) -> anyhow::Result<Option<Instance>> {
    let storage = Storage::new(profile, file_watch)?;
    storage.update(|instances, _groups| {
        let Some(inst) = instances.iter_mut().find(|i| i.id == session_id) else {
            return Ok(None);
        };
        // Defense in depth: never stop a structured view row through the plain-session path, even
        // if a caller reached here without going through `idle_reap_candidates` (which already
        // excludes structured view sessions).
        if inst.is_structured() {
            return Ok(None);
        }
        let is_fallback = crate::tmux::is_bundled_fallback_without_pane_detector(
            &crate::tmux::status_rules::detection_tool(
                &inst.source_profile,
                &inst.tool,
                &inst.detect_as,
            ),
        );
        let status = if is_fallback {
            inst.shown_status()
        } else {
            inst.status
        };
        let eligible = should_auto_stop_session(
            now,
            status,
            inst.idle_entered_at,
            inst.last_accessed_at,
            false,
            threshold_secs,
        );
        if !eligible {
            return Ok(None);
        }
        on_claim();
        inst.status = Status::Stopped;
        Ok(Some(inst.clone()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Duration;

    fn now() -> Timestamp {
        Timestamp::now()
    }

    #[test]
    fn should_auto_stop_session_cases() {
        let n = now();
        let idle = Status::Idle;
        // (status, idle-entered secs ago, last-accessed secs ago, attached, threshold, stop?)
        type Case = (Status, Option<i64>, Option<i64>, bool, u32, bool);
        let cases: &[Case] = &[
            (idle, Some(36000), None, false, 0, false),
            (Status::Running, Some(36000), None, false, 60, false),
            (Status::Waiting, Some(36000), None, false, 60, false),
            (Status::Error, Some(36000), None, false, 60, false),
            (idle, Some(36000), None, true, 60, false),
            (idle, None, None, false, 60, false),
            (idle, Some(120), None, false, 60, true),
            (idle, Some(30), None, false, 60, false),
            (idle, Some(60), None, false, 60, true),
            // A later access re-anchors the idle window; an earlier one does not.
            (idle, Some(7200), Some(10), false, 60, false),
            (idle, Some(120), Some(18000), false, 60, true),
            // Anchor in the future (clock skew).
            (idle, Some(-60), None, false, 60, false),
        ];
        for &(status, entered, accessed, attached, secs, stop) in cases {
            let ago = |s: i64| n - Duration::seconds(s);
            let got = should_auto_stop_session(
                n,
                status,
                entered.map(ago),
                accessed.map(ago),
                attached,
                secs,
            );
            assert_eq!(
                got, stop,
                "{status:?} {entered:?} {accessed:?} {attached} {secs}"
            );
        }
    }

    fn idle_instance(title: &str) -> Instance {
        let mut inst = Instance::new(title, "/tmp/idle-reap-test");
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - Duration::seconds(120));
        inst
    }

    #[test]
    #[serial_test::serial]
    fn claim_is_single_shot_under_storage_lock() {
        let temp = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::isolate_home(temp.path());

        let inst = idle_instance("claimable");
        let id = inst.id.clone();
        let storage = Storage::new_unwatched("test-profile").unwrap();
        storage
            .update(|instances, _groups| {
                instances.push(inst);
                Ok(())
            })
            .unwrap();

        let now = Timestamp::now();
        // Only the claim that stops the session reports it.
        for wins in [true, false] {
            let mut reported = false;
            let claim = claim_idle_stop(
                "test-profile",
                FileWatchService::noop(),
                &id,
                now,
                60,
                || reported = true,
            );
            assert_eq!((claim.unwrap().is_some(), reported), (wins, wins));
        }

        let stored = storage.load().unwrap();
        assert_eq!(stored[0].status, Status::Stopped);
    }

    #[test]
    #[serial_test::serial]
    fn a_live_pane_without_detection_is_never_an_idle_candidate() {
        // A live pane whose tool has no detector shows as Running to Clients while the stored
        // status is Idle; idle auto-stop and the sleep inhibitor must read the shown status.
        let _registry = crate::plugin::install_test_registry(vec![]);
        let mut inst = idle_instance("unreadable-live-pane");
        inst.tool = "omp".into();
        assert_eq!(
            inst.shown_status(),
            Status::Running,
            "shown as Running while stored Idle"
        );
        let candidates = idle_reap_candidates(
            std::slice::from_ref(&inst),
            Timestamp::now(),
            &HashSet::new(),
            |_| 60,
        );
        assert!(
            candidates.is_empty(),
            "an unreadable live pane is never auto-stopped"
        );
        assert!(
            inst.has_recent_activity(std::time::Duration::from_secs(5)),
            "an unreadable live pane counts as active"
        );
    }
}
