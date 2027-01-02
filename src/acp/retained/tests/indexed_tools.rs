use super::*;
use crate::acp::elicitations::ElicitationKind;
use crate::acp::transcript::{storage::DeltaOf, TranscriptModel, TranscriptRow};

use crate::acp::state::ToolPresentation;

type HeaderSignature = (Option<String>, Option<String>, Vec<String>, bool);
type ToolSignature = (
    String,
    String,
    String,
    String,
    Option<String>,
    Timestamp,
    Option<String>,
    Option<HeaderSignature>,
);
type RowSignature = (
    String,
    String,
    TranscriptRowKind,
    String,
    Option<String>,
    Option<ToolSignature>,
    bool,
);
type DeltaSignature = (u8, String, Option<RowSignature>);

fn memory_row(row: &TranscriptRow) -> RowSignature {
    (
        row.id.clone(),
        row.group_id.clone(),
        row.kind,
        row.text.clone(),
        row.tool_call_id.clone(),
        row.tool.as_ref().map(|tool| {
            (
                tool.id.clone(),
                tool.name.clone(),
                tool.kind.clone(),
                tool.args_preview.clone(),
                tool.prompt.clone(),
                tool.started_at,
                tool.parent_tool_call_id.clone(),
                tool.tool_presentation.as_ref().map(|header| {
                    (
                        header.label.clone(),
                        header.primary.clone(),
                        header.chips.clone(),
                        header.synthesized,
                    )
                }),
            )
        }),
        row.message_start,
    )
}

fn memory_delta(delta: &TranscriptDelta) -> DeltaSignature {
    match delta {
        TranscriptDelta::Append(row) => (0, row.id.clone(), Some(memory_row(row))),
        TranscriptDelta::Patch { id, row } => (1, id.clone(), Some(memory_row(row))),
        TranscriptDelta::Remove(id) => (2, id.clone(), None),
    }
}

fn disk_delta(context: &Context, delta: &DeltaOf<Disk>) -> DeltaSignature {
    let row = match delta {
        TranscriptDelta::Append(row) | TranscriptDelta::Patch { row, .. } => row,
        TranscriptDelta::Remove(id) => return (2, text(context, *id), None),
    };
    let signature = (
        text(context, row.id),
        text(context, row.group_id),
        row.kind,
        text(context, row.text),
        row.tool_call_id.map(|id| text(context, id)),
        row.tool.as_ref().map(|tool| {
            (
                text(context, tool.id),
                text(context, tool.name),
                text(context, tool.kind),
                text(context, tool.args_preview),
                tool.prompt.map(|value| text(context, value)),
                tool.started_at,
                tool.parent_tool_call_id.map(|value| text(context, value)),
                tool.tool_presentation.map(|header| {
                    let field = |name| {
                        context
                            .optional_text(header, name)
                            .unwrap()
                            .map(|value| text(context, value))
                    };
                    let chips = context
                        .property(header, "chips")
                        .unwrap()
                        .map(|value| {
                            context
                                .items(context.list(value).unwrap())
                                .unwrap()
                                .map(|item| text(context, context.text(item.unwrap()).unwrap()))
                                .collect()
                        })
                        .unwrap_or_default();
                    (
                        field("label"),
                        field("primary"),
                        chips,
                        context.presentation_is_synthesized(header).unwrap(),
                    )
                }),
            )
        }),
        row.message_start,
    );
    match delta {
        TranscriptDelta::Append(_) => (0, signature.0.clone(), Some(signature)),
        TranscriptDelta::Patch { id, .. } => (1, text(context, *id), Some(signature)),
        TranscriptDelta::Remove(_) => unreachable!(),
    }
}

fn compare(events: &[Event], split: usize) -> TranscriptModel {
    let context = Context::new(Arc::new(AtomicBool::new(false))).unwrap();
    let mut disk = Core::new(Disk(Rc::clone(&context))).unwrap();
    let mut memory = TranscriptModel::new();
    context
        .store
        .with_transaction(|_| {
            for (index, event) in events.iter().enumerate() {
                let seq = index as u64 + 1;
                let mut writer = context.spool.writer();
                serde_json::to_writer(&mut writer, event).unwrap();
                let value = context.parse(writer.finish()?)?;
                let input = context.event(value)?;
                if index < split {
                    disk.observe_prior(
                        seq,
                        input,
                        &crate::acp::event_sender::EventMetadata::history(),
                    )?;
                    memory.observe_prior(
                        seq,
                        event,
                        &crate::acp::event_sender::EventMetadata::history(),
                    );
                } else {
                    let actual = disk
                        .apply_recorded(
                            seq,
                            input,
                            None,
                            &crate::acp::event_sender::EventMetadata::history(),
                        )?
                        .into_iter()
                        .map(|delta| disk_delta(&context, &delta.unwrap()))
                        .collect::<Vec<_>>();
                    let expected = memory
                        .apply_event(seq, event)
                        .iter()
                        .map(memory_delta)
                        .collect::<Vec<_>>();
                    assert_eq!(actual, expected, "event={index}, split={split}: {event:?}");
                }
            }
            Ok(())
        })
        .unwrap();
    memory
}

#[test]
fn retained_url_elicitation_preserves_tool_rows_across_replay_boundaries() {
    let url = Event::ElicitationRequested {
        elicitation: Elicitation {
            nonce: Nonce("link".into()),
            message: "Authorize".into(),
            title: None,
            description: None,
            tool_call_id: Some("oauth".into()),
            kind: ElicitationKind::Url {
                url: "https://example.com/auth".into(),
                elicitation_id: "el-1".into(),
            },
            requested_at: at(),
            resolved: None,
        },
    };
    let events = [tool("oauth"), url, tool("oauth")];
    for split in [0, 2] {
        let memory = compare(&events, split);
        assert!(memory.rows().iter().any(|row| row.id == "start-oauth"));
    }
}

#[test]
fn retained_quota_notice_matches_memory_across_a_cursor() {
    let chunk = crate::acp::state::test_support::chunk;
    let notice = format!(
        "\u{2003}You've hit your session limit · resets 4:40pm (UTC){}",
        " ".repeat(8192)
    );
    let long = format!("You've hit your session limit · {}", "x".repeat(8192));
    let events = [chunk("Done."), chunk(&notice), chunk(&long)];
    for (split, expected) in [(0, &[false, true, false][..]), (1, &[true, false][..])] {
        let model = compare(&events, split);
        let starts: Vec<_> = model.rows().iter().map(|row| row.message_start).collect();
        assert_eq!(starts, expected);
    }
}

#[test]
fn retained_distinct_tool_starts_have_linear_row_read_work() {
    let mut counts = Vec::new();
    for count in [32, 64] {
        let events = (0..count)
            .map(|id| tool(&format!("tool-{id}")))
            .collect::<Vec<_>>();
        super::super::records::ROW_READS.with(|reads| reads.set(0));
        compare(&events, 0);
        counts.push(super::super::records::ROW_READS.with(|reads| reads.replace(0)));
    }
    assert!(
        counts[0] <= 8 * 32 && counts[1] <= 8 * 64,
        "distinct starts must not scan preceding disk rows: row reads for 32/64 starts = {counts:?}"
    );
    assert!(
        counts[1] <= counts[0].saturating_mul(3).max(64),
        "doubling distinct starts must not quadruple disk row reads: {counts:?}"
    );
}

#[test]
fn retained_indexed_tool_lifecycle_matches_memory_across_replay_boundaries() {
    let mut richer = tool("a");
    if let Event::ToolCallStarted { tool_call } = &mut richer {
        tool_call.name = "Richer duplicate".into();
        tool_call.args_preview = "{\"path\":\"kept\"}".into();
    }
    let update = |id: &str| Event::ToolCallUpdated {
        tool_call_id: id.into(),
        title: Some("Retitled".into()),
        args_preview: Some("{\"path\":\"updated\"}".into()),
        prompt: None,
        started_at: Some(at()),
        diffs: None,
        parent_tool_call_id: None,
        tool_presentation: None,
    };
    let full_input = "a\u{301} full input ".repeat(2048) + "FULL-INPUT-END";
    let cut_preview = format!("{{\"prompt\":\"cut{}", crate::acp::state::ARGS_CUT_MARKER);
    let mut input_start = tool("input");
    if let Event::ToolCallStarted { tool_call } = &mut input_start {
        tool_call.name = "Task".into();
        tool_call.kind = "execute".into();
        tool_call.args_preview = cut_preview.clone();
        tool_call.prompt = Some(full_input.clone());
    }
    let mut input_short = tool("input");
    if let Event::ToolCallStarted { tool_call } = &mut input_short {
        // Restate the key across a disk text search chunk boundary.
        tool_call.args_preview = format!("{{{}\"prompt\":\"short start\"}}", " ".repeat(4092));
    }
    let input_update = |id: &str, args: &str, prompt: Option<&str>| Event::ToolCallUpdated {
        tool_call_id: id.into(),
        title: None,
        args_preview: Some(args.into()),
        prompt: prompt.map(str::to_owned),
        started_at: Some(at()),
        diffs: None,
        parent_tool_call_id: None,
        tool_presentation: None,
    };
    let agent_header = ToolPresentation {
        label: Some("Recherche".into()),
        primary: Some("é\u{301}".repeat(23_000)),
        chips: vec!["first".into(), "second".into()],
        ..ToolPresentation::default()
    };
    let header_update = |parent: &str, header| Event::ToolCallUpdated {
        tool_call_id: "late-header".into(),
        title: None,
        args_preview: None,
        prompt: None,
        started_at: Some(at()),
        diffs: None,
        parent_tool_call_id: Some(parent.into()),
        tool_presentation: Some(header),
    };
    let events = vec![
        tool("a"),
        tool("b"),
        richer,
        update("b"),
        Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce("question".into()),
                message: "Pick".into(),
                title: None,
                description: None,
                tool_call_id: Some("a".into()),
                kind: ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: at(),
                resolved: None,
            },
        },
        tool("b"),
        Event::ToolCallCompleted {
            tool_call_id: "b".into(),
            is_error: false,
            content: "complete".into(),
            output: Vec::new(),
            completed_at: at(),
            async_subagent: false,
            output_redacted: false,
        },
        tool("b"),
        Event::SessionCleared,
        tool("a"),
        update("a"),
        input_start,
        input_update("input", &cut_preview, None),
        tool("input"),
        input_short,
        input_update("input", &cut_preview, Some(&full_input)),
        input_update("input", &cut_preview, None),
        input_update("input", "{\"prompt\":\"short update\"}", None),
        input_update("late-input", &cut_preview, Some(&full_input)),
        header_update("first-parent", agent_header.clone()),
        header_update(
            "second-parent",
            ToolPresentation {
                label: Some("profile fallback".into()),
                synthesized: true,
                ..ToolPresentation::default()
            },
        ),
        input_update("input", &cut_preview, Some(&full_input)),
        Event::Stopped {
            reason: "done".into(),
            initiator: None,
        },
        tool("a"),
    ];
    for split in 0..=events.len() {
        super::super::records::ROW_READS.with(|reads| reads.set(0));
        let memory = compare(&events, split);
        if split == 0 {
            let header = memory
                .rows()
                .iter()
                .filter_map(|row| row.tool.as_ref())
                .find(|tool| tool.id == "late-header")
                .unwrap();
            assert_eq!(header.parent_tool_call_id.as_deref(), Some("first-parent"));
            assert_eq!(header.tool_presentation.as_ref(), Some(&agent_header));
            for id in ["input", "late-input"] {
                let row = memory
                    .rows()
                    .iter()
                    .find(|row| row.tool_call_id.as_deref() == Some(id) && row.tool.is_some())
                    .unwrap();
                assert_eq!(
                    row.tool.as_ref().unwrap().prompt.as_deref(),
                    Some(full_input.as_str())
                );
                let wire = serde_json::to_value(row).unwrap();
                assert_eq!(
                    wire["tool"]["prompt"].as_str(),
                    Some(full_input.as_str()),
                    "the rendered subagent input consumes this complete public row field"
                );
            }
        }
        super::super::records::ROW_READS.with(|reads| reads.set(0));
    }
}
