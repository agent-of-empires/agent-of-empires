//! The published `_meta.aoe` schema accepts exactly the envelopes runtime accepts.

use agent_of_empires::acp::aoe_meta::{schema_json, Envelope};
use serde_json::json;

#[test]
fn schema_and_runtime_agree_on_presentation_by_version() {
    let root: serde_json::Value = serde_json::from_str(&schema_json()).unwrap();
    let envelope = json!({"$defs": root["$defs"], "$ref": "#/$defs/Envelope"});
    let schema = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&envelope)
        .unwrap();
    let long = "x".repeat(65);
    for (v, presentation, accepted) in [
        (3, json!({"role": "workflow"}), false),
        (3, json!({"label": long}), true),
        (4, json!({"role": "workflow"}), true),
        (4, json!({"label": long}), false),
    ] {
        let frame = json!({"v": v, "key": "k", "tool_presentation": presentation});
        let meta = json!({"aoe": frame}).as_object().cloned().unwrap();
        let runtime = Envelope::from_meta(&meta).is_ok();
        assert_eq!(
            (schema.is_valid(&frame), runtime),
            (accepted, accepted),
            "v{v} {presentation}"
        );
    }
}
