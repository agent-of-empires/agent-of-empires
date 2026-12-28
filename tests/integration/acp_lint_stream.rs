//! `aoe acp lint-stream` exits 0 on a conformant stream and 1 on findings.

use std::io::Write;
use std::process::{Command, Stdio};

const VALID: &str = r####"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"claude-agent-acp","version":"0.99.1"},"_meta":{"aoe":{"proxy":{"plugin_id":"example.plugin","protocol_version":2,"primitive_schema_version":4,"handles":["parent_tool_call","ephemeral","background_task"]}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Task","_meta":{"aoe":{"v":4,"key":"call-t1","parent_tool_call":"t0"}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"},"_meta":{"aoe":{"v":4,"key":"busy-1","lease":{"id":"bg-1","kind":"busy","ttl_ms":30000}}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"later"},"_meta":{"aoe":{"v":4,"key":"tail-1","after_adapter_sequence":2,"ephemeral":true}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"bg"},"_meta":{"aoe":{"v":4,"key":"task-1","background_task":{"id":"b1","state":"started","ttl_ms":30000}}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"},"_meta":{"aoe":{"v":4,"key":"task-2","background_task":{"id":"b1","state":"ended","status":"failed","exit_code":2}}}}}}
"####;

const NO_HELLO: &str = r####"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Task","_meta":{"aoe":{"v":4,"key":"call-t1"}}}}}
"####;

const INVALID: &str = r####"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"_meta":{"aoe":{"proxy":{"plugin_id":"example.plugin","protocol_version":9,"primitive_schema_version":4,"handles":[]}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Task","_meta":{"aoe":{"v":4}}}}}
"####;

const UNCLAIMED: &str = r####"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"_meta":{"aoe":{"proxy":{"plugin_id":"example.plugin","protocol_version":2,"primitive_schema_version":4,"handles":["ephemeral"]}}}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Task","_meta":{"aoe":{"v":4,"key":"call-t1","parent_tool_call":"t0"}}}}}
"####;

fn lint(stream: &str, flags: &[&str]) -> (Option<i32>, String) {
    let home = tempfile::tempdir().expect("temp home");
    let mut child = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .args(["acp", "lint-stream"])
        .args(flags)
        .arg("-")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run aoe");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stream.as_bytes())
        .expect("write stream");
    let out = child.wait_with_output().expect("wait for aoe");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn exit_code_follows_the_findings() {
    let (code, stdout) = lint(VALID, &["--require-hello"]);
    assert_eq!((code, stdout.as_str()), (Some(0), ""));

    let (code, stdout) = lint(NO_HELLO, &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), ""));
    let (code, stdout) = lint(NO_HELLO, &["--require-hello"]);
    assert_eq!(code, Some(1));
    assert!(stdout.contains("hello_missing"), "{stdout}");

    let (code, stdout) = lint(INVALID, &["--require-hello"]);
    assert_eq!(code, Some(1));
    assert!(stdout.contains("invalid_hello"), "{stdout}");
    assert!(stdout.contains("bad_envelope"), "{stdout}");

    let (code, stdout) = lint(UNCLAIMED, &[]);
    assert_eq!(code, Some(1));
    assert!(
        stdout.contains("parent_tool_call, which the hello does not handle"),
        "{stdout}"
    );
}

fn preview_meta(id: &str) -> serde_json::Value {
    serde_json::json!({"aoe":{"v":4,"key":"preview","option_preview":{"option_id":id,"markdown":"why"}}})
}

fn permission_preview_frame(request: &str, local: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{
    "sessionId":"s","toolCall":{"toolCallId":"t"},"_meta":preview_meta(request),"options":[
        {"optionId":"allow","name":"Allow","kind":"allow_once","_meta":preview_meta(local)},
        {"optionId":"reject","name":"Reject","kind":"reject_once"}
    ]}})
}

fn form_preview_frame(request: &str, local: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0","id":2,"method":"elicitation/create","params":{
    "mode":"form","sessionId":"s","message":"Pick","_meta":preview_meta(request),"requestedSchema":{"type":"object","properties":{
        "titled":{"type":"string","oneOf":[{"const":"dup","title":"Duplicate","_meta":preview_meta(local)},{"const":"unique","title":"Unique"}],"enum":["shadow"]},
        "bare":{"type":"string","enum":["dup","bare"]},
        "titled_multi":{"type":"array","items":{"anyOf":[{"const":"multi","title":"Multi","_meta":preview_meta("multi")}] }},
        "bare_multi":{"type":"array","items":{"type":"string","enum":["bare_multi"]}}
    }}}})
}

#[test]
fn option_preview_targets_follow_runtime_scope() {
    use serde_json::Value;
    let stream = |frames: Vec<Value>| {
        frames
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let valid = stream(vec![
        permission_preview_frame("allow", "reject"),
        form_preview_frame("unique", "dup"),
        form_preview_frame("bare", "dup"),
        form_preview_frame("multi", "dup"),
        form_preview_frame("bare_multi", "dup"),
    ]);
    assert_eq!(lint(&valid, &[]), (Some(0), String::new()));
    // A local preview must activate target checks without a request-level preview.
    let local_only = |mut frame: Value| {
        frame["params"].as_object_mut().unwrap().remove("_meta");
        frame
    };
    let invalid = stream(vec![
        permission_preview_frame("missing", "reject"),
        local_only(permission_preview_frame("allow", "missing")),
        form_preview_frame("missing", "dup"),
        local_only(form_preview_frame("unique", "bare")),
        form_preview_frame("dup", "dup"),
        form_preview_frame("shadow", "dup"),
    ]);
    let (exit, output) = lint(&invalid, &["--json"]);
    assert_eq!(exit, Some(1), "{output}");
    let findings: Vec<Value> = serde_json::from_str(&output).expect("JSON findings");
    let got: Vec<_> = findings
        .iter()
        .map(|f| (f["line"].as_u64().unwrap(), f["code"].as_str().unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            (1, "unknown_option_preview"),
            (2, "unknown_option_preview"),
            (3, "unknown_option_preview"),
            (4, "unknown_option_preview"),
            (5, "ambiguous_option_preview"),
            (6, "unknown_option_preview")
        ]
    );
}

#[test]
fn option_previews_in_ignored_form_locations_have_no_target() {
    use serde_json::{Value, json};

    let frame = |property: Value| {
        json!({"jsonrpc":"2.0","id":2,"method":"elicitation/create","params":{
            "mode":"form","sessionId":"s","message":"Pick",
            "requestedSchema":{"type":"object","properties":{
                "subject":property,
                "other":{"type":"string","enum":["no","ghost"]}
            }}
        }})
    };
    let choice = |value: &str| json!({"const":value,"title":"Choice","_meta":preview_meta(value)});
    let stream = [
        frame(json!({"type":"boolean","oneOf":[choice("no")]})),
        frame(json!({"type":"array","oneOf":[choice("ghost")],
            "items":{"anyOf":[choice("real")]}})),
        frame(json!({"type":"boolean","items":{"anyOf":[choice("ghost")]}})),
        frame(
            json!({"type":"array","items":{"type":"string","enum":["real"],
            "anyOf":[choice("ghost")]}}),
        ),
        frame(json!({"type":"array","items":{"anyOf":[choice("real")]}})),
        frame(json!({"type":"string","oneOf":[choice("real")],"enum":["shadow"]})),
        frame(
            json!({"type":"boolean","oneOf":[{"const":"no","title":"Choice",
            "_meta":{"aoe":1}}]}),
        ),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");

    let (exit, output) = lint(&stream, &["--json"]);
    assert_eq!(exit, Some(1), "{output}");
    let findings: Vec<Value> = serde_json::from_str(&output).expect("JSON findings");
    let got: Vec<_> = findings
        .iter()
        .map(|f| (f["line"].as_u64().unwrap(), f["code"].as_str().unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            (1, "unknown_option_preview"),
            (2, "unknown_option_preview"),
            (3, "unknown_option_preview"),
            (4, "unknown_option_preview"),
            (7, "bad_envelope"),
        ]
    );
}
