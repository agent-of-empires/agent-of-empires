//! Pins the persisted shape of every type a migration may need to rewrite. A changed
//! field name or type fails here until a migration ships and the snapshot is updated.

use crate::session::test_support::{assert_matches_snapshot, shape_skeleton};
use serde_json::json;

const SNAPSHOT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tests/fixtures/persisted-shapes.json"
);

#[test]
fn persisted_shapes_match_the_snapshot() {
    // `Config` is config.toml, which never carries `app_state` (state.toml does).
    let mut config = crate::session::config::persisted_sample::config();
    config.as_object_mut().unwrap().remove("app_state");

    let instance_allow_empty = &[
        (
            "staged_sandbox_switch.predecessor.apple_route",
            "only Apple guests record an Apple route; this sample uses Docker",
        ),
        (
            "staged_sandbox_switch.predecessor.incarnation",
            "only Apple guests record creation evidence; this sample uses Docker",
        ),
        (
            "staged_sandbox_switch.target.guest.apple_route",
            "only Apple guests record an Apple route; this sample uses Docker",
        ),
        (
            "staged_sandbox_switch.target.guest.incarnation",
            "only Apple guests record creation evidence; this sample uses Docker",
        ),
    ];
    let actual = json!({
        "current_version": super::CURRENT_VERSION,
        "types": {
            "AppStateConfig": shape_skeleton(&crate::session::config::persisted_sample::app_state(), &[]),
            "Config": shape_skeleton(&config, &[]),
            "Instance": shape_skeleton(&crate::session::persisted_instance_sample(), instance_allow_empty),
            "WorkerRecord": shape_skeleton(&crate::process::worker_registry::persisted_sample(), &[]),
        },
    });
    assert_matches_snapshot(std::path::Path::new(SNAPSHOT), &actual);
}

#[test]
fn skeleton_rejects_uncovered_shapes_unless_allowlisted() {
    let sample = json!({"a": null, "b": [], "c": {"d": [1, "x"]}});
    let result = std::panic::catch_unwind(|| shape_skeleton(&sample, &[]));
    assert!(result.is_err());

    let skeleton = shape_skeleton(&sample, &[("a", "never set"), ("b", "never set")]);
    assert_eq!(
        skeleton,
        json!({"a": "null", "b": [], "c": {"d": ["number", "string"]}})
    );
}
