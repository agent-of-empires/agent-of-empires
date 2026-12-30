//! The published `_meta.aoe` schema accepts exactly the envelopes runtime accepts.

use agent_of_empires::acp::aoe_meta::{schema_json, Envelope};
use serde_json::json;

#[test]
fn schema_and_runtime_agree_on_fields_by_version() {
    let root: serde_json::Value = serde_json::from_str(&schema_json()).unwrap();
    let envelope = json!({"$defs": root["$defs"], "$ref": "#/$defs/Envelope"});
    let schema = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&envelope)
        .unwrap();
    let long = "x".repeat(65);
    for (v, field, value, accepted) in [
        (3, "tool_presentation", json!({"role": "workflow"}), false),
        (3, "tool_presentation", json!({"label": long}), true),
        (4, "tool_presentation", json!({"role": "workflow"}), true),
        (4, "tool_presentation", json!({"label": long}), false),
        (3, "rate_limit", json!({"status": "allowed"}), false),
        (3, "turn_error", json!({"kind": "other"}), false),
        (4, "turn_error", json!({"kind": "other"}), true),
        (
            3,
            "workflow_run",
            json!({"id": "w", "state": "ended", "status": "failed"}),
            false,
        ),
        (
            4,
            "workflow_run",
            json!({"id": "w", "state": "ended", "status": "failed"}),
            false,
        ),
        (
            5,
            "workflow_run",
            json!({"id": "w", "state": "ended", "status": "failed"}),
            false,
        ),
        (
            6,
            "workflow_run",
            json!({"id": "w", "state": "ended", "status": "failed"}),
            true,
        ),
        (
            5,
            "workflow_run",
            json!({"id": "w", "state": "ended"}),
            true,
        ),
        (
            6,
            "workflow_run",
            json!({"id": "w", "state": "started", "ttl_ms": 5, "status": "failed"}),
            false,
        ),
        (6, "output_redacted", json!(true), true),
        (4, "output_redacted", json!(true), false),
        (5, "output_redacted", json!(true), true),
    ] {
        let frame = json!({"v": v, "key": "k", field: value});
        let meta = json!({"aoe": frame}).as_object().cloned().unwrap();
        let runtime = Envelope::from_meta(&meta).is_ok();
        assert_eq!(
            (schema.is_valid(&frame), runtime),
            (accepted, accepted),
            "v{v} {field} {value}"
        );
    }
}
