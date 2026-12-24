//! Events synthesized from a tool call's raw input: wakeups, monitors, and
//! background agent launches.

use crate::acp::state::{Event, WorkflowLaunch};
use tracing::{debug, warn};

/// Claude cuts a longer `ScheduleWakeup` delay to this.
const WAKEUP_MAX_DELAY_SECS: f64 = 60.0 * 60.0;

/// Reads `delaySeconds` (a number, or a numeric string) into an absolute wake
/// time. A missing, non-finite, or negative delay skips the event rather than
/// publishing a wakeup at epoch zero (#1091).
pub(super) fn wakeup_event_from_raw(raw_input: &serde_json::Value) -> Option<Event> {
    let Some(delay_value) = raw_input.get("delaySeconds") else {
        debug!(
            target: "acp.protocol.wakeup",
            "ScheduleWakeup raw_input missing `delaySeconds`; not emitting WakeupScheduled"
        );
        return None;
    };
    let Some(delay_secs) = delay_value
        .as_f64()
        .or_else(|| delay_value.as_str().and_then(|s| s.parse().ok()))
    else {
        debug!(
            target: "acp.protocol.wakeup",
            value = %delay_value,
            "ScheduleWakeup `delaySeconds` not numeric; not emitting WakeupScheduled"
        );
        return None;
    };
    if !delay_secs.is_finite() || delay_secs < 0.0 {
        warn!(
            target: "acp.protocol.wakeup",
            delay_secs,
            "ScheduleWakeup `delaySeconds` non-finite or negative; refusing to emit"
        );
        return None;
    }
    let delay_ms = (delay_secs.min(WAKEUP_MAX_DELAY_SECS) * 1000.0) as i64;
    let at = crate::time::Timestamp::now() + crate::time::Duration::milliseconds(delay_ms);
    let reason = raw_input
        .get("reason")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Some(Event::WakeupScheduled {
        at,
        reason,
        tool_call_id: None,
    })
}

/// What Claude gives a `Monitor` that names no `timeout_ms`.
const MONITOR_DEFAULT_TIMEOUT_MS: u64 = 5 * 60 * 1000;
/// The longest `timeout_ms` the tool accepts.
const MONITOR_MAX_TIMEOUT_MS: u64 = 60 * 60 * 1000;

/// `None` for a frame carrying neither `description` nor `command`:
/// claude-agent-acp sends the initial `tool_call` with empty args, and that
/// must not arm the badge.
pub(super) fn monitor_event_from_raw(raw_input: &serde_json::Value) -> Option<Event> {
    let description = raw_input
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let has_command = raw_input.get("command").and_then(|v| v.as_str()).is_some();
    if description.is_none() && !has_command {
        return None;
    }
    let persistent = raw_input.get("persistent").and_then(|v| v.as_bool()) == Some(true);
    let timeout_ms = (!persistent).then(|| {
        raw_input
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(MONITOR_DEFAULT_TIMEOUT_MS)
            .min(MONITOR_MAX_TIMEOUT_MS)
    });
    Some(Event::MonitorArmed {
        description,
        timeout_ms,
        tool_call_id: None,
    })
}

/// Borrowed launch shape only. SDK mapping retains its existing fallback and
/// profile gates; recognizing a shape grants no permission or prompt causality.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BackgroundResourceCue<'a> {
    Agent {
        agent_id: &'a str,
        tool_call_id: &'a str,
        description: &'a str,
        prompt: &'a str,
        model: &'a str,
        output_file: &'a str,
    },
    Bash {
        task_id: &'a str,
        tool_call_id: Option<&'a str>,
    },
    Monitor {
        task_id: &'a str,
        tool_call_id: &'a str,
        timeout_ms: Option<u64>,
    },
    Workflow {
        task_id: &'a str,
        tool_call_id: &'a str,
        run_id: &'a str,
        name: &'a str,
        summary: Option<&'a str>,
        transcript_dir: &'a str,
    },
}

/// One pure extractor shared by native framing and typed SDK mapping.
/// Native framing only tests its borrowed result; it allocates no events,
/// strings, timestamps, or JSON copies.
pub(crate) fn background_resource_from_parts<'a>(
    tool_call_id: Option<&'a str>,
    claude_code: Option<&'a serde_json::Value>,
) -> Option<BackgroundResourceCue<'a>> {
    let cc = claude_code?;
    let response = cc.get("toolResponse")?;
    let field = |key: &str| response.get(key).and_then(serde_json::Value::as_str);
    let nonempty = |key: &str| field(key).filter(|value| !value.is_empty());
    match cc.get("toolName").and_then(serde_json::Value::as_str)? {
        "Agent" if field("status") == Some("async_launched") => {
            Some(BackgroundResourceCue::Agent {
                agent_id: field("agentId")?,
                tool_call_id: tool_call_id.unwrap_or_default(),
                description: field("description").unwrap_or_default(),
                prompt: field("prompt").unwrap_or_default(),
                model: field("resolvedModel").unwrap_or_default(),
                output_file: field("outputFile").unwrap_or_default(),
            })
        }
        "Bash" => Some(BackgroundResourceCue::Bash {
            task_id: field("backgroundTaskId")?,
            tool_call_id,
        }),
        "Monitor" => {
            // Claude Code may put a timeout on a call that asked for persistent operation.
            let timed = response
                .get("persistent")
                .and_then(serde_json::Value::as_bool)
                == Some(false);
            let timeout_ms = response
                .get("timeoutMs")
                .and_then(serde_json::Value::as_u64)
                .filter(|ms| timed && *ms > 0);
            Some(BackgroundResourceCue::Monitor {
                task_id: nonempty("taskId")?,
                tool_call_id: tool_call_id.filter(|id| !id.is_empty())?,
                timeout_ms,
            })
        }
        "Workflow" if nonempty("status") == Some("async_launched") => {
            Some(BackgroundResourceCue::Workflow {
                task_id: nonempty("taskId")?,
                tool_call_id: tool_call_id?,
                run_id: nonempty("runId")?,
                name: nonempty("workflowName").unwrap_or("Workflow"),
                summary: nonempty("summary"),
                transcript_dir: nonempty("transcriptDir").unwrap_or_default(),
            })
        }
        _ => None,
    }
}

pub(crate) fn background_resource_from_value(
    value: &serde_json::Value,
) -> Option<BackgroundResourceCue<'_>> {
    background_resource_from_parts(
        value.get("toolCallId").and_then(serde_json::Value::as_str),
        value.get("_meta").and_then(|meta| meta.get("claudeCode")),
    )
}

impl BackgroundResourceCue<'_> {
    pub(super) fn into_agent_event(self) -> Option<Event> {
        let Self::Agent {
            agent_id,
            tool_call_id,
            description,
            prompt,
            model,
            output_file,
        } = self
        else {
            return None;
        };
        Some(Event::BackgroundAgentLaunched {
            agent_id: agent_id.into(),
            tool_call_id: tool_call_id.into(),
            description: description.into(),
            prompt: prompt.into(),
            model: model.into(),
            output_file: output_file.into(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        })
    }

    pub(super) fn into_monitor_event(self) -> Option<Event> {
        matches!(self, Self::Bash { .. }).then_some(Event::MonitorArmed {
            description: None,
            timeout_ms: Some(0),
            tool_call_id: None,
        })
    }

    pub(super) fn into_task_event(self) -> Option<Event> {
        let (task_id, tool_call_id, description, workflow) = match self {
            Self::Bash {
                task_id,
                tool_call_id,
            } => (
                task_id.into(),
                tool_call_id.map(str::to_string),
                Some(String::new()),
                None,
            ),
            Self::Workflow {
                task_id,
                tool_call_id,
                run_id,
                name,
                summary,
                transcript_dir,
            } => (
                task_id.into(),
                Some(tool_call_id.into()),
                Some(name.into()),
                Some(WorkflowLaunch {
                    run_id: run_id.into(),
                    name: name.into(),
                    summary: summary.map(str::to_string),
                    transcript_dir: transcript_dir.into(),
                }),
            ),
            Self::Agent { .. } | Self::Monitor { .. } => return None,
        };
        Some(Event::BackgroundTaskStarted {
            task_id,
            tool_call_id,
            description,
            workflow,
            started_at: Some(crate::time::Timestamp::now()),
        })
    }
}

/// A successful `TaskStop`. Claude writes no `<task-notification>` for a task
/// it killed, so the tool result is the only end signal.
pub(super) fn background_task_stopped_from_value(v: &serde_json::Value) -> Option<Event> {
    let cc = v.get("_meta")?.get("claudeCode")?;
    if cc.get("toolName").and_then(|t| t.as_str()) != Some("TaskStop") {
        return None;
    }
    let tr = cc.get("toolResponse")?;
    if !tr
        .get("message")?
        .as_str()?
        .starts_with("Successfully stopped task")
    {
        return None;
    }
    Some(Event::BackgroundTaskFinished {
        task_id: tr.get("task_id")?.as_str()?.to_string(),
        status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
        exit_code: None,
        ended_at: Some(crate::time::Timestamp::now()),
    })
}

/// The task a `Monitor` call started, which is what a later `TaskStop` names.
pub(super) fn monitor_task_started_from_value(v: &serde_json::Value) -> Option<Event> {
    let BackgroundResourceCue::Monitor {
        task_id,
        tool_call_id,
        timeout_ms,
    } = background_resource_from_value(v)?
    else {
        return None;
    };
    Some(Event::MonitorTaskStarted {
        tool_call_id: tool_call_id.into(),
        task_id: task_id.into(),
        timeout_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_persistent_monitor_has_no_limit() {
        let null = serde_json::json!(null);
        for (timeout, persistent, want) in [
            (serde_json::json!(1_800_000), false, Some(1_800_000)),
            (null.clone(), false, Some(MONITOR_DEFAULT_TIMEOUT_MS)),
            (
                serde_json::json!(86_400_000),
                false,
                Some(MONITOR_MAX_TIMEOUT_MS),
            ),
            (null, true, None),
            (serde_json::json!(300_000), true, None),
        ] {
            let raw = serde_json::json!({
                "command": "tail -f x", "timeout_ms": timeout, "persistent": persistent,
            });
            assert!(
                matches!(
                    monitor_event_from_raw(&raw),
                    Some(Event::MonitorArmed { timeout_ms, .. }) if timeout_ms == want
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_monitor_reports_the_timeout_claude_gave_it() {
        use serde_json::json;
        for (response, want) in [
            (
                json!({"persistent": false, "timeoutMs": 1_800_000}),
                Some(1_800_000),
            ),
            (json!({"persistent": true, "timeoutMs": 1_800_000}), None),
            (json!({"persistent": false}), None),
            (json!({"persistent": false, "timeoutMs": "1800000"}), None),
            (json!({"persistent": false, "timeoutMs": 0}), None),
            (json!({"timeoutMs": 1_800_000}), None),
            (json!({"persistent": "false", "timeoutMs": 1_800_000}), None),
        ] {
            let mut response = response;
            response["taskId"] = json!("t");
            let update = json!({"toolCallId": "c",
                "_meta": {"claudeCode": {"toolName": "Monitor", "toolResponse": response}}});
            let mut expected = json!({"MonitorTaskStarted": {"tool_call_id": "c", "task_id": "t"}});
            if let Some(ms) = want {
                expected["MonitorTaskStarted"]["timeout_ms"] = json!(ms);
            }
            let event = monitor_task_started_from_value(&update);
            assert_eq!(serde_json::to_value(event).unwrap(), expected, "{update}");
        }
    }

    #[test]
    fn background_command_launch_arms_badge() {
        let launched = |tool: &str, response: serde_json::Value| serde_json::json!({"_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}}});
        let bg = serde_json::json!({"stdout": "", "backgroundTaskId": "byiee4aex"});
        assert!(matches!(
            background_resource_from_value(&launched("Bash", bg.clone()))
                .and_then(BackgroundResourceCue::into_monitor_event),
            Some(Event::MonitorArmed {
                description: None,
                timeout_ms: Some(0),
                tool_call_id: None
            })
        ));
        assert!(background_resource_from_value(&launched("Read", bg))
            .and_then(BackgroundResourceCue::into_monitor_event)
            .is_none());
        assert!(background_resource_from_value(&launched(
            "Bash",
            serde_json::json!({"stdout": "ok"})
        ))
        .and_then(BackgroundResourceCue::into_monitor_event)
        .is_none());
    }

    #[test]
    fn background_command_launch_starts_a_task() {
        let update = |tool: &str, response: serde_json::Value| {
            serde_json::json!({
                "toolCallId": "toolu_1",
                "_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}},
            })
        };
        let bg = serde_json::json!({"stdout": "", "backgroundTaskId": "byiee4aex"});
        match background_resource_from_value(&update("Bash", bg.clone()))
            .and_then(BackgroundResourceCue::into_task_event)
        {
            Some(Event::BackgroundTaskStarted {
                task_id,
                tool_call_id,
                ..
            }) => {
                assert_eq!(task_id, "byiee4aex");
                assert_eq!(tool_call_id.as_deref(), Some("toolu_1"));
            }
            other => panic!("expected BackgroundTaskStarted, got {other:?}"),
        }
        assert!(background_resource_from_value(&update("Read", bg))
            .and_then(BackgroundResourceCue::into_task_event)
            .is_none());
        assert!(background_resource_from_value(&update(
            "Bash",
            serde_json::json!({"stdout": "ok"})
        ))
        .and_then(BackgroundResourceCue::into_task_event)
        .is_none());
    }

    #[test]
    fn task_stop_ends_the_task() {
        let update = |tool: &str, response: serde_json::Value| serde_json::json!({"_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}}});
        let stopped = serde_json::json!({
            "message": "Successfully stopped task: b21uzuute (cargo check)",
            "task_id": "b21uzuute",
        });
        match background_task_stopped_from_value(&update("TaskStop", stopped.clone())) {
            Some(Event::BackgroundTaskFinished {
                task_id,
                status,
                ended_at,
                ..
            }) => {
                assert_eq!(task_id, "b21uzuute");
                assert_eq!(
                    status,
                    Some(crate::acp::state::BackgroundTaskStatus::Stopped)
                );
                assert!(ended_at.is_some());
            }
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
        for (label, tool, response) in [
            ("other tool", "Bash", stopped.clone()),
            (
                "not stopped",
                "TaskStop",
                serde_json::json!({"message": "No task found", "task_id": "b21uzuute"}),
            ),
            (
                "no task id",
                "TaskStop",
                serde_json::json!({"message": "Successfully stopped task: x"}),
            ),
        ] {
            assert!(
                background_task_stopped_from_value(&update(tool, response)).is_none(),
                "{label}"
            );
        }
    }

    #[test]
    fn workflow_launch_starts_a_task() {
        // Trimmed from a real claude-agent-acp 0.96 launch result.
        let launched = serde_json::json!({
            "status": "async_launched",
            "taskId": "wfgxmundi",
            "taskType": "local_workflow",
            "workflowName": "acp-0991-issue-drafts",
            "runId": "wf_c10b3836-59f",
            "summary": "Draft and verify 5 issues",
            "transcriptDir": "/home/u/.claude/projects/p/s/subagents/workflows/wf_c10b3836-59f",
        });
        let update = |tool_call_id: Option<&str>, response: serde_json::Value| {
            serde_json::json!({
                "toolCallId": tool_call_id,
                "_meta": {"claudeCode": {"toolName": "Workflow", "toolResponse": response}},
            })
        };
        match background_resource_from_value(&update(Some("toolu_1"), launched.clone()))
            .and_then(BackgroundResourceCue::into_task_event)
        {
            Some(Event::BackgroundTaskStarted {
                task_id,
                tool_call_id,
                description,
                workflow,
                ..
            }) => {
                assert_eq!(task_id, "wfgxmundi");
                assert_eq!(tool_call_id.as_deref(), Some("toolu_1"));
                assert_eq!(description.as_deref(), Some("acp-0991-issue-drafts"));
                assert_eq!(
                    workflow,
                    Some(WorkflowLaunch {
                        run_id: "wf_c10b3836-59f".into(),
                        name: "acp-0991-issue-drafts".into(),
                        summary: Some("Draft and verify 5 issues".into()),
                        transcript_dir:
                            "/home/u/.claude/projects/p/s/subagents/workflows/wf_c10b3836-59f"
                                .into(),
                    })
                );
            }
            other => panic!("expected BackgroundTaskStarted, got {other:?}"),
        }
        let without = |key: &str| {
            let mut r = launched.clone();
            r.as_object_mut().unwrap().remove(key);
            r
        };
        for (label, tool_call_id, response) in [
            ("no tool call id", None, launched.clone()),
            ("no task id", Some("toolu_1"), without("taskId")),
            ("no run id", Some("toolu_1"), without("runId")),
            ("not launched", Some("toolu_1"), without("status")),
        ] {
            assert!(
                background_resource_from_value(&update(tool_call_id, response))
                    .and_then(BackgroundResourceCue::into_task_event)
                    .is_none(),
                "{label}"
            );
        }
    }

    #[test]
    fn a_wakeup_delay_is_cut_to_an_hour() {
        for raw in [serde_json::json!(7200), serde_json::json!(1e18)] {
            let before = crate::time::Timestamp::now();
            match wakeup_event_from_raw(&serde_json::json!({ "delaySeconds": raw })) {
                Some(Event::WakeupScheduled { at, .. }) => {
                    let delta = (at - before).whole_seconds();
                    assert!((3600..3660).contains(&delta), "{raw}: got {delta}s");
                }
                other => panic!("{raw}: expected WakeupScheduled, got {other:?}"),
            }
        }
    }

    #[test]
    fn raw_input_parsers() {
        for (label, raw) in [
            ("missing", serde_json::json!({})),
            ("non-numeric", serde_json::json!({ "delaySeconds": "soon" })),
            ("negative", serde_json::json!({ "delaySeconds": -1.0 })),
            // JSON has no infinity literal, so it arrives as a numeric string.
            ("non-finite", serde_json::json!({ "delaySeconds": "inf" })),
            (
                "overflowing",
                serde_json::json!({ "delaySeconds": "1e309" }),
            ),
        ] {
            assert!(
                wakeup_event_from_raw(&raw).is_none(),
                "{label} delaySeconds must not emit WakeupScheduled"
            );
        }

        // The numeric-string fallback is unique to this layer.
        let before = crate::time::Timestamp::now();
        match wakeup_event_from_raw(&serde_json::json!({ "delaySeconds": "600" })) {
            Some(Event::WakeupScheduled { at, .. }) => {
                let delta = (at - before).whole_seconds();
                assert!((600..660).contains(&delta), "expected ~600s, got {delta}s");
            }
            other => panic!("expected WakeupScheduled, got {other:?}"),
        }

        // Another tool, a synchronous Agent call, and an empty payload all stay
        // `RawAgentUpdate`.
        {
            for raw in [
                serde_json::json!({
                    "_meta": { "claudeCode": { "toolName": "Bash", "toolResponse": {} } }
                }),
                serde_json::json!({
                    "_meta": { "claudeCode": {
                        "toolName": "Agent",
                        "toolResponse": { "agentId": "x" }
                    }}
                }),
                serde_json::json!({}),
            ] {
                assert!(
                    background_resource_from_value(&raw)
                        .and_then(BackgroundResourceCue::into_agent_event)
                        .is_none(),
                    "{raw}"
                );
            }
        }
    }
}
