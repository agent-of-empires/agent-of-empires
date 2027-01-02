//! Migration-only recognizer for named JSON emitted by the three pinned v9
//! CheckpointRef serializers. This identifies a format, not a row's writer.

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};

pub(super) enum Layout {
    Main(MainEvidence),
    Workflow,
    AssignmentCompatible,
}

impl Layout {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Main(_) => "main",
            Self::Workflow => "workflow",
            Self::AssignmentCompatible => "assignment_compatible",
        }
    }
}

pub(super) struct MainEvidence {
    pub(super) last_seq: i64,
    pub(super) operation_diagnostic_origin: Option<Value>,
    pub(super) operation_error: Option<Value>,
    pub(super) operation_diagnostic: Option<String>,
    pub(super) startup_diagnostic: Option<String>,
    pub(super) operation_output_uncertain: bool,
}

pub(super) fn classify(bytes: &[u8]) -> Result<Layout, &'static str> {
    let Unique(Value::Object(mut envelope)) =
        serde_json::from_slice(bytes).map_err(|_| "invalid_checkpoint_json")?
    else {
        return Err("invalid_checkpoint_layout");
    };
    let state = envelope
        .get("state")
        .and_then(Value::as_object)
        .ok_or("invalid_checkpoint_layout")?;
    // These discriminators describe *emitted* keys, not defaults accepted by
    // the old readers. In particular a required null origin is still present.
    let main = envelope.contains_key("operation_diagnostic_origin");
    let workflow = envelope.contains_key("run_owners");
    let (envelope_extra, state_extra, lifecycle) = match (main, workflow) {
        (true, true) => return Err("ambiguous_checkpoint_layout"),
        (true, false) => (MAIN_ENVELOPE, MAIN_STATE, OPEN_LIFECYCLE_STATE),
        (false, true) => (WORKFLOW_ENVELOPE, EMPTY, WORKFLOW_LIFECYCLE_STATE),
        (false, false) => (EMPTY, ASSIGNMENT_STATE, OPEN_LIFECYCLE_STATE),
    };
    if !matches_fields(&envelope, &[ENVELOPE, envelope_extra], None)
        || !matches_fields(state, &[STATE, state_extra, lifecycle], None)
    {
        return Err("invalid_checkpoint_layout");
    }

    let rows = |name| {
        state
            .get(name)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    if envelope["resources"].as_array().map(Vec::len) != Some(rows("background_agents"))
        || envelope["children"].as_array().map(Vec::len) != Some(rows("subagents"))
        || (workflow
            && envelope["run_owners"].as_array().map(Vec::len) != Some(rows("lifecycle_runs")))
        || (envelope["armed_monitor_worked"] == Value::Bool(true)
            && !state.contains_key("armed_monitor"))
    {
        return Err("unaligned_checkpoint_layout");
    }

    let head = state["last_seq"]
        .as_i64()
        .ok_or("invalid_checkpoint_coordinate")?;
    let invalid_event_seq = |v: &Value| !v.as_i64().is_some_and(|seq| (1..=head).contains(&seq));
    if ["current_plan_seq", "turn_seq", "session_assigned_seq"]
        .into_iter()
        .filter_map(|key| state.get(key))
        .any(invalid_event_seq)
        || ["native_control_seq", "sidebar_observation_seq"]
            .into_iter()
            .any(|key| {
                !envelope[key]
                    .as_i64()
                    .is_some_and(|seq| (0..=head).contains(&seq))
            })
        || envelope["native_availability"]
            .get(0)
            .is_some_and(invalid_event_seq)
    {
        return Err("invalid_checkpoint_coordinate");
    }

    if !main {
        return Ok(if workflow {
            Layout::Workflow
        } else {
            Layout::AssignmentCompatible
        });
    }
    let operation_diagnostic_origin = envelope
        .remove("operation_diagnostic_origin")
        .filter(|v| !v.is_null());
    let Some(Value::Object(mut state)) = envelope.remove("state") else {
        return Err("invalid_checkpoint_layout");
    };
    let text = |state: &mut Map<String, Value>, key| match state.remove(key) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    Ok(Layout::Main(MainEvidence {
        last_seq: head,
        operation_diagnostic_origin,
        operation_error: state.remove("operation_error"),
        operation_diagnostic: text(&mut state, "operation_diagnostic"),
        startup_diagnostic: text(&mut state, "startup_diagnostic"),
        operation_output_uncertain: state["operation_output_uncertain"] == Value::Bool(true),
    }))
}

// serde_json::Value alone would silently coalesce repeated members. Visit
// every object, including objects inside arrays, before classifying. Map keys
// are already decoded here, so escaped-equivalent names also collide.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = Unique;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object members")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Unique, A::Error> {
                let mut map = Map::new();
                while let Some(key) = access.next_key::<String>()? {
                    if map.contains_key(&key) {
                        return Err(de::Error::custom("duplicate object member"));
                    }
                    let Unique(value) = access.next_value()?;
                    map.insert(key, value);
                }
                Ok(Unique(Value::Object(map)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Unique, A::Error> {
                let mut array = Vec::new();
                while let Some(Unique(value)) = access.next_element()? {
                    array.push(value);
                }
                Ok(Unique(Value::Array(array)))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Unique, E> {
                Ok(Unique(value.into()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
        }
        d.deserialize_any(UniqueVisitor)
    }
}

// These are serializer shapes, deliberately independent of runtime Rust
// types. Required fields can be nullable; optional fields here are omitted by
// skip_serializing_if and must not be null. Tuple and array forms are accepted
// only where the pinned serializers actually write them.
#[derive(Clone, Copy)]
struct Fields {
    required: &'static [(&'static str, Rule)],
    optional: &'static [(&'static str, Rule)],
}

macro_rules! fields {
    ($($required:ident: $r:expr),* $(,)?; $($optional:ident: $o:expr),* $(,)?) => {
        Fields {
            required: &[$((stringify!($required), $r)),*],
            optional: &[$((stringify!($optional), $o)),*],
        }
    };
}

macro_rules! object {
    ($($fields:tt)*) => { Object(fields! { $($fields)* }) };
}

#[derive(Clone, Copy)]
enum Rule {
    Text,
    Bool,
    True,
    U32,
    U64,
    PositiveU32,
    I32,
    I64,
    Number,
    Named,
    Timestamp,
    Uuid,
    Context,
    OneOf(&'static [&'static str]),
    Either(&'static [Rule]),
    Nullable(&'static Rule),
    Array(&'static Rule),
    NonEmptyArray(&'static Rule),
    Tuple(&'static [Rule]),
    Object(Fields),
    Tagged(&'static str, &'static [(&'static str, Fields)]),
    External(&'static [(&'static str, Rule)]),
}

use Rule::*;

impl Rule {
    fn matches(self, value: &Value) -> bool {
        match self {
            Text => value.is_string(),
            Bool => value.is_boolean(),
            True => value == &Value::Bool(true),
            U32 => value.as_u64().is_some_and(|n| u32::try_from(n).is_ok()),
            U64 => value.is_u64(),
            PositiveU32 => value
                .as_u64()
                .is_some_and(|n| n > 0 && u32::try_from(n).is_ok()),
            I32 => value.as_i64().is_some_and(|n| i32::try_from(n).is_ok()),
            I64 => value.is_i64(),
            Number => value.is_number(),
            Named => value.is_object(),
            Timestamp => value
                .as_str()
                .is_some_and(|s| crate::time::Timestamp::parse_rfc3339(s).is_ok()),
            Uuid => value
                .as_str()
                .is_some_and(|s| uuid::Uuid::try_parse(s).is_ok()),
            Context => value.as_array().is_some_and(|a| {
                a.len() == 32
                    && a.iter()
                        .all(|v| v.as_u64().is_some_and(|n| u8::try_from(n).is_ok()))
            }),
            OneOf(names) => value.as_str().is_some_and(|s| names.contains(&s)),
            Either(rules) => rules.iter().any(|rule| rule.matches(value)),
            Nullable(rule) => value.is_null() || rule.matches(value),
            Array(rule) | NonEmptyArray(rule) => value.as_array().is_some_and(|a| {
                (!matches!(self, NonEmptyArray(_)) || !a.is_empty())
                    && a.iter().all(|v| rule.matches(v))
            }),
            Tuple(rules) => value.as_array().is_some_and(|a| {
                a.len() == rules.len() && rules.iter().zip(a).all(|(rule, v)| rule.matches(v))
            }),
            Object(fields) => value
                .as_object()
                .is_some_and(|map| matches_fields(map, &[fields], None)),
            Tagged(tag, variants) => value.as_object().is_some_and(|map| {
                let Some(name) = map.get(tag).and_then(Value::as_str) else {
                    return false;
                };
                variants.iter().any(|(variant, fields)| {
                    *variant == name && matches_fields(map, &[*fields], Some(tag))
                })
            }),
            External(variants) => value.as_object().is_some_and(|map| {
                map.len() == 1
                    && variants
                        .iter()
                        .any(|(name, rule)| map.get(*name).is_some_and(|v| rule.matches(v)))
            }),
        }
    }
}

fn matches_fields(map: &Map<String, Value>, groups: &[Fields], tag: Option<&str>) -> bool {
    let mut matched = usize::from(tag.is_some());
    for Fields { required, optional } in groups {
        for (key, rule) in *required {
            if !map.get(*key).is_some_and(|v| rule.matches(v)) {
                return false;
            }
            matched += 1;
        }
        for (key, rule) in *optional {
            if let Some(value) = map.get(*key) {
                if !rule.matches(value) {
                    return false;
                }
                matched += 1;
            }
        }
    }
    matched == map.len()
}

// src/acp/state.rs at main 8b65bc1536 (same CheckpointRef as f3863894b),
// workflow ae6a151f, and assignment 4ba8ba3. Shared nested types below are
// pinned to their serialized ACP, daemon-client and execution wire forms.
const EMPTY: Fields = fields! { ; };
const ENVELOPE: Fields = fields! {
    state: STATE_OBJECT,
    sidebar_phase: OneOf(&["Idle", "Active", "Waiting", "Error", "PromptFailed", "PromptFailedDisconnected"]),
    armed_monitor_worked: Bool, operation_effects: OPERATION_EFFECTS,
    native_availability: Nullable(&Tuple(&[U64, NATIVE_SUBJECT])), native_control_seq: U64,
    sidebar_observation_origin: Nullable(&NATIVE_ORIGIN), sidebar_observation_seq: U64,
    resources: Array(&Nullable(&RESOURCE_WITNESS)), children: Array(&Nullable(&CHILD_PROVENANCE));
};
// The state object is validated with its layout-specific field groups instead
// of treating it as an arbitrary JSON subtree.
const STATE_OBJECT: Rule = Named;
const MAIN_ENVELOPE: Fields = fields! { operation_diagnostic_origin: Nullable(&NATIVE_ORIGIN); };
const WORKFLOW_ENVELOPE: Fields = fields! { run_owners: Array(&Nullable(&RUNNER_IDENTITY)); };
const MAIN_STATE: Fields = fields! {
    operation_output_uncertain: Bool;
    operation_diagnostic: Text, startup_diagnostic: Text,
};
const ASSIGNMENT_STATE: Fields = fields! { ; session_assigned_seq: U64 };
const OPEN_LIFECYCLE_STATE: Fields = fields! { ; lifecycle_runs: NonEmptyArray(&LIFECYCLE_RUN) };
const WORKFLOW_LIFECYCLE_STATE: Fields =
    fields! { ; lifecycle_runs: NonEmptyArray(&WORKFLOW_LIFECYCLE_RUN) };
const STATE: Fields = fields! {
    session_id: Text, agent: Text, model: Nullable(&Text), mode: OneOf(&["Default", "Plan", "AcceptEdits", "BypassPermissions"]),
    current_plan: Nullable(&PLAN), todos: Array(&TODO), in_flight_tool: Nullable(&TOOL_CALL),
    pending_approvals: Array(&APPROVAL), pending_elicitations: Array(&ELICITATION), recent_diffs: Array(&DIFF),
    thinking: Nullable(&object! { started_at: Timestamp; }), rate_limit: Nullable(&RATE_LIMIT), usage: Nullable(&USAGE),
    native_autonomous_active: Bool, available_commands: Array(&COMMAND), available_modes: Array(&MODE_INFO),
    current_mode_id: Nullable(&Text), last_agent_switch: Nullable(&AGENT_SWITCH),
    connection_unavailable: Nullable(&CONNECTION_UNAVAILABILITY), connection_ready: Bool,
    integration_lost: Nullable(&INTEGRATION_LOST), config_options: Array(&CONFIG_OPTION),
    background_agents: Array(&BACKGROUND_AGENT), turn_active: Bool, steering: Bool, cancelling: Bool,
    compacting: Bool, last_seq: U64, updated_at: Timestamp;
    current_plan_seq: U64, original_decision_nonces: NonEmptyArray(&Text), historical_usage: USAGE,
    auth_status: AUTH_STATUS, startup_error: STARTUP_ERROR, operation_error: OPERATION_ERROR,
    sign_in_required: True, config_option_switch_failed: CONFIG_OPTION_FAILURE, session_notices: NonEmptyArray(&NOTICE),
    subagents: NonEmptyArray(&SUBAGENT), background_tasks: NonEmptyArray(&BACKGROUND_TASK),
    workflow_runs: NonEmptyArray(&WORKFLOW_RUN), pending_wakeup: object! { at: Timestamp; reason: Text },
    armed_monitor: object! { ; description: Text }, turn_seq: U64,
    turn_identity: object! { generation: U64, ordinal: U64; }, compaction_tool_id: Text,
};

const PLAN: Rule = object! {
    plan_id: Text, version: U32,
    steps: Array(&object! { id: Text, title: Text, detail: Nullable(&Text), status: OneOf(&["Pending", "InProgress", "Done", "Cancelled"]); });
};
const TODO: Rule = object! { id: Text, text: Text, completed: Bool; };
const TOOL_CALL: Rule = object! {
    id: Text, name: Text, kind: Text, args_preview: Text, started_at: Timestamp;
    prompt: Text, parent_tool_call_id: Text, memory_recall: MEMORY_RECALL, tool_presentation: TOOL_PRESENTATION, diffs: NonEmptyArray(&DIFF),
};
const MEMORY_RECALL: Rule =
    object! { mode: Text; paths: NonEmptyArray(&Text), synthesized_text: Text };
const TOOL_PRESENTATION: Rule = object! {
    ; icon: Text, label: Text, primary: Text, chips: NonEmptyArray(&Text),
    role: OneOf(&["todo_list", "workflow"]), omit_args: NonEmptyArray(&Text), synthesized: True,
};
const DIFF: Rule = object! { path: Text, old_text: Nullable(&Text), new_text: Nullable(&Text), created_at: Timestamp; };
const APPROVAL: Rule = object! {
    nonce: Text, tool_call: TOOL_CALL, destructive: Bool, options: Array(&APPROVAL_OPTION), choice: Bool, requested_at: Timestamp,
    resolved: Nullable(&object! { decision: OneOf(&["Allow", "AllowAlways", "Deny", "Cancelled"]), message: Nullable(&Text), resolved_at: Timestamp; });
    plan: Text,
};
const APPROVAL_OPTION: Rule = object! {
    option_id: Text, name: Text, kind: OneOf(&["allow_once", "allow_always", "reject_once", "reject_always"]);
    preview: Text,
};
const ELICITATION: Rule = Tagged(
    "mode",
    &[
        (
            "form",
            fields! { nonce: Text, message: Text, title: Nullable(&Text), description: Nullable(&Text), tool_call_id: Nullable(&Text), requested_at: Timestamp,
            resolved: ELICITATION_RESOLVED, questions: Array(&ELICITATION_QUESTION); },
        ),
        (
            "url",
            fields! { nonce: Text, message: Text, title: Nullable(&Text), description: Nullable(&Text), tool_call_id: Nullable(&Text), requested_at: Timestamp,
            resolved: ELICITATION_RESOLVED, url: Text, elicitation_id: Text, questions: Tuple(&[]); },
        ),
    ],
);
const ELICITATION_RESOLVED: Rule = Nullable(
    &object! { outcome: OneOf(&["Accepted", "Declined", "Cancelled"]), resolved_at: Timestamp; },
);
const ELICITATION_QUESTION: Rule = object! {
    field_key: Text, title: Nullable(&Text), description: Nullable(&Text), required: Bool,
    kind: OneOf(&["free_text", "single_select", "multi_select", "number", "integer", "boolean"]),
    options: Array(&object! { value: Text, label: Text, description: Nullable(&Text); preview: Text }),
    min_items: Nullable(&U64), max_items: Nullable(&U64), min_length: Nullable(&U32), max_length: Nullable(&U32),
    pattern: Nullable(&Text), format: Nullable(&Text), minimum: Nullable(&Number), maximum: Nullable(&Number),
    default: Nullable(&Either(&[Bool, Number, Text, Array(&Text)])); other_for: Text,
};
const RATE_LIMIT: Rule = object! { status: Text, resets_at: Nullable(&Timestamp), kind: Text; };
const USAGE: Rule = object! { used: U64, size: U64, cost: Nullable(&object! { amount: Nullable(&Number), currency: Text; }); };
const COMMAND: Rule =
    object! { name: Text, description: Text, accepts_input: Bool; input_hint: Text };
const MODE_INFO: Rule = object! { id: Text, name: Text, description: Nullable(&Text); };
const AGENT_SWITCH: Rule = object! { from: Text, to: Text, reason: Text, switched_at: Timestamp; };
const AUTH_STATUS: Rule = object! {
    kind: OneOf(&["account", "api_key", "gateway", "external", "none", "unknown"]), label: Text;
    detail: Text, account: object! { ; email: Text, organization: Text, plan: Text },
};
const STARTUP_ERROR: Rule = Tagged(
    "kind",
    &[
        (
            "incompatible_agent_version",
            fields! { package_name: Text, installed: Text, required: Text, install_command: Text, auto_install: Bool; },
        ),
        (
            "missing_agent_info",
            fields! { expected_package: Text, install_command: Text, auto_install: Bool; required: Text },
        ),
        (
            "mismatched_agent_name",
            fields! { expected: Text, received: Text, install_command: Text, auto_install: Bool; },
        ),
        (
            "unparseable_agent_version",
            fields! { package_name: Text, raw_version: Text, required: Text, install_command: Text, auto_install: Bool; },
        ),
        (
            "unsupported_protocol_version",
            fields! { expected: Text, received: Text; install_command: Text },
        ),
        ("invalid_proxy_hello", fields! { reason: Text; }),
    ],
);
const CONNECTION_UNAVAILABILITY: Rule = object! {
    source: OneOf(&["sdk", "control", "native", "runner_record"]), phase: OneOf(&["initializing", "establishing", "established"]),
    cause: OneOf(&["incoming_ended", "read_failed", "write_failed", "protocol_ended", "dispatch_failed", "forward_pump_ended",
        "stdout_eof", "control_protocol_unknown", "control_protocol_incompatible", "ownership_unconfirmed"]);
};
const INTEGRATION_LOST: Rule = Tagged(
    "kind",
    &[
        ("contract_violation", fields! { detail: Text; }),
        ("hold_overflow", EMPTY),
        ("lease_overflow", EMPTY),
        ("proxy_exited", EMPTY),
    ],
);
const CONFIG_OPTION: Rule = object! {
    id: Text, name: Text, category: Text, current_value: Text,
    options: Array(&object! { value: Text, name: Text; description: Text }); description: Text,
};
const CONFIG_OPTION_FAILURE: Rule = object! { config_id: Text, value: Text, reason: Text; };
const NOTICE: Rule = object! { id: Text, severity: Text, title: Text; description: Text };
const WORKFLOW_REF: Rule = object! { run_id: Text, name: Text, phase: Text; };
const BACKGROUND_AGENT: Rule = object! {
    agent_id: Text, tool_call_id: Text, description: Text, prompt: Text, model: Text,
    status: OneOf(&["running", "stalled", "requires_action", "unknown", "completed", "stopped", "detached", "error"]),
    started_at: Timestamp, tool_count: U32, tools: Array(&BACKGROUND_AGENT_TOOL);
    resource_ref: Uuid, workflow: WORKFLOW_REF, ended_at: Timestamp, last_tool: Text, last_text: Text, result: Text, warning: Text,
};
const BACKGROUND_AGENT_TOOL: Rule = object! { name: Text; id: Text, title: Text, ok: Bool, started_at: Timestamp, ended_at: Timestamp };
const SUBAGENT: Rule = object! {
    session_id: Text, parent_session_id: Text, state: OneOf(&["running", "requires_action", "idle", "unknown"]), cancel_capable: Bool;
    parent_tool_call_id: Text, title: Text, description: Text, stop_reason: Text, error: Text, model: Text, background: True, runs: PositiveU32,
};
const TASK_STATUS: Rule = OneOf(&["running", "completed", "failed", "stopped", "killed"]);
const BACKGROUND_TASK: Rule = object! {
    task_id: Text, command: Text, status: TASK_STATUS;
    resource_ref: Uuid, exit_code: I32, started_at: Timestamp, ended_at: Timestamp, workflow: True,
};
const WORKFLOW_RUN: Rule = object! { task_id: Text, tool_call_id: Text, name: Text, finished: Bool; summary: Text, ended_at: Timestamp };
const PROGRESS: Rule = object! { ; label: Text, completed: U64, total: U64 };
const LIFECYCLE_RUN: Rule = object! { run_id: Text; progress: PROGRESS, started_at: Timestamp };
const WORKFLOW_LIFECYCLE_RUN: Rule = object! {
    run_id: Text; progress: PROGRESS, started_at: Timestamp, finished: True, inferred: True, status: TASK_STATUS,
};

const OPERATION_ERROR: Rule = object! {
    source: OneOf(&["terminal_text", "tmux_observation", "local_prompt_result", "runner_completion", "transcript_recovery"]),
    operation: OneOf(&["prompt", "context_reset", "terminal_observation"]),
    runtime: Either(&[OneOf(&["unknown", "pane_alive", "acp_transport_closed", "acp_transport_ready"]),
        External(&[("pane_exited", object! { exit_code: Nullable(&I32); })])]),
    observed_at_ms: I64;
    origin: OneOf(&["tmux_observation", "acp_transport"]), blocking_scope: OneOf(&["operation", "runtime"]),
    retryable: Bool, reported_code: I32, generation: External(&[("terminal_lifecycle", U64), ("acp_worker", U64)]),
};
const RUNNER_IDENTITY: Rule =
    object! { pid: U32, generation: U64, birth_fingerprint: Nullable(&FINGERPRINT); };
const FINGERPRINT: Rule = object! { boot: Context, process: Context; };
const NATIVE_ORIGIN: Rule = object! { context: Context, generation: U64, attempt_id: Uuid, producer: Uuid, owner: Nullable(&RUNNER_IDENTITY); };
const NATIVE_SUBJECT: Rule = object! {
    context: Context, owner: Nullable(&RUNNER_IDENTITY),
    kind: Either(&[OneOf(&["ChannelReady", "BindingObserved", "RuntimeObservation", "StartupDiagnostic", "PromptDiagnostic", "TurnEnded"]),
        External(&[("ChannelUnavailable", CONNECTION_UNAVAILABILITY), ("AdmissionRefusal", ADMISSION_REFUSAL)])]);
};
const ADMISSION_REFUSAL: Rule = object! {
    reason: OneOf(&["protocol_unknown", "protocol_incompatible", "ownership_unconfirmed"]), owner: Nullable(&RUNNER_IDENTITY),
    declared_protocol: Nullable(&U32), observed_protocol: Nullable(&U32), route_fingerprint: Nullable(&Context);
};
const CORRELATION: Rule = object! { operation_id: Uuid, request_nonce: Nullable(&Uuid); };
const OPERATION_EFFECTS: Rule = object! {
    active: Nullable(&CORRELATION), last_admission: Nullable(&CORRELATION),
    diagnostic: Nullable(&External(&[("Native", NATIVE_PROMPT_RESULT), ("Sdk", Nullable(&CORRELATION))])),
    autonomous: Nullable(&AUTONOMOUS_CONTROL);
};
const NATIVE_PROMPT_RESULT: Rule = object! {
    request_id: I64, origin: NATIVE_ORIGIN, correlation: CORRELATION, outcome: OneOf(&["succeeded", "failed"]), window_id: Uuid, uncertain: Bool;
};
const AUTONOMOUS_CONTROL: Rule = object! {
    origin: NATIVE_ORIGIN, run_id: Uuid, ordinal: U64,
    source: OneOf(&["irc", "background_delivery", "custom_message", "queued_message", "scheduled_continuation"]), active: Bool, parked: Bool;
};
const CHILD_PROVENANCE: Rule = object! { origin: NATIVE_ORIGIN, ancestry: Array(&Text); };
const RESOURCE_WITNESS: Rule = object! {
    allocation: Uuid, selector: RESOURCE_SELECTOR, origin: NATIVE_ORIGIN, profile: Text, session_id: Text, created_at: Timestamp, native_session_id: Text,
    postimage: object! { attempt_id: Uuid, context: Context, choice: NATIVE_BINDING_STATE; },
    admitted: object! { context: Context, generation: U64, profile_identity: Tuple(&[U64, U64]); };
};
const RESOURCE_SELECTOR: Rule = Tagged(
    "kind",
    &[
        (
            "agent",
            fields! { agent_id: Text, tool_call_id: Text, output_file: Text, source: RESOURCE_LOCATION; },
        ),
        (
            "task",
            fields! { task_id: Text, tool_call_id: Nullable(&Text), session_id: Text, claude_home: Text,
            workflow: Nullable(&object! { run_id: Text, transcript_dir: Text; }); },
        ),
        (
            "workflow_child",
            fields! { parent_allocation: Uuid, run_id: Text, task_id: Text, agent_id: Text, output_file: Text, source: RESOURCE_LOCATION; },
        ),
    ],
);
const RESOURCE_LOCATION: Rule = Tagged(
    "kind",
    &[
        ("host", EMPTY),
        ("container", fields! { runtime: Text, container: Text; }),
    ],
);
const NATIVE_BINDING_STATE: Rule = object! {
    choice: CONVERSATION_STATE, acp_session_id: Nullable(&Text), fork_pending: Nullable(&Text), import_pending: Nullable(&Bool),
    project_path: Text, agent_name: Nullable(&Text), agent_provider: Nullable(&Text),
    authority: Nullable(&object! { id: Uuid, phase: OneOf(&["pending", "blocked", "applied"]); }), sandboxed: Bool;
};
const CONVERSATION_STATE: Rule = object! {
    tool: Text, session_id: Nullable(&Text), binding: Nullable(&CONVERSATION_BINDING),
    intent: Tagged("kind", &[("Default", EMPTY), ("Cleared", EMPTY), ("Use", fields! { value: Text; }), ("Fork", fields! { value: object! { from: Text; }; })]),
    resume_binding: Nullable(&CONVERSATION_BINDING), active: Nullable(&ACTIVE_EXECUTION), pi_session_path: Nullable(&Text),
    minted_launch: Nullable(&object! { session_id: Text, launch_id: Text, confirmed: Bool; });
};
const CONVERSATION_BINDING: Rule = object! {
    session_id: Text, execution: Nullable(&EXECUTION_BINDING), provenance: OneOf(&["unknown", "preallocated", "observed", "asserted", "imported"]);
    transcript_path: Text,
};
const EXECUTION_BINDING: Rule = object! {
    agent: Text, stores: Array(&Text), cwd: Text, cwd_filesystem: Text, filesystem: Text;
    configuration: NonEmptyArray(&object! { filesystem: Text, path: Text; }), exported_default_store: Bool,
};
const ACTIVE_EXECUTION: Rule = object! {
    launch_id: Text, binding: EXECUTION_BINDING, capture: Nullable(&CAPTURE_CONTEXT), container: Nullable(&CONTAINER_SNAPSHOT),
    container_cwd: Nullable(&Text), capture_plugin: Nullable(&Text);
};
const CAPTURE_CONTEXT: Rule = External(&[
    ("Hooks", Text),
    ("Store", object! { root: Text, cwd: Text; }),
    (
        "Pi",
        object! { source: External(&[("HostHooks", Text), ("SandboxDir", Text)]), root: Text; },
    ),
    ("Omp", OMP_CAPTURE),
    ("PrimeStatus", PRIME_RUNTIME),
    (
        "Prime",
        object! { plan: object! { store: Text, session_dir: Text, container_session_dir: Text, container_cwd: Text; }, runtime: Nullable(&PRIME_RUNTIME); },
    ),
]);
const CONTAINER_KIND: Rule = OneOf(&["docker", "podman", "apple_container"]);
const OMP_CAPTURE: Rule = object! {
    layout: object! { sessions: Text, managed_sessions: Text, terminal_sessions: Text, kind: OneOf(&["managed", "custom"]); },
    launched_at_ms: U64, launch_id: Text, launch_marker: Text, routing_fingerprint: Text, container_runtime: Nullable(&CONTAINER_KIND);
};
const PRIME_RUNTIME: Rule = object! {
    directory: Text, program: Text, agent_dir: Text, container: Nullable(&object! { transport: RUNTIME_SNAPSHOT, id: Text, cwd: Text; }),
    proof_path: Nullable(&Text);
};
const CONTAINER_SNAPSHOT: Rule = object! {
    runtime: RUNTIME_SNAPSHOT, name: Text, id: Text, mounts: Array(&object! { host_path: Text, container_path: Text, read_only: Bool; }),
    shadow_mounts: Array(&Text);
};
const RUNTIME_SNAPSHOT: Rule = object! {
    kind: CONTAINER_KIND, program: Text, cwd: Text, endpoint: Text, local_mounts: Bool, routing: Array(&Tuple(&[Text, Nullable(&Text)]));
    global_arguments: NonEmptyArray(&Text),
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Source-derived fixture: the common CheckpointRef fields and exact
    // AcpState::default() keys at the three pins, with a session and head.
    // Each positive variant adds only the corresponding serializer's fields.
    const COMMON: &str = r#"{
        "state": {
            "session_id":"test-session", "agent":"claude", "model":null,
            "mode":"Default", "current_plan":null, "todos":[], "in_flight_tool":null,
            "pending_approvals":[], "pending_elicitations":[], "recent_diffs":[],
            "thinking":null, "rate_limit":null, "usage":null,
            "native_autonomous_active":false, "available_commands":[], "available_modes":[],
            "current_mode_id":null, "last_agent_switch":null,
            "connection_unavailable":null, "connection_ready":false, "integration_lost":null,
            "config_options":[], "background_agents":[], "turn_active":false, "steering":false,
            "cancelling":false, "compacting":false, "last_seq":9, "updated_at":"1970-01-01T00:00:00Z"
        },
        "sidebar_phase":"Idle", "armed_monitor_worked":false,
        "operation_effects":{ "active":null, "last_admission":null, "diagnostic":null, "autonomous":null },
        "native_availability":null, "native_control_seq":0,
        "sidebar_observation_origin":null, "sidebar_observation_seq":0,
        "resources":[], "children":[]
    }"#;

    fn assignment() -> Value {
        serde_json::from_str(COMMON).unwrap()
    }

    fn main() -> Value {
        let mut row = assignment();
        row["operation_diagnostic_origin"] = Value::Null;
        row["state"]["operation_output_uncertain"] = json!(false);
        row
    }

    fn workflow() -> Value {
        let mut row = assignment();
        // Workflow's serializer emits one owner entry per lifecycle row;
        // non-workflow serializers omit both of the completion fields below.
        row["state"]["lifecycle_runs"] = json!([{
            "run_id": "finished-workflow", "finished": true, "status": "completed",
            "progress": { "label": "done", "completed": 2, "total": 2 },
        }, {
            "run_id": "running-workflow", "started_at": "1970-01-01T00:00:00Z"
        }]);
        row["run_owners"] =
            json!([{ "pid": 417, "generation": 3, "birth_fingerprint": null }, null]);
        row
    }

    fn parse(row: &Value) -> Result<Layout, &'static str> {
        classify(&serde_json::to_vec(row).unwrap())
    }

    fn reason(row: &Value) -> &'static str {
        parse(row).err().expect("row must be quarantined")
    }

    fn remove(row: &mut Value, key: &str) {
        row.as_object_mut().unwrap().remove(key).unwrap();
    }

    #[test]
    fn recognizes_all_pins_and_preserves_null_origin_as_unattested() {
        let layout = parse(&main()).unwrap();
        assert_eq!(layout.name(), "main");
        let Layout::Main(evidence) = layout else {
            panic!("expected a main checkpoint");
        };
        assert!(evidence.operation_diagnostic_origin.is_none());
        assert!(evidence.operation_diagnostic.is_none());
        assert_eq!(parse(&workflow()).unwrap().name(), "workflow");

        let mut row = assignment();
        assert_eq!(parse(&row).unwrap().name(), "assignment_compatible");
        row["state"]["session_assigned_seq"] = json!(1);
        assert!(matches!(parse(&row), Ok(Layout::AssignmentCompatible)));

        let mut row = main();
        remove(&mut row, "operation_diagnostic_origin");
        assert_eq!(reason(&row), "invalid_checkpoint_layout");
    }

    #[test]
    fn extracts_main_diagnostics_without_reinterpreting_them() {
        let mut row = main();
        let context = [2_u8; 32];
        let origin = json!({
            "context": context, "generation": 3,
            "attempt_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "producer": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            "owner": { "pid": 417, "generation": 3, "birth_fingerprint": {
                "boot": context, "process": context
            } },
        });
        let error = json!({
            "source": "local_prompt_result", "operation": "prompt", "runtime": "acp_transport_ready",
            "observed_at_ms": 8621, "origin": "acp_transport", "blocking_scope": "operation",
            "generation": { "acp_worker": 3 }, "reported_code": -42, "retryable": false,
        });
        row["operation_diagnostic_origin"] = origin.clone();
        row["state"]["operation_error"] = error.clone();
        row["state"]["operation_diagnostic"] = json!("redacted prompt error");
        row["state"]["startup_diagnostic"] = json!("retained startup message");
        row["state"]["operation_output_uncertain"] = json!(true);
        row["native_availability"] = json!([8, {
            "context": context, "owner": null, "kind": "ChannelReady",
        }]);
        let Layout::Main(evidence) = parse(&row).unwrap() else {
            panic!("expected main evidence");
        };
        assert_eq!(evidence.operation_diagnostic_origin, Some(origin));
        assert_eq!(evidence.operation_error, Some(error));
        assert_eq!(
            evidence.operation_diagnostic.as_deref(),
            Some("redacted prompt error")
        );
        assert_eq!(
            evidence.startup_diagnostic.as_deref(),
            Some("retained startup message")
        );
        assert!(evidence.operation_output_uncertain);

        row["operation_diagnostic_origin"]["owner"]["birth_fingerprint"]["boot"][0] = json!(256);
        assert_eq!(reason(&row), "invalid_checkpoint_layout");
    }

    #[test]
    fn rejects_duplicates_before_inspecting_layout() {
        let row = serde_json::to_string(&workflow()).unwrap();
        for (unique, repeated) in [
            (
                r#""sidebar_phase":"Idle""#,
                r#""sidebar_phase":"Idle","sidebar_phase":"Idle""#,
            ),
            (r#""last_seq":9"#, r#""last_seq":8,"last_\u0073eq":9"#),
            (r#""completed":2"#, r#""completed":2,"\u0063ompleted":3"#),
            (r#""pid":417"#, r#""pid":417,"pid":417"#),
        ] {
            assert!(
                row.contains(unique),
                "the mutation must target an emitted field"
            );
            let duplicate = row.replace(unique, repeated);
            assert_eq!(
                classify(duplicate.as_bytes()).err(),
                Some("invalid_checkpoint_json")
            );
        }
        // Distinct spellings alone are fine; only repeated decoded keys fail.
        let escaped = row.replace(r#""last_seq""#, r#""last_\u0073eq""#);
        assert!(matches!(classify(escaped.as_bytes()), Ok(Layout::Workflow)));
    }

    #[test]
    fn rejects_mixed_layouts_unknown_fields_and_wrong_shapes() {
        let mut mixed = workflow();
        mixed["operation_diagnostic_origin"] = Value::Null;
        assert_eq!(reason(&mixed), "ambiguous_checkpoint_layout");

        let mut workflow_assignment = workflow();
        workflow_assignment["state"]["session_assigned_seq"] = json!(2);
        assert_eq!(reason(&workflow_assignment), "invalid_checkpoint_layout");

        let mut workflow_without_owners = workflow();
        remove(&mut workflow_without_owners, "run_owners");
        assert_eq!(
            reason(&workflow_without_owners),
            "invalid_checkpoint_layout"
        );

        let mut missing_required = main();
        remove(&mut missing_required["state"], "operation_output_uncertain");
        assert_eq!(reason(&missing_required), "invalid_checkpoint_layout");

        for (path, bad) in [
            ("/state/operation_output_uncertain", json!(1)),
            ("/state/connection_ready", json!(null)),
            ("/state/usage", json!([12, 24, null])),
            ("/state/pending_elicitations", json!([[]])),
            ("/state/updated_at", json!(0)),
            ("/operation_effects", json!([null, null, null, null])),
            (
                "/native_availability",
                json!([1, [null, null, "ChannelReady"]]),
            ),
        ] {
            let mut row = main();
            *row.pointer_mut(path).unwrap() = bad;
            assert_eq!(reason(&row), "invalid_checkpoint_layout", "{path}");
        }
        let mut row = main();
        row["operation_effects"]["future"] = Value::Null;
        assert_eq!(reason(&row), "invalid_checkpoint_layout");
        let mut row = main();
        row["state"]["operation_diagnostic"] = Value::Null;
        assert_eq!(reason(&row), "invalid_checkpoint_layout");
    }

    #[test]
    fn rejects_unaligned_witnesses_invalid_coordinates_and_non_json() {
        let mut row = workflow();
        row["run_owners"] = json!([null]);
        assert_eq!(reason(&row), "unaligned_checkpoint_layout");

        let mut row = main();
        row["resources"] = json!([null]);
        assert_eq!(reason(&row), "unaligned_checkpoint_layout");

        for bad in [json!(0), json!(10), json!(u64::MAX)] {
            let mut row = assignment();
            row["state"]["session_assigned_seq"] = bad;
            assert_eq!(reason(&row), "invalid_checkpoint_coordinate");
        }
        let mut row = main();
        row["sidebar_observation_seq"] = json!(10);
        assert_eq!(reason(&row), "invalid_checkpoint_coordinate");

        for row in [b"{\"state\":".as_slice(), b"\xff", b"{} true"] {
            assert_eq!(classify(row).err(), Some("invalid_checkpoint_json"));
        }
        assert_eq!(
            classify(b"[{},null]").err(),
            Some("invalid_checkpoint_layout")
        );
    }
}
