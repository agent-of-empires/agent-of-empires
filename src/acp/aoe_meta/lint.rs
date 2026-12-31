//! `aoe acp lint-stream`: conformance check of a recorded agent-to-client
//! NDJSON stream, one JSON-RPC frame per line.

use super::ordering::{Arrival, ArrivalOrder};
use super::{Envelope, EnvelopeError, LeaseVerb, Primitive, ProxyHello, RunState};
use crate::acp::acp_client::session_identity::{
    register_child, stamp_delivered, ChildRoute, Tombstones,
};
use agent_client_protocol::v1::schema::{
    Meta, SessionId, SessionNotification, SessionUpdate, SubagentUpdate,
};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::BufRead;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// 1-based NDJSON line, 0 for a whole-stream finding.
    pub line: usize,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LintOptions {
    /// Fail a stream with no proxy hello.
    pub require_hello: bool,
}

/// A frame in the order the runtime would deliver it.
struct Seen {
    line: usize,
    update_kind: String,
    completes_call: bool,
    /// `(sessionId, toolCallId)`: ids are unique within a session only.
    tool_call: Option<(String, String)>,
    subagent: Option<SessionNotification>,
    envelope: Option<Envelope>,
}

/// Replays the stream through the runtime's own ordering, so a repeated key,
/// an anchored frame and the hold bound behave exactly as they do live.
pub fn lint(reader: impl BufRead, opts: LintOptions) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut add = |line: usize, code: &'static str, message: String| {
        findings.push(Finding {
            line,
            code,
            message,
        })
    };
    let mut hello_line: Option<usize> = None;
    let mut handles: Option<BTreeSet<Primitive>> = None;
    // The whole update, so a reused key on a different tool call is caught.
    let mut keys: HashMap<String, serde_json::Value> = HashMap::new();
    let mut leases: HashSet<String> = HashSet::new();
    // Open background tasks and workflow runs, by primitive and id.
    let mut runs: HashSet<(&'static str, String)> = HashSet::new();
    let mut started: HashSet<(String, String)> = HashSet::new();
    // Subagent routes, kept by the runtime's own admission and eviction.
    let mut children: HashMap<SessionId, ChildRoute> = HashMap::new();
    let mut evicted = Tombstones::default();
    let mut idle_clock = 0;
    // Announcements delivered before the session opened, stamped when it does.
    let mut deferred: Vec<(SessionId, SubagentUpdate)> = Vec::new();
    let mut order: ArrivalOrder<Seen> = ArrivalOrder::default();
    // The runtime buffers what precedes the response that opens the session, then
    // admits only that session and the children announced before each frame. So
    // read ahead to that response. A result with no id that no update preceded
    // (`authenticate`) opens nothing.
    let mut rest = reader.lines();
    let mut ahead = Vec::new();
    let mut session = None;
    let mut updated = false;
    for line in rest.by_ref() {
        let failed = line.is_err();
        let frame = line
            .as_ref()
            .ok()
            .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
        ahead.push(line);
        if let Some(f) = frame {
            updated |= f["method"] == "session/update";
            let id = f.pointer("/result/sessionId").and_then(|v| v.as_str());
            if f.get("result").is_some()
                && f.pointer("/result/protocolVersion").is_none()
                && (id.is_some() || updated)
            {
                session = id.map(str::to_string);
                break;
            }
        }
        if failed {
            break;
        }
    }
    // Nothing is evicted while the runtime still buffers.
    let mut established = session.is_none();
    // Session carried by updates before the first result.
    let mut early_session: Option<String> = None;

    for (index, line) in ahead.into_iter().chain(rest).enumerate() {
        let n = index + 1;
        let line = match line {
            Ok(line) if line.trim().is_empty() => continue,
            Ok(line) => line,
            Err(e) => {
                add(n, "io", e.to_string());
                break;
            }
        };
        let frame: serde_json::Value = match serde_json::from_str(&line) {
            Ok(frame) => frame,
            Err(e) => {
                add(n, "invalid_json", e.to_string());
                continue;
            }
        };

        // A session/new result with a new id starts a fresh key space and
        // drops open leases and runs, as the runtime's reset commit does.
        if let Some(id) = frame.pointer("/result/sessionId").and_then(|v| v.as_str()) {
            let previous = session.as_deref().or(early_session.as_deref());
            if previous.is_some_and(|current| current != id) {
                keys.clear();
                leases.clear();
                runs.clear();
                started.clear();
                order.session_reset();
            }
            // A later session's children count only once announced after its
            // result: the stream does not show what the runtime buffered for it.
            if session.as_deref() != Some(id) {
                children.clear();
                evicted = Tombstones::default();
            }
            // The runtime stamps the idle ones after it registers all of them.
            for (parent, update) in deferred.drain(..) {
                stamp_delivered(&mut children, &mut idle_clock, &parent, &update);
            }
            established = true;
            session = Some(id.to_string());
        }

        if let Some(meta) = frame
            .pointer("/result/_meta")
            .and_then(|m| m.as_object())
            .filter(|m| m.get("aoe").is_some_and(|a| a.get("proxy").is_some()))
        {
            // Only the initialize result carries `protocolVersion`.
            if frame.pointer("/result/protocolVersion").is_none() {
                add(
                    n,
                    "hello_misplaced",
                    "proxy hello is only valid on the initialize response".into(),
                );
                continue;
            }
            match ProxyHello::from_meta(meta) {
                Ok(_) if hello_line.is_some() => {
                    add(n, "duplicate_hello", "second proxy hello".into())
                }
                Ok(hello) => {
                    hello_line = Some(n);
                    handles = hello.map(|h| h.handles);
                }
                Err(e) => add(n, "invalid_hello", e.to_string()),
            }
            continue;
        }

        let method = frame.get("method").and_then(|m| m.as_str());
        if method != Some("session/update") {
            for meta in request_metas(&frame) {
                if let Err(e) = Envelope::from_meta(meta) {
                    add(n, code_of(&e), e.to_string());
                }
            }
            continue;
        }
        if session.is_none() && early_session.is_none() {
            early_session = frame
                .pointer("/params/sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        let update = frame
            .pointer("/params/update")
            .unwrap_or(&serde_json::Value::Null);
        let update_kind = update
            .get("sessionUpdate")
            .and_then(|k| k.as_str())
            .unwrap_or_default()
            .to_string();
        // The runtime drops an update for another session before it reads the
        // envelope, but the frame still holds its adapter position.
        let frame_session = frame.pointer("/params/sessionId").and_then(|v| v.as_str());
        let foreign = frame_session.is_some_and(|id| {
            session.as_deref().is_some_and(|current| current != id)
                && !children.contains_key(&SessionId::new(id.to_string()))
        });
        let subagent = (update_kind == "subagent_update")
            .then(|| serde_json::from_value::<SessionNotification>(frame["params"].clone()).ok())
            .flatten();
        // An admitted session's announcement admits the child frames after it.
        if let (Some(announcement), false, Some(root)) = (&subagent, foreign, &session) {
            let root = SessionId::new(root.clone());
            register_child(
                &mut children,
                &mut evicted,
                Some(&root),
                announcement,
                None,
                established,
            );
        }
        if foreign && super::is_anchored(update) {
            continue;
        }
        let envelope = match super::from_update_value(update) {
            _ if foreign => None,
            Ok(envelope) => envelope,
            Err(e) => {
                add(n, code_of(&e), e.to_string());
                // An invalid tailer frame still takes no adapter frame number.
                if super::is_anchored(update) {
                    continue;
                }
                None
            }
        };
        if let Some(env) = &envelope {
            if let Some(unclaimed) = handles
                .as_ref()
                .and_then(|h| env.primitives().into_iter().find(|p| !h.contains(p)))
            {
                add(
                    n,
                    "unclaimed_primitive",
                    format!(
                        "_meta.aoe carries {}, which the hello does not handle",
                        unclaimed.as_str()
                    ),
                );
            }
            match keys.get(&env.key) {
                Some(first) if first != update => add(
                    n,
                    "key_conflict",
                    format!(
                        "idempotency key {:?} reused with a different update",
                        env.key
                    ),
                ),
                Some(_) => {}
                None => {
                    keys.insert(env.key.clone(), update.clone());
                }
            }
        }
        let arrival = Arrival {
            key: envelope.as_ref().map(|e| e.key.as_str()),
            after_adapter_sequence: envelope.as_ref().and_then(|e| e.after_adapter_sequence),
        };
        let seen = Seen {
            line: n,
            completes_call: matches!(update_kind.as_str(), "tool_call" | "tool_call_update")
                && update.get("status").and_then(|s| s.as_str()) == Some("completed"),
            update_kind,
            tool_call: update
                .get("toolCallId")
                .and_then(|id| id.as_str())
                .filter(|_| !foreign)
                .map(|id| {
                    (
                        frame_session.unwrap_or_default().to_string(),
                        id.to_string(),
                    )
                }),
            subagent: subagent.filter(|_| !foreign),
            envelope: envelope.clone(),
        };
        let delivered = match order.arrive(arrival, seen) {
            Ok(delivered) => delivered,
            Err(e) => {
                add(n, "hold_overflow", e.to_string());
                continue;
            }
        };
        for seen in delivered {
            // An ephemeral frame never reaches the reducer, so it starts nothing.
            let ephemeral = seen.envelope.as_ref().and_then(|e| e.ephemeral) == Some(true);
            if let Some(call) = &seen.tool_call {
                if seen.update_kind == "tool_call" && !ephemeral && !started.insert(call.clone()) {
                    add(
                        seen.line,
                        "tool_call_replayed",
                        format!("tool_call {:?} was already started", call.1),
                    );
                }
            }
            if let (Some(announcement), false) = (&seen.subagent, ephemeral) {
                if let SessionUpdate::SubagentUpdate(update) = &announcement.update {
                    let parent = &announcement.session_id;
                    if established {
                        stamp_delivered(&mut children, &mut idle_clock, parent, update);
                    } else {
                        deferred.push((parent.clone(), update.clone()));
                    }
                }
            }
            let Some(env) = seen.envelope else { continue };
            if seen.update_kind != "tool_call"
                && (env.parent_tool_call.is_some()
                    || env.memory_recall.is_some()
                    || env.plan_proposal.is_some()
                    || env.tool_presentation.is_some())
            {
                add(
                    seen.line,
                    "primitive_on_wrong_update",
                    "parent_tool_call, memory_recall, plan_proposal and tool_presentation are read on tool_call updates only"
                        .into(),
                );
            }
            if env.output_redacted == Some(true) && !seen.completes_call {
                add(
                    seen.line,
                    "primitive_on_wrong_update",
                    "output_redacted is read on a tool_call or tool_call_update with status completed only"
                        .into(),
                );
            }
            // A `background_task` `ended` naming its call ends a monitor.
            if let (Some(_), Some((_, call))) = (&env.monitor, seen.tool_call) {
                runs.insert(("background_task", call));
            }
            let tracked = [
                (
                    "background_task",
                    env.background_task.as_ref().map(|t| (&t.id, t.state)),
                ),
                (
                    "workflow_run",
                    env.workflow_run.as_ref().map(|r| (&r.id, r.state)),
                ),
            ];
            for (primitive, run) in tracked {
                let Some((id, state)) = run else { continue };
                match state {
                    RunState::Started => {
                        runs.insert((primitive, id.clone()));
                    }
                    RunState::Ended if !runs.remove(&(primitive, id.clone())) => add(
                        seen.line,
                        "lifecycle_unknown",
                        format!("{primitive} {id:?} ended but was never started"),
                    ),
                    RunState::Ended => {}
                }
            }
            if let Some(lease) = &env.lease {
                match lease.op {
                    LeaseVerb::Acquire => {
                        leases.insert(lease.id.clone());
                    }
                    LeaseVerb::Renew | LeaseVerb::Release if !leases.contains(&lease.id) => {
                        add(
                            seen.line,
                            "lease_unknown",
                            format!("lease {:?} was never acquired", lease.id),
                        );
                    }
                    LeaseVerb::Renew => {}
                    LeaseVerb::Release => {
                        leases.remove(&lease.id);
                    }
                }
            }
        }
    }

    for (anchor, seen) in order.drain_held() {
        add(
            seen.line,
            "sequence_beyond_stream",
            format!("after_adapter_sequence {anchor} is never reached by the stream"),
        );
    }
    if opts.require_hello && hello_line.is_none() {
        add(
            0,
            "hello_missing",
            "no _meta.aoe.proxy hello on an initialize response".into(),
        );
    }
    findings.sort_by_key(|f| f.line);
    findings
}

fn code_of(error: &EnvelopeError) -> &'static str {
    match error {
        EnvelopeError::UnsupportedVersion(_) => "unsupported_version",
        EnvelopeError::EmptyKey => "empty_key",
        EnvelopeError::BadLeaseTtl(_) => "bad_lease_ttl",
        EnvelopeError::BlankId(_) => "blank_id",
        EnvelopeError::BadLifecycleTtl(..) => "bad_lifecycle_ttl",
        EnvelopeError::OutcomeOnStart(_) => "outcome_on_start",
        EnvelopeError::DescriptionOnEnd(_) => "description_on_end",
        EnvelopeError::TaskDescriptionTooLong(_) => "task_description_too_long",
        EnvelopeError::BadProgress => "bad_progress",
        EnvelopeError::BadWakeupAt(_) => "bad_wakeup_at",
        EnvelopeError::BadResetsAt(_) => "bad_resets_at",
        EnvelopeError::WindowTooLong => "window_too_long",
        EnvelopeError::EphemeralLifecycle => "ephemeral_lifecycle",
        EnvelopeError::ToolPresentationTooLong(_) => "tool_presentation_too_long",
        EnvelopeError::Malformed(_) => "bad_envelope",
    }
}

/// The `_meta` objects the runtime reads on a client-bound request.
fn request_metas(frame: &serde_json::Value) -> Vec<&Meta> {
    fn items(list: Option<&serde_json::Value>) -> impl Iterator<Item = &serde_json::Value> {
        list.and_then(|l| l.as_array()).into_iter().flatten()
    }
    let params = &frame["params"];
    let mut holders = vec![params];
    match frame["method"].as_str() {
        Some("session/request_permission") => holders.extend(items(params.get("options"))),
        Some("elicitation/create") => {
            let properties = params.pointer("/requestedSchema/properties");
            for (_, property) in properties.and_then(|p| p.as_object()).into_iter().flatten() {
                holders.extend(items(property.get("oneOf")));
                holders.extend(items(property.pointer("/items/anyOf")));
            }
        }
        _ => return Vec::new(),
    }
    holders
        .into_iter()
        .filter_map(|h| h.get("_meta")?.as_object())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::session_identity::MAX_CHILDREN;
    use serde_json::json;

    #[test]
    fn a_monitor_on_a_call_is_the_start_its_end_names() {
        let update = |call: &str, aoe: serde_json::Value| {
            json!({"method": "session/update", "params": {"sessionId": "s", "update": {
                "sessionUpdate": "tool_call", "toolCallId": call, "title": "T", "_meta": {"aoe": aoe}
            }}})
            .to_string()
        };
        let ended = |key: &str, id: &str| json!({"v": 4, "key": key, "background_task": {"id": id, "state": "ended"}});
        let stream = [
            update("call-a", json!({"v": 4, "key": "k1", "monitor": {}})),
            update("stop-1", ended("k2", "call-a")),
            update("stop-2", ended("k3", "call-b")),
            // Armed and ended at once, in that order: the second end has nothing left to name.
            update(
                "call-c",
                json!({"v": 4, "key": "k4", "monitor": {},
                       "background_task": {"id": "call-c", "state": "ended"}}),
            ),
            update("stop-3", ended("k5", "call-c")),
        ]
        .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| (f.line, f.code))
            .collect();
        assert_eq!(found, [(3, "lifecycle_unknown"), (5, "lifecycle_unknown")]);
    }

    #[test]
    fn output_redacted_belongs_on_the_completing_frame() {
        let stream = ["in_progress", "completed"]
            .map(|status| {
                json!({"method": "session/update", "params": {"sessionId": "s", "update": {
                    "sessionUpdate": "tool_call_update", "toolCallId": "t", "status": status,
                    "_meta": {"aoe": {"v": 5, "key": status, "output_redacted": true}}
                }}})
                .to_string()
            })
            .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| (f.line, f.code))
            .collect();
        assert_eq!(found, [(1, "primitive_on_wrong_update")]);
    }

    #[test]
    fn a_second_tool_call_for_a_started_id_is_a_replay() {
        let update = |session: &str, id: &str, aoe: Option<serde_json::Value>| {
            let mut frame = json!({"method": "session/update", "params": {"sessionId": session,
                "update": {"sessionUpdate": "tool_call", "toolCallId": id, "title": "T"}}});
            if let Some(aoe) = aoe {
                frame["params"]["update"]["_meta"] = json!({"aoe": aoe});
            }
            frame.to_string()
        };
        let announce = |parent: &str, child: &str| {
            json!({"method": "session/update", "params": {"sessionId": parent,
                "update": {"sessionUpdate": "subagent_update", "sessionId": child}}})
            .to_string()
        };
        let new_session = |id: &str| json!({"result": {"sessionId": id}}).to_string();
        let keyed = Some(json!({"v": 4, "key": "k1"}));
        let stream = [
            new_session("s"),
            update("s", "a", None),
            // The annotated copy of a plain adapter frame.
            update("s", "a", Some(json!({"v": 4, "key": "k0"}))),
            update("s", "b", keyed.clone()),
            update("s", "b", keyed),
            update(
                "s",
                "b",
                Some(json!({"v": 4, "key": "k2", "ephemeral": true})),
            ),
            update("other", "b", None),
            announce("s", "child"),
            announce("child", "grandchild"),
            update("child", "c", None),
            update("child", "c", None),
            update("grandchild", "c", None),
            update("grandchild", "c", None),
            // Announced by no admitted session, so still foreign.
            announce("other", "stray"),
            update("stray", "a", None),
            new_session("t"),
            update("t", "a", None),
            // A new session drops the old one's children.
            update("child", "a", None),
            // Announced before its own session's result: not told apart from a
            // frame the runtime discarded, so it admits nothing.
            announce("u", "early"),
            new_session("u"),
            update("early", "z", None),
            update("early", "z", None),
        ]
        .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| (f.line, f.code))
            .collect();
        assert_eq!(found, [3, 11, 13].map(|line| (line, "tool_call_replayed")));

        // Before the first result: ids are per session, and only the selected one counts.
        let stream = [
            // An `authenticate` response opens no session.
            json!({"result": {}}).to_string(),
            update("other", "a", None),
            update("other", "a", None),
            update("s", "a", None),
            update("s", "a", None),
            new_session("s"),
        ]
        .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| f.line)
            .collect();
        assert_eq!(found, [5]);

        // Starts the runtime buffers and keeps count; ones it drops do not.
        let stream = [
            update("other", "x", None),
            update("s", "a", None),
            update("child", "a", None),
            announce("s", "child"),
            new_session("s"),
            update("s", "a", None),
            update("child", "a", None),
        ]
        .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| f.line)
            .collect();
        assert_eq!(found, [6]);
    }

    #[test]
    fn a_session_opened_again_has_none_of_its_old_children() {
        let result = |id: &str| json!({"result": {"sessionId": id}}).to_string();
        let frame = |session: &str, update: serde_json::Value| {
            json!({"method": "session/update",
                "params": {"sessionId": session, "update": update}})
            .to_string()
        };
        let call = frame(
            "child",
            json!({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "T"}),
        );
        let stream = [
            result("s"),
            frame(
                "s",
                json!({"sessionUpdate": "subagent_update", "sessionId": "child"}),
            ),
            result("t"),
            result("s"),
            call.clone(),
            call,
        ]
        .join("\n");
        assert_eq!(lint(stream.as_bytes(), LintOptions::default()), []);
    }

    #[test]
    fn child_sessions_past_the_route_cap_are_not_checked() {
        let frame = |session: &str, update: serde_json::Value| {
            json!({"method": "session/update",
                "params": {"sessionId": session, "update": update}})
            .to_string()
        };
        let announce = |child: &str| {
            frame(
                "s",
                json!({"sessionUpdate": "subagent_update", "sessionId": child}),
            )
        };
        let twice = |child: &str| {
            let call = frame(
                child,
                json!({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "T"}),
            );
            [call.clone(), call]
        };
        let mut stream = vec![json!({"result": {"sessionId": "s"}}).to_string()];
        stream.extend((0..MAX_CHILDREN).map(|i| announce(&format!("c{i}"))));
        // Every route is busy, so this one is refused.
        stream.push(announce("over"));
        stream.extend(twice("over"));
        // An idle child makes room for the next one and loses its own route.
        stream.push(frame(
            "s",
            json!({"sessionUpdate": "subagent_update", "sessionId": "c0",
                   "state": {"state": "idle"}}),
        ));
        stream.push(announce("late"));
        stream.extend(twice("late"));
        let flagged = stream.len();
        stream.extend(twice("c0"));
        let found: Vec<_> = lint(stream.join("\n").as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| f.line)
            .collect();
        assert_eq!(found, [flagged]);
    }

    #[test]
    fn a_bad_envelope_is_found_where_a_request_is_read() {
        let bad = json!({"aoe": 1});
        let good = json!({"aoe": {"v": 4, "key": "k",
            "option_preview": {"option_id": "no", "markdown": "why"}}});
        let permission = |params: serde_json::Value| {
            json!({"method": "session/request_permission", "params": params}).to_string()
        };
        let elicitation = |params: serde_json::Value| {
            json!({"method": "elicitation/create", "params": params}).to_string()
        };
        let field = |property: serde_json::Value| {
            elicitation(json!({"requestedSchema": {"properties": {"q": property}}}))
        };
        let stream = [
            permission(json!({"_meta": bad})),
            permission(json!({"options": [{"_meta": bad}]})),
            elicitation(json!({"_meta": bad})),
            field(json!({"oneOf": [{"_meta": bad}]})),
            field(json!({"items": {"anyOf": [{"_meta": bad}]}})),
            permission(json!({"_meta": good, "options": [{"_meta": good}]})),
            permission(json!({"toolCall": {"_meta": bad, "rawInput": {"_meta": bad}}})),
        ]
        .join("\n");
        let found: Vec<_> = lint(stream.as_bytes(), LintOptions::default())
            .into_iter()
            .map(|f| (f.line, f.code))
            .collect();
        assert_eq!(found, [1, 2, 3, 4, 5].map(|line| (line, "bad_envelope")));
    }
}
