//! `aoe acp lint-stream`: conformance check of a recorded agent-to-client
//! NDJSON stream, one JSON-RPC frame per line.

use super::ordering::{Arrival, ArrivalOrder};
use super::{Envelope, EnvelopeError, LeaseVerb, Primitive, ProxyHello, RunState};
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
    tool_call_id: Option<String>,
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
    let mut order: ArrivalOrder<Seen> = ArrivalOrder::default();
    let mut session: Option<String> = None;
    // Session carried by updates before the first result.
    let mut early_session: Option<String> = None;

    for (index, line) in reader.lines().enumerate() {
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
                order.session_reset();
            }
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

        if frame.get("method").and_then(|m| m.as_str()) != Some("session/update") {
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
        let foreign = frame
            .pointer("/params/sessionId")
            .and_then(|v| v.as_str())
            .is_some_and(|id| session.as_deref().is_some_and(|current| current != id));
        if foreign && super::is_anchored(update) {
            continue;
        }
        let envelope = match super::from_update_value(update) {
            _ if foreign => None,
            Ok(envelope) => envelope,
            Err(e) => {
                let code = match e {
                    EnvelopeError::UnsupportedVersion(_) => "unsupported_version",
                    EnvelopeError::EmptyKey => "empty_key",
                    EnvelopeError::BadLeaseTtl(_) => "bad_lease_ttl",
                    EnvelopeError::BlankId(_) => "blank_id",
                    EnvelopeError::BadLifecycleTtl(..) => "bad_lifecycle_ttl",
                    EnvelopeError::OutcomeOnStart(_) => "outcome_on_start",
                    EnvelopeError::BadProgress => "bad_progress",
                    EnvelopeError::BadWakeupAt(_) => "bad_wakeup_at",
                    EnvelopeError::BadResetsAt(_) => "bad_resets_at",
                    EnvelopeError::WindowTooLong => "window_too_long",
                    EnvelopeError::EphemeralLifecycle => "ephemeral_lifecycle",
                    EnvelopeError::ToolPresentationTooLong(_) => "tool_presentation_too_long",
                    EnvelopeError::Malformed(_) => "bad_envelope",
                };
                add(n, code, e.to_string());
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
            update_kind,
            tool_call_id: update
                .get("toolCallId")
                .and_then(|id| id.as_str())
                .map(str::to_string),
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
            let Some(env) = seen.envelope else { continue };
            if seen.update_kind != "tool_call"
                && (env.parent_tool_call.is_some()
                    || env.memory_recall.is_some()
                    || env.plan_proposal.is_some()
                    || env.tool_presentation.is_some()
                    || env.output_redacted.is_some())
            {
                add(
                    seen.line,
                    "primitive_on_wrong_update",
                    "parent_tool_call, memory_recall, plan_proposal, tool_presentation and output_redacted are read on tool_call updates only"
                        .into(),
                );
            }
            // A `background_task` `ended` naming its call ends a monitor.
            if let (Some(_), Some(call)) = (&env.monitor, seen.tool_call_id) {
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
