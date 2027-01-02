//! Reading the scoped log back, with cursor progress across unknown payloads.

use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::types::Type;
use tracing::{trace, warn};

use super::{EventStore, StoredCheckpoint, StoredEvent};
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

/// Decode a historical event after its private qualification was decoded.
/// Unknown legacy payloads are skipped, but a denial or invalid qualification is an error.
fn decode_replay_payload(
    session_id: &str,
    seq: u64,
    json: &str,
    metadata: &EventMetadata,
) -> rusqlite::Result<Option<Event>> {
    match serde_json::from_str::<Event>(json) {
        Ok(event) => {
            metadata.validate_for_event(&event).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(3, Type::Text, error.into())
            })?;
            Ok(Some(event))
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

pub(in crate::acp) struct ControlReplay<'a> {
    pub session_id: &'a str,
    pub checkpoint: Option<StoredCheckpoint>,
    pub head: u64,
    pub switched_to: Option<String>,
    pub pruned: bool,
    pub autonomous: Option<super::establishment::AutonomousCommit>,
    store: &'a EventStore,
    snapshot: &'a rusqlite::Connection,
}

impl ControlReplay<'_> {
    pub fn page(&self, since: u64, through: u64) -> Result<Vec<StoredEvent>> {
        self.store
            .try_replay_through_on(Some(self.snapshot), self.session_id, since, through)
    }
}

impl EventStore {
    /// Like `replay_through`, reading all pages from one snapshot.
    #[track_caller]
    fn try_replay_through_on(
        &self,
        snapshot: Option<&rusqlite::Connection>,
        session_id: &str,
        since: u64,
        through: u64,
    ) -> Result<Vec<StoredEvent>> {
        #[cfg(any(test, debug_assertions))]
        if self.through_fails.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("bounded replay failed");
        }
        let scan = |conn: &rusqlite::Connection| {
            events::scan_projected(
                conn,
                &self.schema,
                session_id,
                events::ScanWindow {
                    bound: SeqBound::AfterThrough(since, through),
                    order: Order::Asc,
                    limit: None,
                },
                "seq,event_json,scope,qualification_json,created_at",
                |row| {
                    let seq = u64::try_from(row.get::<_, i64>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                    })?;
                    let qualification = row.get_ref(3)?.as_str_or_null().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(3, Type::Text, Box::new(error))
                    })?;
                    let metadata = EventMetadata::decode_private(row.get(2)?, qualification)
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(3, Type::Text, error.into())
                        })?;
                    let json = row.get_ref(1)?.as_str().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                    })?;
                    match serde_json::from_str::<Event>(json) {
                        Ok(event) => {
                            metadata.validate_for_event(&event).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    3,
                                    Type::Text,
                                    error.into(),
                                )
                            })?;
                            Ok(Some(StoredEvent {
                                seq,
                                event: Arc::new(event),
                                metadata,
                            }))
                        }
                        Err(error) if metadata.availability_denial => {
                            Err(rusqlite::Error::FromSqlConversionFailure(
                                1,
                                Type::Text,
                                Box::new(error),
                            ))
                        }
                        Err(error) => {
                            warn!(target: "acp.event_store", session = %session_id, seq, %error,
                                "unknown or malformed historical event");
                            Ok(None)
                        }
                    }
                },
            )
        };
        let events = match snapshot {
            Some(conn) => scan(conn)?,
            None => scan(&self.reader())?,
        };
        #[cfg(test)]
        self.pause_retained_read(
            session_id,
            super::test_support::RetainedReadStage::Through(through),
        );
        #[cfg(any(test, debug_assertions))]
        self.count_read(events.len());
        Ok(events)
    }

    /// Keep all control-replay pages in one snapshot across retention and session clears.
    /// On writer fallback, `fold` holds the writer lock and must not reacquire it.
    #[track_caller]
    pub(in crate::acp) fn with_control_replay<T>(
        &self,
        session_id: &str,
        fold: impl FnOnce(ControlReplay<'_>) -> Result<T>,
    ) -> Result<T> {
        let conn = self.reader();
        let snapshot = conn.unchecked_transaction()?;
        let checkpoint = Self::try_load_checkpoint(&conn, session_id)?;
        let since = checkpoint.as_ref().map_or(0, |stored| stored.last_seq);
        let (retained, autonomous) = Self::retained_publication_state(&conn, session_id)?;
        let head = events::try_highest_seq(&conn, &self.schema, session_id)?.max(retained);
        let pruned = since > 0
            && since < head
            && events::try_pruned_past(
                &conn,
                &self.schema,
                session_id,
                since,
                super::RETENTION_PINNED_EVENT_DISCRIMINANTS,
            )?;
        let switched_to = self.try_last_switch(&conn, session_id, since)?;
        fold(ControlReplay {
            session_id,
            checkpoint,
            head,
            switched_to,
            pruned,
            autonomous,
            store: self,
            snapshot: &snapshot,
        })
    }

    fn try_last_switch(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
        since: u64,
    ) -> Result<Option<String>> {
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
                return Ok(Some(to));
            }
        }
        Ok(None)
    }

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

    /// Whether retained Agent text precedes `before` after the latest user prompt.
    /// The unindexed page fallback only asks this for a leading quota notice.
    pub fn prior_agent_text_before(&self, session_id: &str, before: u64) -> Result<bool> {
        let conn = self.reader();
        let tx = conn.unchecked_transaction()?;
        // Legacy rows may lack a trustworthy discriminant. Decode as replay does and
        // stop at the decisive event, rather than treating an index label as a prompt.
        let mut statement = tx.prepare(
            "SELECT seq, event_json, scope, qualification_json FROM acp_events
             WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC",
        )?;
        let mut rows = statement.query(rusqlite::params![
            session_id,
            i64::try_from(before).unwrap_or(i64::MAX)
        ])?;
        while let Some(row) = rows.next()? {
            let seq = u64::try_from(row.get::<_, i64>(0)?).context("negative ACP sequence")?;
            let metadata =
                EventMetadata::decode_private(row.get(2)?, row.get_ref(3)?.as_str_or_null()?)?;
            let json = row.get_ref(1)?.as_str()?;
            match decode_replay_payload(session_id, seq, json, &metadata)? {
                Some(Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }) => {
                    return Ok(false);
                }
                Some(Event::AgentMessageChunk { text, .. }) if !text.trim().is_empty() => {
                    return Ok(true);
                }
                _ => {}
            }
        }
        Ok(false)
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
                let Some(event) = decode_replay_payload(session_id, seq, json, &metadata)? else {
                    return Ok(None);
                };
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
    fn cold_replay_keeps_answers_across_a_paired_retention_sweep() {
        use crate::acp::control_cache::{hydrate, CheckpointGate, CHECKPOINT_INTERVAL};
        use crate::acp::state::AgentName;
        use crate::session::Status;

        for (answered, stale) in [(false, false), (true, false), (true, true)] {
            let store = EventStore::temporary_for_test(2).unwrap();
            let events = (1..=1023).map(|seq| match seq {
                1..=996 => Event::AcpSessionAssigned {
                    acp_session_id: "a".into(),
                    connection_ready: false,
                    native_subject: None,
                },
                997 => approval("a"),
                998 => elicitation("q"),
                1001 if answered => approval_resolved("a"),
                1002 if answered => elicitation_resolved("q"),
                _ => agent_chunk("x"),
            });
            record_projection(&store, "s", 1, events);
            let gate = CheckpointGate::default();
            let read = |agent: &str| {
                let agent = AgentName(agent.into());
                let (fold, _) = hydrate(&store, "s", agent, None, None, &gate);
                let state = fold.state;
                (
                    state.sidebar_status(),
                    state.pending_approvals.len(),
                    state.pending_elicitations.len(),
                )
            };
            let expected = if answered {
                (Status::Running, 0, 0)
            } else {
                (Status::Waiting, 1, 1)
            };
            assert_eq!(read("old"), expected);
            if !stale {
                store.delete_checkpoint("s");
            }
            let raced = std::thread::scope(|scope| {
                let (entered, release) = gate_retained_read(
                    &store,
                    "s",
                    RetainedReadStage::Through(CHECKPOINT_INTERVAL),
                );
                let reader = scope.spawn(|| read("current"));
                entered
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                let pairs = || seqs(&store.try_replay_through_on(None, "s", 996, 1002).unwrap());
                if answered {
                    assert_eq!(pairs(), [997, 998, 1001, 1002]);
                }
                store
                    .record("s", 1024, &agent_chunk("x"), &EventMetadata::history())
                    .unwrap();
                assert_eq!(pairs(), if answered { vec![] } else { vec![997, 998] });
                release.send(()).unwrap();
                reader.join().unwrap()
            });
            assert_eq!(store.load_checkpoint("s").unwrap().last_seq, 1023);
            let before = store.rows_read();
            let resumed = read("current");
            assert_eq!(store.rows_read() - before, 1);
            assert!(store.largest_read() <= CHECKPOINT_INTERVAL);
            assert_eq!([raced, resumed], [expected; 2]);
        }
    }

    #[test]
    fn full_history_seed_keeps_the_checkpoint_tail_across_a_session_clear() {
        use crate::acp::control_cache::{ControlStateCache, CHECKPOINT_INTERVAL};

        let store = EventStore::temporary_for_test(0).unwrap();
        let cache = ControlStateCache::new();
        let seed = || cache.seed(&store, "s", Default::default(), None).unwrap();
        record_projection(&store, "s", 1, [agent_chunk("x"), approval("a")]);
        assert_eq!(seed().state.pending_approvals.len(), 1);
        let checkpoint = store.load_checkpoint("s").unwrap().last_seq;
        let through = checkpoint + CHECKPOINT_INTERVAL;
        store
            .record(
                "s",
                checkpoint + 1,
                &agent_chunk("y"),
                &EventMetadata::history(),
            )
            .unwrap();
        record_projection(&store, "s", through + 1, [approval_resolved("a")]);

        let fold = std::thread::scope(|scope| {
            let (entered, release) =
                gate_retained_read(&store, "s", RetainedReadStage::Through(through));
            let reader = scope.spawn(seed);
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            store.delete_session("s");
            cache.forget("s");
            assert!(store.replay_from("s", 0).unwrap().is_empty());
            release.send(()).unwrap();
            reader.join().unwrap()
        });
        assert!(fold.state.pending_approvals.is_empty());
        assert_eq!(fold.last_seq, through + 1);
        assert!(store.load_checkpoint("s").is_none());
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
    thread_local! {
        /// Runs once between a page's bounds queries and its row scan.
        pub(super) static AFTER_BOUNDS: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static BOUNDED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
