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
    let task = |description: String| json!({"id": "t", "state": "started", "ttl_ms": 5, "description": description});
    for (v, field, value, accepted) in [
        (3, "tool_presentation", json!({"role": "workflow"}), false),
        (3, "tool_presentation", json!({"label": long}), true),
        (4, "tool_presentation", json!({"role": "workflow"}), true),
        (4, "tool_presentation", json!({"label": long}), false),
        (3, "rate_limit", json!({"status": "allowed"}), false),
        (3, "turn_error", json!({"kind": "other"}), false),
        (4, "turn_error", json!({"kind": "other"}), true),
        (4, "output_redacted", json!(true), false),
        (5, "output_redacted", json!(true), true),
        (4, "background_task", task("d".into()), false),
        (5, "background_task", task("d".into()), false),
        (
            5,
            "background_task",
            json!({"id": "t", "state": "started", "ttl_ms": 5}),
            true,
        ),
        (6, "output_redacted", json!(true), true),
        (6, "background_task", task("é".repeat(256)), true),
        (6, "background_task", task("é".repeat(257)), false),
        (
            6,
            "background_task",
            json!({"id": "t", "state": "ended", "description": "d"}),
            false,
        ),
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

#[test]
fn background_task_description_presence_respects_version_and_phase() {
    let root: serde_json::Value = serde_json::from_str(&schema_json()).unwrap();
    let published: serde_json::Value =
        serde_json::from_str(include_str!("../../assets/aoe-meta-v5.schema.json")).unwrap();
    for (schema_root, versions) in [(root, 3..=6), (published, 5..=5)] {
        let envelope = json!({"$defs": schema_root["$defs"], "$ref": "#/$defs/Envelope"});
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&envelope)
            .unwrap();
        for v in versions {
            for state in ["started", "ended"] {
                for description in [None, Some(serde_json::Value::Null), Some(json!("work"))] {
                    let accepted = description.is_none() || (v == 6 && state == "started");
                    let mut task = json!({"id": "task", "state": state});
                    if state == "started" {
                        task["ttl_ms"] = json!(5);
                    }
                    if let Some(description) = description {
                        task["description"] = description;
                    }
                    let frame = json!({"v": v, "key": "k", "background_task": task});
                    let meta = json!({"aoe": frame}).as_object().cloned().unwrap();
                    assert_eq!(
                        (schema.is_valid(&frame), Envelope::from_meta(&meta).is_ok()),
                        (accepted, accepted),
                        "{frame}"
                    );
                }
            }
        }
    }
}
