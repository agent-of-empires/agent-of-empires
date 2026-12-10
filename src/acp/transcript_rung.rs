//! Transcript rungs: stored [`TranscriptPrefixState`]s at seqs aligned to
//! [`CHECKPOINT_INTERVAL`], so a transcript fold observes only the events
//! after the newest rung below its cursor.

use super::control_cache::{CheckpointGate, CHECKPOINT_INTERVAL};
use super::event_store::{EventStore, TRANSCRIPT_RUNGS_KEPT};
use super::transcript::{TranscriptModel, TranscriptPrefixState};

/// The newest usable rung at or below `at_most`, as its seq and a model that
/// observed the log through it.
pub fn load(
    store: &EventStore,
    session_id: &str,
    at_most: u64,
) -> rusqlite::Result<Option<(u64, TranscriptModel)>> {
    let Some((seq, json)) = store.load_transcript_checkpoint(session_id, at_most)? else {
        return Ok(None);
    };
    match serde_json::from_str::<TranscriptPrefixState>(&json) {
        Ok(prefix) => Ok(Some((seq, TranscriptModel::from_prefix(prefix)))),
        Err(e) => {
            tracing::warn!(target: "acp.event_store", session = %session_id, seq, "undecodable transcript rung: {e}");
            Ok(None)
        }
    }
}

/// Bring the rungs up to the highest aligned seq at or below the head,
/// observing from the newest rung below it, or from the start without one,
/// and writing each of the last [`TRANSCRIPT_RUNGS_KEPT`] aligned seqs on the
/// way. Returns the newest rung's seq, or `None` when there is none to write
/// or `gate` closed. Builds nothing while retention prunes.
pub(crate) fn build(
    store: &EventStore,
    session_id: &str,
    gate: &CheckpointGate,
) -> anyhow::Result<Option<u64>> {
    if !store.keeps_full_history() {
        return Ok(None);
    }
    let head = store.highest_seq_checked(session_id)?;
    let target = head - head % CHECKPOINT_INTERVAL;
    if target == 0 {
        return Ok(None);
    }
    let (mut after, mut model) = load(store, session_id, target)?.unwrap_or_default();
    if after == target {
        return Ok(Some(target));
    }
    while after < target {
        let through = (after + CHECKPOINT_INTERVAL).min(target);
        for (seq, event) in store.try_replay_through(session_id, after, through)? {
            model.observe_prior(seq, &event);
        }
        after = through;
        if target - through >= TRANSCRIPT_RUNGS_KEPT * CHECKPOINT_INTERVAL {
            continue;
        }
        let json = serde_json::to_string(&model.prefix_state())?;
        let written = gate
            .write(|| store.write_transcript_checkpoint(session_id, through, &json))
            .transpose()?;
        tracing::debug!(target: "acp.event_store", session = %session_id, through, ?written, "built a transcript rung");
        if written != Some(true) {
            return Ok(None);
        }
    }
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::control_cache::ControlStateCache;
    use crate::acp::state::test_support::{chunk, prompt, stopped};
    use crate::acp::state::Event;

    /// A turn every 7 events, each leaving one tool's output behind.
    fn event(seq: u64) -> Event {
        match seq % 7 {
            1 => prompt("go"),
            2 => Event::ToolCallContent {
                tool_call_id: format!("t-{}", seq / 7),
                content: "out".into(),
            },
            0 => stopped("end_turn"),
            _ => chunk("x"),
        }
    }

    fn record(store: &EventStore, seqs: std::ops::RangeInclusive<u64>) {
        for seq in seqs {
            store.record("s-1", seq, &event(seq)).unwrap();
        }
    }

    fn observed_through(seq: u64) -> TranscriptPrefixState {
        let mut model = TranscriptModel::new();
        for at in 1..=seq {
            model.observe_prior(at, &event(at));
        }
        model.prefix_state()
    }

    /// The first build observes from the start, later ones only from the
    /// newest rung, and each rung is the prefix a full observation leaves.
    #[test]
    fn a_rung_build_reads_only_past_the_newest_rung() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let gate = CheckpointGate::default();
        record(&store, 1..=2_500);
        // (head, rung, rows read)
        for (head, rung, rows) in [
            (2_500, 2_000, 2_000),
            (3_100, 3_000, 1_000),
            (3_100, 3_000, 0),
        ] {
            record(&store, store.highest_seq("s-1") + 1..=head);
            let before = store.rows_read();
            assert_eq!(build(&store, "s-1", &gate).unwrap(), Some(rung));
            assert_eq!(store.rows_read() - before, rows, "head {head}");
            let (seq, model) = load(&store, "s-1", head).unwrap().unwrap();
            assert_eq!(seq, rung);
            assert_eq!(model.prefix_state(), observed_through(rung), "head {head}");
        }
        assert_eq!(load(&store, "s-1", 2_999).unwrap().unwrap().0, 2_000);
    }

    /// A build from the start leaves the newest rungs below the head too, so a
    /// cursor just below the newest one still resumes from a rung.
    #[test]
    fn a_build_from_the_start_leaves_the_newest_rungs() {
        let store = EventStore::temporary_for_test(0).unwrap();
        record(&store, 1..=5_500);
        assert_eq!(
            build(&store, "s-1", &CheckpointGate::default()).unwrap(),
            Some(5_000)
        );
        for (at_most, rung) in [(4_999, 4_000), (2_999, 2_000)] {
            let (seq, model) = load(&store, "s-1", at_most).unwrap().unwrap();
            assert_eq!(seq, rung);
            assert_eq!(model.prefix_state(), observed_through(rung));
        }
        assert!(load(&store, "s-1", 1_999).unwrap().is_none());
    }

    #[test]
    fn no_rung_builds_while_retention_prunes_or_before_an_interval() {
        for (cap, head) in [(10_000, 1_200), (0, 999)] {
            let store = EventStore::temporary_for_test(cap).unwrap();
            record(&store, 1..=head);
            let before = store.rows_read();
            assert_eq!(
                build(&store, "s-1", &CheckpointGate::default()).unwrap(),
                None
            );
            assert_eq!(store.rows_read(), before, "cap {cap}");
            assert!(load(&store, "s-1", head).unwrap().is_none());
        }
    }

    /// Concurrent builds of one session share one flight: the second finds
    /// the rung the first wrote.
    #[test]
    fn concurrent_rung_builds_read_the_log_once() {
        let store = EventStore::temporary_for_test(0).unwrap();
        record(&store, 1..=1_000);
        let cache = ControlStateCache::new();
        let start = std::sync::Barrier::new(2);
        let before = store.rows_read();
        std::thread::scope(|scope| {
            let builds: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        cache.ensure_transcript_rung(&store, "s-1").unwrap()
                    })
                })
                .collect();
            for build in builds {
                assert_eq!(build.join().unwrap(), Some(1_000));
            }
        });
        assert_eq!(store.rows_read() - before, 1_000);
    }
}
