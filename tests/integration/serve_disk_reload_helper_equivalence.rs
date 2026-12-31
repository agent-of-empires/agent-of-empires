//! What a disk reload keeps of the in-memory row, per `StatusSource`:
//! `DiskOnly` keeps the prior in-memory `status` while `TmuxApplied` trusts the
//! scrape the caller applied.
//!
//! Drives `reload_state_instances_from_disk` through
//! `crate::server::test_support`, since the merge is not visible through
//! `GET /api/sessions`.

use agent_of_empires::server::test_support::build_test_app_state;
use agent_of_empires::server::test_support::{
    reload_disk_only_for_test, reload_tmux_applied_for_test,
};
use agent_of_empires::session::{DetectionState, Instance, Status};
use agent_of_empires::time::Timestamp;

#[tokio::test]
#[serial_test::parallel]
async fn reload_state_instances_from_disk_disk_only_preserves_prior_status() {
    let probe = std::time::Instant::now();
    let mut prior = Instance::new("seed", "/tmp/seed");
    prior.status = Status::Running;
    prior.last_error_check = Some(probe);
    prior.last_error.set("boom".to_string());
    prior.last_accessed_at = Some(Timestamp::parse_rfc3339("2024-06-01T00:00:00Z").unwrap());
    let prior_id = prior.id.clone();
    let state = build_test_app_state(vec![prior]);

    let mut fresh = Instance::new("seed", "/tmp/seed");
    fresh.id = prior_id.clone();
    fresh.status = Status::Idle;
    fresh.last_accessed_at = Some(Timestamp::parse_rfc3339("2024-05-01T00:00:00Z").unwrap());

    reload_disk_only_for_test(&state, vec![fresh], Vec::new()).await;

    let result = state.instances.read().await;
    assert_eq!(result.len(), 1);
    let row = &result[0];
    assert_eq!(row.id, prior_id);
    assert_eq!(
        row.status,
        Status::Running,
        "DiskOnly: prior in-memory status must win"
    );
    assert_eq!(
        row.last_error_check,
        Some(probe),
        "runtime field preserved unconditionally"
    );
    assert_eq!(
        row.last_error.as_deref(),
        None,
        "healthy merged status drops the stale last_error (#1271)"
    );
    assert_eq!(
        row.last_accessed_at.unwrap().as_unix_secs(),
        Timestamp::parse_rfc3339("2024-06-01T00:00:00Z")
            .unwrap()
            .as_unix_secs(),
        "monotonic-max last_accessed_at",
    );
}

/// #2865 / #3642: `status_poll_loop` calls `update_status_with_metadata` on
/// the `fresh` vector (after seeding it from the prior in-memory tracking)
/// BEFORE this helper runs, so by the time `TmuxApplied` reaches here `fresh`
/// already holds this tick's authoritative decisions. If the merge instead
/// restored the prior in-memory snapshot (taken before that decision ran), it
/// would wipe out the just-computed `unknown_since` advancement and the
/// detection this tick just resolved, every single tick.
#[tokio::test]
#[serial_test::parallel]
async fn reload_state_instances_from_disk_tmux_applied_trusts_fresh_tick_tracking() {
    let mut prior = Instance::new("seed", "/tmp/seed");
    prior.ever_confirmed_present = false;
    prior.unknown_since = None;
    prior.detection = DetectionState {
        pending: Some(Status::Idle),
        ..Default::default()
    };
    let prior_id = prior.id.clone();
    let state = build_test_app_state(vec![prior]);

    // Simulates status_poll_loop having already run
    // `update_status_with_metadata` on a disk-fresh instance seeded from the
    // prior tick's tracking fields: this tick's tmux probe found the server
    // still unreachable, so `unknown_since` advanced from `None` to `Some`,
    // and the pending proposal was confirmed and cleared.
    let advanced_since = std::time::Instant::now();
    let mut fresh = Instance::new("seed", "/tmp/seed");
    fresh.id = prior_id.clone();
    fresh.ever_confirmed_present = false;
    fresh.unknown_since = Some(advanced_since);

    reload_tmux_applied_for_test(&state, vec![fresh], Vec::new()).await;

    let result = state.instances.read().await;
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].unknown_since,
        Some(advanced_since),
        "TmuxApplied must trust fresh's just-computed unknown_since, not the \
         prior in-memory snapshot taken before this tick's status decision"
    );
    assert_eq!(
        result[0].detection.pending, None,
        "TmuxApplied must trust fresh's resolved detection, or a proposal the \
         tick just published comes straight back"
    );
    assert!(
        !result[0].ever_confirmed_present,
        "unrelated field unaffected by the advancement"
    );
}
