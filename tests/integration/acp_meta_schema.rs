//! The published `_meta.aoe` schema accepts exactly the envelopes runtime accepts.

use agent_of_empires::acp::aoe_meta::{schema_json, Envelope};
use serde_json::{json, Value};

#[test]
fn schema_and_runtime_agree_on_v5_fields_by_version() {
    let root: Value = serde_json::from_str(&schema_json()).unwrap();
    let envelope = json!({"$defs": root["$defs"], "$ref": "#/$defs/Envelope"});
    let schema = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&envelope)
        .unwrap();
    let mismatches: Vec<String> = version_rows()
        .into_iter()
        .chain(v5_field_rows())
        .filter_map(|(v, field, value, accepted)| {
            let row = format!("v{v} {field} {:.120}", value.to_string());
            let frame = json!({"v": v, "key": "k", field: value});
            let meta = json!({"aoe": frame}).as_object().cloned().unwrap();
            let got = (schema.is_valid(&frame), Envelope::from_meta(&meta).is_ok());
            (got != (accepted, accepted))
                .then(|| format!("{row}: want {accepted}, (schema, runtime) = {got:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

type Row = (u32, &'static str, Value, bool);

fn started(id: &str, extra: Value) -> Value {
    let mut frame = json!({"id": id, "state": "started", "ttl_ms": 1});
    let extra = extra.as_object().unwrap().clone();
    frame.as_object_mut().unwrap().extend(extra);
    frame
}

fn version_rows() -> Vec<Row> {
    let long = "x".repeat(65);
    let full = json!({"id": "a", "name": "n", "phase": "p", "state": "completed", "result": "r"});
    let mut rows = vec![
        (3, "tool_presentation", json!({"role": "workflow"}), false),
        (3, "tool_presentation", json!({"label": long}), true),
        (4, "tool_presentation", json!({"role": "workflow"}), true),
        (4, "tool_presentation", json!({"label": long}), false),
        (3, "rate_limit", json!({"status": "allowed"}), false),
        (3, "turn_error", json!({"kind": "other"}), false),
        (4, "turn_error", json!({"kind": "other"}), true),
    ];
    for (field, value) in [
        (
            "background_task",
            started("t", json!({"description": "ls"})),
        ),
        (
            "workflow_run",
            json!({"id": "r", "state": "ended", "status": "failed"}),
        ),
        ("workflow_run", started("r", json!({"agents": [full]}))),
        ("workflow_run", started("r", json!({"agents": []}))),
    ] {
        rows.extend([3, 4, 5].map(|v| (v, field, value.clone(), v == 5)));
    }
    rows
}

fn v5_field_rows() -> Vec<Row> {
    let task = |extra| started("t", extra);
    let run = |extra| started("r", extra);
    let agents = |list: Value| run(json!({"agents": list}));
    let agent = |id: &str, state: &str| json!({"id": id, "name": "n", "state": state});
    let many = |n: usize| -> Value { (0..n).map(|i| agent(&i.to_string(), "failed")).collect() };
    let described_end = |text: &str| json!({"id": "t", "state": "ended", "description": text});
    [
        (
            "background_task",
            json!({"id": "t", "state": "ended"}),
            true,
        ),
        ("background_task", described_end("ls"), false),
        ("background_task", task(json!({"description": 7})), false),
        ("workflow_run", run(json!({})), true),
        ("workflow_run", run(json!({"status": "failed"})), false),
        (
            "workflow_run",
            json!({"id": "r", "state": "ended", "status": "lost"}),
            false,
        ),
        ("workflow_run", agents(json!([])), true),
        ("workflow_run", agents(json!([agent("a", "running")])), true),
        ("workflow_run", agents(json!([agent("a", "stopped")])), true),
        ("workflow_run", agents(json!([agent("a", "queued")])), false),
        ("workflow_run", agents(agent("a", "running")), false),
        (
            "workflow_run",
            agents(json!([agent(" ", "running")])),
            false,
        ),
        (
            "workflow_run",
            agents(json!([{"id": "a", "state": "running"}])),
            false,
        ),
        ("workflow_run", agents(many(256)), true),
        ("workflow_run", agents(many(257)), false),
    ]
    .map(|(field, value, accepted)| (5, field, value, accepted))
    .to_vec()
}
