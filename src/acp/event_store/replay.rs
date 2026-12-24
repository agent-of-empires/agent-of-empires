//! Reading the scoped log back, with cursor progress across unknown payloads.

use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::types::Type;
use tracing::{trace, warn};

use super::{EventStore, StoredEvent};
use crate::acp::event_sender::EventMetadata;
use crate::acp::state::Event;
use crate::events::{self, Order, SeqBound};

use crate::time::Timestamp;
use std::collections::HashMap;
/// The first event after the last gap in this batch, including a gap after the cursor.
pub fn last_replay_gap_end(mut previous: u64, rows: &[StoredEvent]) -> Option<u64> {
    let mut gap_end = None;
    for row in rows {
        let seq = row.seq;
        if seq > previous.saturating_add(1) {
            gap_end = Some(seq);
        }
        // Transcript pages can start before the control checkpoint.
        previous = previous.max(seq);
    }
    gap_end
}

pub struct ReplayPage {
    pub recorded_at: HashMap<u64, Timestamp>,
    pub events: Vec<StoredEvent>,
    pub last_scanned_seq: Option<u64>,
    pub has_more: bool,
    pub highest_seq: u64,
    pub lowest_seq: Option<u64>,
    pub autonomous: Option<super::establishment::AutonomousCommit>,
}

/// True when the cursor predates the replay floor: events it missed were evicted.
pub fn cursor_evicted(since: u64, floor: Option<u64>) -> bool {
    floor.is_some_and(|lo| since < lo.saturating_sub(1))
}

/// True when a forward cursor cannot resume from the retained rows: it is evicted or
/// past the head. An empty store only accepts 0.
pub fn cursor_outside_retained(since: u64, floor: Option<u64>, highest_seq: u64) -> bool {
    match floor {
        None => since != 0,
        Some(_) => cursor_evicted(since, floor) || since > highest_seq,
    }
}

/// A replay page with the replay floor read in the same snapshot, so retention cannot move
/// between the rows, the head and the floor.
pub struct ReplaySnapshot {
    pub page: ReplayPage,
    /// Lowest seq a forward cursor can resume from; see `events::replay_floor`.
    pub floor: Option<u64>,
}

impl std::ops::Deref for ReplaySnapshot {
    type Target = ReplayPage;
    fn deref(&self) -> &ReplayPage {
        &self.page
    }
}

impl EventStore {
    /// The highest seq stored and the agent the last decodable
    /// `AgentSwitched` after `since` switched to, read in one snapshot.
    #[track_caller]
    pub fn try_head_and_last_switch(
        &self,
        session_id: &str,
        since: u64,
    ) -> Result<(
        u64,
        Option<String>,
        Option<super::establishment::AutonomousCommit>,
    )> {
        let conn = self.reader();
        let _snapshot = conn.unchecked_transaction()?;
        let (retained, autonomous) = Self::retained_publication_state(&conn, session_id)?;
        let head = events::try_highest_seq(&conn, &self.schema, session_id)?.max(retained);
        let mut statement = conn.prepare(&format!(
            "SELECT event_json FROM {} WHERE session_id = ?1 AND discriminant = 'AgentSwitched'
             AND seq > ?2 ORDER BY seq DESC",
            self.schema.events_table()
        ))?;
        let mut rows = statement.query(rusqlite::params![
            session_id,
            i64::try_from(since).unwrap_or(i64::MAX)
        ])?;
        while let Some(row) = rows.next()? {
            if let Ok(Event::AgentSwitched { to, .. }) =
                serde_json::from_str(&row.get::<_, String>(0)?)
            {
                return Ok((head, Some(to), autonomous));
            }
        }
        Ok((head, None, autonomous))
    }
    pub fn replay_before(&self, session_id: &str, before: u64) -> Result<Vec<StoredEvent>> {
        Ok(self
            .page(session_id, SeqBound::Before(before), Order::Asc, None)?
            .events)
    }

    pub fn replay_from(&self, session_id: &str, since: u64) -> Result<Vec<StoredEvent>> {
        Ok(self.replay_page(session_id, since, None)?.events)
    }

    /// Events with `since < seq <= through`, oldest first.
    pub fn replay_through(
        &self,
        session_id: &str,
        since: u64,
        through: u64,
    ) -> Result<Vec<StoredEvent>> {
        #[cfg(any(test, debug_assertions))]
        if self.through_fails.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("bounded replay failed");
        }
        Ok(self
            .page(
                session_id,
                SeqBound::AfterThrough(since, through),
                Order::Asc,
                None,
            )?
            .events)
    }

    pub fn replay_page(
        &self,
        session_id: &str,
        since: u64,
        limit: Option<usize>,
    ) -> Result<ReplayPage> {
        let page = self.page(session_id, SeqBound::After(since), Order::Asc, limit)?;
        trace!(target: "acp.event_store", session = %session_id, since, ?limit,
            returned = page.events.len(), has_more = page.has_more, "replayed events");
        Ok(page)
    }

    pub fn replay_page_before(
        &self,
        session_id: &str,
        before: u64,
        limit: Option<usize>,
    ) -> Result<ReplayPage> {
        let mut page = self.page(session_id, SeqBound::Before(before), Order::Desc, limit)?;
        page.events.reverse();
        if page.has_more {
            if let Some(i) = page
                .events
                .iter()
                .position(|stored| is_user_turn_boundary(&stored.event))
                .filter(|&i| i > 0)
            {
                for stored in page.events.drain(0..i) {
                    page.recorded_at.remove(&stored.seq);
                }
            }
        }
        page.last_scanned_seq = page
            .events
            .first()
            .map(|stored| stored.seq)
            .or(page.last_scanned_seq);
        Ok(page)
    }

    /// Read one coherent retained page; `None` means the expected identity changed.
    pub fn retained_page(
        &self,
        session_id: &str,
        since: u64,
        before: Option<u64>,
        limit: usize,
        expected_identity: Option<&str>,
    ) -> anyhow::Result<Option<(ReplayPage, String)>> {
        let (rows, highest_seq, lowest_seq, identity, autonomous) = {
            let mut conn = self.read_conn();
            let tx = conn.transaction()?;
            let identity = super::identity::read(&tx, session_id)?;
            if expected_identity.is_some_and(|expected| expected != identity) {
                return Ok(None);
            }
            #[cfg(any(test, debug_assertions))]
            self.pause_retained_read(session_id, super::test_support::RetainedReadStage::Snapshot);
            let table = self.schema.events_table();
            let (highest, lowest): (Option<i64>, Option<i64>) = tx.query_row(
                &format!(
                    "SELECT
                   (SELECT seq FROM {table} WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1),
                   (SELECT seq FROM {table} WHERE session_id = ?1 ORDER BY seq ASC LIMIT 1)"
                ),
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let highest_seq = highest.map(u64::try_from).transpose()?.unwrap_or(0);
            let lowest_seq = lowest.map(u64::try_from).transpose()?;
            let (comparison, order, cursor) = match before {
                Some(before) if before > i64::MAX as u64 => ("<=", "DESC", before),
                Some(before) => ("<", "DESC", before),
                None => (">", "ASC", since),
            };
            let rows = {
                let mut statement = tx.prepare(&format!(
                    "SELECT seq, event_json, scope, qualification_json, created_at FROM {table}
                 WHERE session_id = ?1 AND seq {comparison} ?2
                 ORDER BY seq {order} LIMIT ?3"
                ))?;
                let found = statement.query_map(
                    rusqlite::params![
                        session_id,
                        i64::try_from(cursor).unwrap_or(i64::MAX),
                        i64::try_from(limit.saturating_add(1))?
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    },
                )?;
                found.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let (retained_frontier, autonomous) =
                Self::retained_publication_state(&tx, session_id)?;
            let highest_seq = highest_seq.max(retained_frontier);
            tx.commit()?;
            (rows, highest_seq, lowest_seq, identity, autonomous)
        };
        #[cfg(any(test, debug_assertions))]
        self.pause_retained_read(
            session_id,
            super::test_support::RetainedReadStage::BeforeDecode,
        );
        let mut recorded_at = HashMap::new();
        let mut events = Vec::with_capacity(rows.len().min(limit));
        let mut last_scanned_seq = None;
        let mut has_more = false;
        for (scanned, (seq, json, scope, qualification, ms)) in rows.into_iter().enumerate() {
            let seq = u64::try_from(seq).context("negative retained ACP sequence")?;
            let metadata = EventMetadata::decode_private(scope, qualification.as_deref())?;
            if scanned >= limit {
                has_more = true;
                break;
            }
            last_scanned_seq = Some(seq);
            match serde_json::from_str::<Event>(&json) {
                Ok(event) => {
                    metadata.validate_for_event(&event)?;
                    if let Some(at) = Timestamp::from_millis(ms) {
                        recorded_at.insert(seq, at);
                    }
                    events.push(StoredEvent {
                        seq,
                        event: Arc::new(event),
                        metadata,
                    });
                }
                Err(error) if metadata.availability_denial => return Err(error.into()),
                Err(error) => {
                    warn!(target: "acp.event_store", session = %session_id, seq, %error,
                        "unknown or malformed historical event");
                }
            }
        }
        if before.is_some() {
            events.reverse();
        }
        Ok(Some((
            ReplayPage {
                recorded_at,
                events,
                last_scanned_seq,
                has_more,
                highest_seq,
                lowest_seq,
                autonomous,
            },
            identity,
        )))
    }

    pub fn replay_page_with_floor(
        &self,
        session_id: &str,
        since: u64,
        limit: Option<usize>,
    ) -> Result<ReplaySnapshot> {
        self.snapshot(session_id, SeqBound::After(since), Order::Asc, limit, true)
    }
    fn page(
        &self,
        session_id: &str,
        bound: SeqBound,
        order: Order,
        limit: Option<usize>,
    ) -> Result<ReplayPage> {
        Ok(self.snapshot(session_id, bound, order, limit, false)?.page)
    }
    fn snapshot(
        &self,
        session_id: &str,
        bound: SeqBound,
        order: Order,
        limit: Option<usize>,
        with_floor: bool,
    ) -> Result<ReplaySnapshot> {
        let conn = self.reader();
        let tx = conn.unchecked_transaction()?;
        let floor = if with_floor {
            #[cfg(any(test, debug_assertions))]
            if self.floor_fails.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("replay floor unavailable");
            }
            events::replay_floor(
                &tx,
                &self.schema,
                session_id,
                super::RETENTION_PINNED_EVENT_DISCRIMINANTS,
            )?
        } else {
            None
        };
        let (lowest, highest): (Option<i64>, Option<i64>) = tx.query_row(
            "SELECT MIN(seq),MAX(seq) FROM acp_events WHERE session_id=?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let highest_seq = highest
            .map(u64::try_from)
            .transpose()
            .context("negative highest ACP sequence")?
            .unwrap_or(0);
        let lowest_seq = lowest
            .map(u64::try_from)
            .transpose()
            .context("negative lowest ACP sequence")?;
        #[cfg(test)]
        tests::AFTER_BOUNDS.with(|hook| hook.take().map(|run| run()));
        let mut recorded_at = HashMap::new();
        let mut scanned = 0usize;
        let mut last_scanned_seq = None;
        let mut has_more = false;
        let events = events::scan_projected(
            &tx,
            &self.schema,
            session_id,
            events::ScanWindow {
                bound,
                order,
                limit: limit.map(|n| n.saturating_add(1)),
            },
            "seq,event_json,scope,qualification_json,created_at",
            |row| {
                let seq = u64::try_from(row.get::<_, i64>(0)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                })?;
                let qualification = row.get_ref(3)?.as_str_or_null().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(3, Type::Text, Box::new(error))
                })?;
                let metadata =
                    EventMetadata::decode_private(row.get(2)?, qualification).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(3, Type::Text, error.into())
                    })?;
                if limit.is_some_and(|limit| scanned >= limit) {
                    has_more = true;
                    return Ok(None);
                }
                scanned += 1;
                last_scanned_seq = Some(seq);
                let json = row.get_ref(1)?.as_str().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                })?;
                match serde_json::from_str::<Event>(json) {
                    Ok(event) => {
                        metadata.validate_for_event(&event).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(3, Type::Text, error.into())
                        })?;
                        if !matches!(bound, SeqBound::AfterThrough(..)) {
                            if let Some(at) = Timestamp::from_millis(row.get(4)?) {
                                recorded_at.insert(seq, at);
                            }
                        }
                        Ok(Some(StoredEvent {
                            seq,
                            event: Arc::new(event),
                            metadata,
                        }))
                    }
                    Err(error) if metadata.availability_denial => Err(
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error)),
                    ),
                    Err(error) => {
                        warn!(target: "acp.event_store", session = %session_id, seq, %error,
                            "unknown or malformed historical event");
                        Ok(None)
                    }
                }
            },
        )?;
        #[cfg(test)]
        if matches!(bound, SeqBound::AfterThrough(..)) {
            tests::BOUNDED_ROWS.with(|count| count.set(scanned));
        }
        let (retained_frontier, autonomous) = Self::retained_publication_state(&tx, session_id)?;
        let highest_seq = highest_seq.max(retained_frontier);
        tx.commit()?;
        #[cfg(any(test, debug_assertions))]
        self.count_read(scanned);
        Ok(ReplaySnapshot {
            floor,
            page: ReplayPage {
                recorded_at,
                events,
                last_scanned_seq,
                has_more,
                highest_seq,
                lowest_seq,
                autonomous,
            },
        })
    }
}

fn is_user_turn_boundary(event: &Event) -> bool {
    matches!(
        event,
        Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn bounds(store: &EventStore, session_id: &str) -> (Option<u64>, u64) {
        let snapshot = store
            .replay_page_with_floor(session_id, 0, Some(1))
            .unwrap();
        (snapshot.floor, snapshot.highest_seq)
    }

    #[test]
    fn cursor_validity_follows_the_retained_window() {
        let (_tmp, store) = open_store(0);
        assert_eq!(bounds(&store, "s-1"), (None, 0));
        record_from(&store, "s-1", 5, (5..=8).map(|_| Event::ThinkingStarted));
        let (lowest, highest) = bounds(&store, "s-1");
        assert_eq!((lowest, highest), (Some(5), 8));
        // (since, outside) at and around each edge of the window.
        // (since, evicted, outside): `evicted` ignores a cursor past the head.
        for (since, evicted, outside) in [
            (3, true, true),
            (4, false, false),
            (8, false, false),
            (9, false, true),
            (u64::MAX, false, true),
        ] {
            assert_eq!(cursor_evicted(since, lowest), evicted, "since {since}");
            assert_eq!(
                cursor_outside_retained(since, lowest, highest),
                outside,
                "since {since}"
            );
        }
        for (since, outside) in [(0, false), (1, true)] {
            assert!(!cursor_evicted(since, None), "empty {since}");
            assert_eq!(
                cursor_outside_retained(since, None, 0),
                outside,
                "empty {since}"
            );
        }
    }

    #[test]
    fn pinned_rows_do_not_hide_a_pruned_gap() {
        let (_tmp, store) = open_store(10);
        let pinned = Event::AcpSessionAssigned {
            acp_session_id: "a".into(),
            connection_ready: false,
            native_subject: None,
        };
        store
            .record("s-1", 1, &Event::ThinkingStarted, &EventMetadata::history())
            .unwrap();
        store
            .record("s-1", 2, &pinned, &EventMetadata::history())
            .unwrap();
        record_from(&store, "s-1", 3, (3..=40).map(|_| Event::ThinkingStarted));
        let lowest = store.lowest_seq("s-1").unwrap();
        assert!(lowest <= 2, "the pinned row outlives pruning");
        let (floor, highest) = bounds(&store, "s-1");
        let floor = floor.unwrap();
        assert!(floor > 10, "floor skips the pinned row: {floor}");
        assert!(cursor_outside_retained(10, Some(floor), highest));
        assert!(!cursor_outside_retained(floor - 1, Some(floor), highest));

        // Nothing pruned: a pinned first row does not make cursor 0 invalid.
        let (_tmp, store) = open_store(1000);
        store
            .record("s-2", 1, &pinned, &EventMetadata::history())
            .unwrap();
        record_from(&store, "s-2", 2, (2..=5).map(|_| Event::ThinkingStarted));
        let (floor, highest) = bounds(&store, "s-2");
        assert!(!cursor_outside_retained(0, floor, highest));
    }

    #[test]
    fn a_failed_bounds_read_fails_the_snapshot() {
        let (_tmp, store) = open_store(1000);
        store.test_set_unavailable(true);
        assert!(store.replay_page_with_floor("s-1", 0, Some(10)).is_err());
    }
    #[test]
    fn retained_and_search_reads_share_private_memory_and_temporary_databases() {
        for name in [":memory:", ""] {
            let store =
                EventStore::open(std::path::Path::new(name), 0, Default::default()).unwrap();
            store
                .record(
                    "private",
                    1,
                    &agent_chunk("private needle"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            let (page, identity) = store
                .retained_page("private", 0, None, 8, None)
                .unwrap()
                .unwrap();
            assert_eq!(seqs(&page.events), [1]);
            assert_eq!((page.highest_seq, page.lowest_seq), (1, Some(1)));
            let hits = store.search_content("needle", 1);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, "private");
            store
                .record(
                    "private",
                    2,
                    &Event::ThinkingEnded,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            assert!(store
                .retained_page("private", 0, None, 8, Some(&identity))
                .unwrap()
                .is_none());
            let (latest, _) = store
                .retained_page("private", 0, None, 8, None)
                .unwrap()
                .unwrap();
            assert_eq!(seqs(&latest.events), [1, 2]);
        }
    }

    #[test]
    fn backward_cursors_above_sqlite_max_include_maximum_sequence() {
        let (_tmp, store) = open_store(0);
        let max = i64::MAX as u64;
        store
            .record(
                "boundary",
                max - 1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "boundary",
                max,
                &Event::ThinkingEnded,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        for (cursor, expected) in [
            (max, vec![max - 1]),
            (max + 1, vec![max - 1, max]),
            (u64::MAX, vec![max - 1, max]),
        ] {
            assert_eq!(
                seqs(&store.replay_before("boundary", cursor).unwrap()),
                expected
            );
            let (page, _) = store
                .retained_page("boundary", 0, Some(cursor), 10, None)
                .unwrap()
                .unwrap();
            assert_eq!(seqs(&page.events), expected);
            assert!(!page.has_more);
        }
    }
    thread_local! {
        /// Runs once between a page's bounds queries and its row scan.
        pub(super) static AFTER_BOUNDS: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static BOUNDED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn bounded_replay_reads_only_rows_in_the_requested_range() {
        let (_tmp, store) = open_store(0);
        record_from(
            &store,
            "bounded",
            1,
            (1..=1002).map(|_| Event::ThinkingStarted),
        );
        store
            .record("other", 3, &Event::ThinkingEnded, &EventMetadata::history())
            .unwrap();
        for (since, through, expected) in [
            (2, 3, vec![3]),
            (2, 4, vec![3, 4]),
            (3, 3, vec![]),
            (4, 3, vec![]),
            (1000, u64::MAX, vec![1001, 1002]),
            (u64::MAX, u64::MAX, vec![]),
        ] {
            let replay = store.replay_through("bounded", since, through).unwrap();
            assert_eq!(seqs(&replay), expected);
            BOUNDED_ROWS.with(|count| assert_eq!(count.get(), expected.len()));
        }
    }

    #[test]
    fn legacy_prompt_errors_replay_without_rewriting_or_inventing_evidence() {
        use crate::acp::state::test_support::{chunk, prompt, stopped};
        use crate::acp::transcript::{TranscriptModel, TranscriptRowKind};
        let (_tmp, store) = open_store(1000);
        for (id, json) in [
            (
                "missing",
                r#"{"PromptRuntimeError":{"message":"request failed"}}"#,
            ),
            (
                "null",
                r#"{"PromptRuntimeError":{"message":"request failed","evidence":null}}"#,
            ),
        ] {
            store
                .record(
                    id,
                    1,
                    &Event::AcpSessionAssigned {
                        acp_session_id: "native-history".into(),
                        connection_ready: false,
                        native_subject: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            store
                .record(
                    id,
                    2,
                    &prompt("explicit request"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            store
                .record(
                    id,
                    3,
                    &chunk("partial output survives"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            store.conn().execute(
                "INSERT INTO acp_events (session_id, seq, event_json, created_at) VALUES (?1, 4, ?2, 0)",
                rusqlite::params![id, json],
            ).unwrap();
            store
                .record(
                    id,
                    5,
                    &stopped("prompt_failed"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            let replay = store.replay_page(id, 0, Some(10)).unwrap();
            assert_eq!(replay.events.len(), 5);
            assert!(matches!(
                replay.events[3].event.as_ref(),
                Event::PromptRuntimeError { evidence: None, .. }
            ));
            let mut transcript = TranscriptModel::new();
            for stored in replay.events {
                transcript.apply_scoped_event(stored.seq, stored.event.as_ref(), &stored.metadata);
            }
            assert!(transcript
                .rows()
                .iter()
                .any(|row| row.text == "partial output survives"));
            assert!(transcript
                .rows()
                .iter()
                .any(|row| row.kind == TranscriptRowKind::Notice
                    && row.text.contains("request failed")));
            assert_eq!(
                transcript
                    .rows()
                    .iter()
                    .filter(|row| row.kind == TranscriptRowKind::Notice)
                    .count(),
                1,
                "a historical failure must not invent an additional output diagnosis"
            );
            let retained: String = store
                .conn()
                .query_row(
                    "SELECT event_json FROM acp_events WHERE session_id = ?1 AND seq = 4",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(retained, json);
        }
    }

    #[test]
    fn forward_pages_reassemble_the_full_replay() {
        let (_tmp, store) = open_store(1000);
        record_from(&store, "s-1", 1, (1..=10).map(|_| Event::ThinkingStarted));
        assert_eq!(seqs(&store.replay_from("s-1", 7).unwrap()), [8, 9, 10]);
        assert_eq!(seqs(&store.replay_before("s-1", 3).unwrap()), [1, 2]);

        let mut paged = Vec::new();
        let mut cursor = 0u64;
        loop {
            let page = store.replay_page("s-1", cursor, Some(3)).unwrap();
            assert!(page.events.len() <= 3, "page exceeded limit");
            paged.extend(seqs(&page.events));
            match page.last_scanned_seq {
                Some(next) if page.has_more => cursor = next,
                _ => break,
            }
        }
        assert_eq!(paged, (1..=10).collect::<Vec<_>>());

        // (limit, events, has_more, cursor) at and around the exact boundary.
        for (limit, len, has_more, cursor) in [(10, 10, false, 10), (9, 9, true, 9)] {
            let page = store.replay_page("s-1", 0, Some(limit)).unwrap();
            assert_eq!(
                (page.events.len(), page.has_more, page.last_scanned_seq),
                (len, has_more, Some(cursor)),
                "limit {limit}"
            );
        }

        let past_end = store.replay_page("s-1", u64::MAX, Some(1000)).unwrap();
        assert!(past_end.events.is_empty() && !past_end.has_more);
        assert_eq!((past_end.highest_seq, past_end.lowest_seq), (10, Some(1)));

        // The cursor advances past a corrupt row.
        store
            .record(
                "bad",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO acp_events (session_id, seq, event_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["bad", 2_i64, "{not valid event json", 0_i64],
            )
            .unwrap();
        store
            .record(
                "bad",
                3,
                &Event::ThinkingEnded,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();

        let page1 = store.replay_page("bad", 0, Some(2)).unwrap();
        assert_eq!(seqs(&page1.events), [1]);
        assert_eq!(page1.last_scanned_seq, Some(2));
        assert!(page1.has_more);
        let page2 = store.replay_page("bad", 2, Some(2)).unwrap();
        assert_eq!(seqs(&page2.events), [3]);
        assert!(!page2.has_more);
    }

    #[test]
    fn a_page_reads_its_bounds_and_rows_from_one_snapshot() {
        let (tmp, store) = open_store(1000);
        record_from(&store, "s-1", 1, (1..=3).map(|_| Event::ThinkingStarted));
        let db = tmp.path().join("acp.db");
        AFTER_BOUNDS.with(|hook| {
            hook.set(Some(Box::new(move || {
                // A separate connection, as the event writer's would be.
                let other = EventStore::open(&db, 1000, Default::default()).unwrap();
                other
                    .record(
                        "s-1",
                        4,
                        &Event::ThinkingEnded,
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            })))
        });
        let page = store.replay_page("s-1", 0, None).unwrap();
        assert_eq!(
            (seqs(&page.events), page.highest_seq),
            (vec![1, 2, 3], 3),
            "a row committed after the bounds must stay out of this page"
        );
        assert_eq!(
            store.highest_seq("s-1").unwrap(),
            4,
            "the concurrent commit landed"
        );
    }

    #[test]
    fn replays_do_not_wait_for_the_writer_connection() {
        let (_tmp, store) = open_store(1000);
        record_from(&store, "s-1", 1, (1..=3).map(|_| Event::ThinkingStarted));
        let writer = store.conn();
        let (done, replayed) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let page = store.replay_page("s-1", 0, Some(10)).unwrap();
                let _ = done.send((
                    seqs(&page.events),
                    page.highest_seq,
                    store.lowest_seq("s-1"),
                ));
            });
            let result = replayed.recv_timeout(std::time::Duration::from_secs(5));
            drop(writer);
            assert_eq!(
                result.expect("a replay must not wait while the writer is held"),
                (vec![1, 2, 3], 3, Some(1))
            );
        });
    }

    #[test]
    fn backward_pages_return_the_closest_rows_and_trim_to_a_turn_boundary() {
        let (_tmp, store) = open_store(1000);
        record_from(&store, "s-1", 1, (1..=10).map(|_| Event::ThinkingStarted));
        let tail = store.replay_page_before("s-1", u64::MAX, Some(3)).unwrap();
        assert_eq!(seqs(&tail.events), [8, 9, 10]);
        assert!(tail.has_more);
        assert_eq!((tail.last_scanned_seq, tail.highest_seq), (Some(8), 10));
        let older = store.replay_page_before("s-1", 8, Some(3)).unwrap();
        assert_eq!(seqs(&older.events), [5, 6, 7]);
        assert_eq!(older.last_scanned_seq, Some(5));
        let start = store.replay_page_before("s-1", 3, Some(10)).unwrap();
        assert_eq!(seqs(&start.events), [1, 2]);
        assert!(!start.has_more, "reached session start");
        assert!(store
            .replay_page_before("s-1", 1, Some(10))
            .unwrap()
            .events
            .is_empty());

        let capabilities = Event::PromptCapabilities {
            image: true,
            audio: false,
            embedded_context: true,
            load_session: None,
            steering: false,
        };
        record_from(
            &store,
            "s-2",
            1,
            [
                capabilities,
                user_prompt("A"),
                Event::ThinkingStarted,
                Event::ThinkingStarted,
                user_prompt("B"),
                Event::ThinkingStarted,
                Event::ThinkingStarted,
            ],
        );
        // A tail of 4 would start at seq 4, mid-turn A.
        let tail = store.replay_page_before("s-2", u64::MAX, Some(4)).unwrap();
        assert_eq!(
            seqs(&tail.events),
            [5, 6, 7],
            "leading partial turn trimmed"
        );
        assert!(tail.has_more);
        assert_eq!(tail.last_scanned_seq, Some(5), "cursor is boundary B");
        let older = store.replay_page_before("s-2", 5, Some(10)).unwrap();
        assert_eq!(seqs(&older.events), [1, 2, 3, 4]);
        assert!(!older.has_more);
    }
}
