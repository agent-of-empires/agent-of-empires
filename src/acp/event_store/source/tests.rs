use super::*;
use crate::acp::state::{Event, WorkflowLaunch};

#[test]
fn retained_source_marks_connection_unavailable_without_payload() {
    let store = EventStore::open(std::path::Path::new(""), 0, Default::default()).unwrap();
    let event = Event::AcpConnectionUnavailable {
        source: crate::acp::state::AcpConnectionSource::Native,
        cause: crate::acp::state::AcpConnectionCause::StdoutEof,
        phase: crate::acp::state::AcpConnectionPhase::Established,
        native_subject: None,
    };
    store
        .record(
            "connection",
            1,
            &event,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let RetainedSourceRead::Block { meta, bytes } = store
        .retained_source("connection", &RetainedSourceQuery::default())
        .unwrap()
    else {
        panic!("connection unavailable marker expected");
    };
    assert!(meta.omitted);
    assert!(meta.connection_unavailable);
    assert_eq!((meta.total_bytes, bytes.len()), (0, 0));
    store
        .conn()
        .execute(
            "UPDATE acp_events SET event_json = '{\"AcpConnectionUnavailable\":{}}' WHERE session_id = 'connection' AND seq = 1",
            [],
        )
        .unwrap();
    let RetainedSourceRead::Block { meta, bytes } = store
        .retained_source("connection", &RetainedSourceQuery::default())
        .unwrap()
    else {
        panic!("malformed connection unavailable marker expected");
    };
    assert!(meta.omitted && meta.invalid && !meta.connection_unavailable);
    assert!(bytes.is_empty());
}

#[test]
fn retained_source_reads_the_written_private_database() {
    for name in [":memory:", ""] {
        let store = EventStore::open(std::path::Path::new(name), 0, Default::default()).unwrap();
        let event = Event::AgentMessageChunk {
            text: "private source".into(),
            message_id: None,
        };
        store
            .record(
                "private",
                1,
                &event,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let RetainedSourceRead::Block { meta, bytes } = store
            .retained_source("private", &RetainedSourceQuery::default())
            .unwrap()
        else {
            panic!("private source block expected");
        };
        assert_eq!(bytes, serde_json::to_vec(&event).unwrap());
        assert_eq!(
            (meta.highest_seq, meta.lowest_seq, meta.seq),
            (1, Some(1), Some(1))
        );
    }
}

#[test]
fn retained_source_preserves_byte_offsets_identity_and_private_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let store =
        EventStore::open(&directory.path().join("events.db"), 100, Default::default()).unwrap();
    let event = Event::AgentMessageChunk {
        text: "é🦀".repeat(40_000),
        message_id: Some("m".into()),
    };
    let expected = serde_json::to_vec(&event).unwrap();
    store
        .record(
            "s",
            1,
            &event,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    store
        .record(
            "s",
            2,
            &Event::BackgroundAgentLaunched {
                agent_id: "a".into(),
                tool_call_id: "t".into(),
                description: "task".into(),
                prompt: "prompt".into(),
                model: "model".into(),
                output_file: "/private/agent/transcript.jsonl".into(),
                started_at: crate::time::Timestamp::from_unix_secs(1_700_000_000).unwrap(),
                workflow: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    store
        .record(
            "s",
            3,
            &Event::BackgroundTaskStarted {
                task_id: "workflow".into(),
                tool_call_id: Some("w".into()),
                description: Some("work".into()),
                started_at: None,
                workflow: Some(WorkflowLaunch {
                    run_id: "run".into(),
                    name: "name".into(),
                    summary: None,
                    transcript_dir: "/private/workflow/transcripts".into(),
                }),
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let mut query = RetainedSourceQuery::default();
    let mut actual = Vec::new();
    loop {
        let RetainedSourceRead::Block { meta, bytes } = store.retained_source("s", &query).unwrap()
        else {
            panic!("source block expected")
        };
        assert_eq!(
            (meta.highest_seq, meta.lowest_seq, meta.seq),
            (3, Some(1), Some(1))
        );
        assert_eq!(meta.offset, actual.len() as u64);
        assert_eq!(meta.total_bytes, expected.len() as u64);
        assert!(!meta.omitted && !meta.invalid);
        assert!(bytes.len() <= RETAINED_SOURCE_BLOCK_BYTES);
        if let Some(identity) = &query.history_identity {
            assert_eq!(&meta.history_identity, identity);
        }
        query.history_identity = Some(meta.history_identity);
        actual.extend(bytes);
        if actual.len() == expected.len() {
            break;
        }
        query.seq = meta.seq;
        query.offset = actual.len() as u64;
    }
    assert_eq!(actual, expected);
    for sequence in [2, 3] {
        query.after = sequence - 1;
        query.seq = None;
        query.offset = 0;
        let RetainedSourceRead::Block { meta, bytes } = store.retained_source("s", &query).unwrap()
        else {
            panic!("metadata boundary expected")
        };
        assert_eq!(
            (
                meta.seq,
                meta.total_bytes,
                meta.offset,
                meta.omitted,
                meta.invalid
            ),
            (Some(sequence), 0, 0, true, false)
        );
        assert_eq!(bytes, b"");
        query.seq = Some(sequence);
        query.offset = 1;
        assert!(matches!(
            store.retained_source("s", &query).unwrap(),
            RetainedSourceRead::InvalidCursor
        ));
    }
    query.after = 3;
    query.seq = None;
    query.offset = 0;
    let RetainedSourceRead::Block { meta, bytes } = store.retained_source("s", &query).unwrap()
    else {
        panic!("end of history expected")
    };
    assert_eq!(meta.seq, None);
    assert_eq!(bytes, b"");
    let replacement = serde_json::to_string(&Event::AgentMessageChunk {
        text: "è🍐".repeat(40_000),
        message_id: Some("m".into()),
    })
    .unwrap();
    assert_eq!(replacement.len(), expected.len());
    store
        .conn()
        .execute(
            "UPDATE acp_events SET event_json = ?1 WHERE session_id = 's' AND seq = 1",
            [replacement],
        )
        .unwrap();
    query.after = 0;
    assert!(matches!(
        store.retained_source("s", &query).unwrap(),
        RetainedSourceRead::Changed
    ));

    let json: String = store
        .conn()
        .query_row(
            "SELECT event_json FROM acp_events WHERE session_id = 's' AND seq = 2",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let escaped = json.replacen(
        "BackgroundAgentLaunched",
        "\\u0042ackgroundAgentLaunched",
        1,
    );
    store
        .conn()
        .execute(
            "UPDATE acp_events SET event_json = ?1 WHERE session_id = 's' AND seq = 2",
            [escaped],
        )
        .unwrap();
    query.history_identity = None;
    query.after = 1;
    let RetainedSourceRead::Block { meta, bytes } = store.retained_source("s", &query).unwrap()
    else {
        panic!("private metadata boundary expected")
    };
    assert_eq!((meta.seq, meta.omitted), (Some(2), true));
    assert_eq!(bytes, b"");
}

#[test]
fn complete_retained_reads_have_subquadratic_sqlite_work() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn steps(count: u64, replay: bool) -> usize {
        let directory = tempfile::tempdir().unwrap();
        let store = EventStore::open(
            &directory.path().join("events.db"),
            1024,
            Default::default(),
        )
        .unwrap();
        for sequence in 1..=count {
            store
                .record(
                    "s",
                    sequence,
                    &Event::AgentMessageChunk {
                        text: format!("part-{sequence}"),
                        message_id: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        let steps = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&steps);
        store
            .read_conn()
            .progress_handler(
                1,
                Some(move || {
                    observed.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let mut after = 0;
        let mut identity = None;
        loop {
            let next = if replay {
                let (mut snapshot, current) = store
                    .retained_page("s", after, None, 1, identity.as_deref())
                    .unwrap()
                    .unwrap();
                identity = Some(current);
                snapshot
                    .events
                    .pop()
                    .map(|stored| (stored.seq, (*stored.event).clone()))
            } else {
                let query = RetainedSourceQuery {
                    after,
                    history_identity: identity.clone(),
                    ..Default::default()
                };
                let RetainedSourceRead::Block { meta, bytes } =
                    store.retained_source("s", &query).unwrap()
                else {
                    panic!("pinned source block expected")
                };
                identity = Some(meta.history_identity);
                meta.seq
                    .map(|sequence| (sequence, serde_json::from_slice::<Event>(&bytes).unwrap()))
            };
            let Some((sequence, event)) = next else { break };
            assert_eq!(sequence, after + 1);
            let Event::AgentMessageChunk { text, .. } = event else {
                panic!("message expected")
            };
            assert_eq!(text, format!("part-{sequence}"));
            after = sequence;
        }
        assert_eq!(after, count);
        store
            .read_conn()
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        steps.load(Ordering::Relaxed)
    }

    for replay in [false, true] {
        let small = steps(128, replay);
        let large = steps(256, replay);
        println!("retained replay={replay}: 128 events={small} VM steps, 256 events={large}");
        assert!(
            large < 3 * small,
            "quadratic retained read: {small} -> {large}"
        );
    }
}
