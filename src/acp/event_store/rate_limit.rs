//! Qualified rate-limit parks and the durable redelivery budget.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::{decode_logged, logged, ControlKnowledge, EventStore};
use crate::acp::event_sender::{EventMetadata, EventScope};
use crate::acp::state::{Event, NativeEventContext, RateLimitInfo, StartupCause};
use crate::events;

#[derive(Debug, Clone, PartialEq)]
pub struct InterruptedPrompt {
    pub text: String,
    pub attachments: Vec<crate::daemon::PromptAttachmentRef>,
    pub sender: Option<crate::session::PendingTurnSender>,
}

/// The input a limit interrupted. A continuation is recorded as AoE's, so its sender is
/// the one of the prompt it repeats, or unknown when that prompt is gone. AoE's text for an
/// agent's own turn can equal an older prompt, so only the turn the limit stopped counts.
fn interrupted_prompt(
    conn: &Connection,
    session_id: &str,
    seq: u64,
) -> Result<ControlKnowledge<Option<InterruptedPrompt>>> {
    let Some((mut prompt, mut continues)) = sent_prompt(control_event(conn, session_id, seq)?)?
    else {
        return Ok(ControlKnowledge::Indeterminate);
    };
    let mut before = i64::try_from(seq)?;
    while continues {
        let earlier: Option<i64> = conn
            .query_row(
                "SELECT seq FROM acp_events WHERE session_id=?1 AND seq<?2
                 AND discriminant IN ('UserPromptSent','UserDiffCommentsPrompt')
                 ORDER BY seq DESC LIMIT 1",
                params![session_id, before],
                |row| row.get(0),
            )
            .optional()?;
        let Some(earlier) = earlier else { break };
        // Restarting a parked worker stops it again without a new quota report.
        let only_limited: bool = conn.query_row(
            "SELECT COALESCE(MIN(reason IN ('rate_limited', ?4)), 0)
                 AND COALESCE(MAX(quota) < MIN(stop), 1)
             FROM (SELECT json_extract(event_json, '$.Stopped.reason') AS reason,
                          IIF(discriminant='Stopped', seq, NULL) AS stop,
                          IIF(discriminant='RateLimit', seq, NULL) AS quota
                   FROM acp_events WHERE session_id=?1 AND seq>?2 AND seq<?3
                     AND discriminant IN ('Stopped','RateLimit'))",
            params![
                session_id,
                earlier,
                before,
                crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON
            ],
            |row| row.get(0),
        )?;
        if !only_limited {
            break;
        }
        before = earlier;
        match sent_prompt(control_event(conn, session_id, u64::try_from(earlier)?)?)? {
            Some((sent, again)) if sent.text == prompt.text => {
                (prompt.sender, continues) = (sent.sender, again);
            }
            _ => break,
        }
    }
    Ok(ControlKnowledge::Known(Some(prompt)))
}

/// A recorded input, and whether AoE sent it without naming a sender.
fn sent_prompt(event: Option<Event>) -> Result<Option<(InterruptedPrompt, bool)>> {
    use crate::daemon::PromptOrigin;
    use crate::session::PendingTurnSender;
    Ok(match event {
        Some(Event::UserPromptSent {
            text,
            attachments,
            origin_plugin,
            origin_session,
            origin,
            ..
        }) => {
            let sender = match (origin_plugin, origin_session, origin) {
                (Some(plugin_id), ..) => Some(PendingTurnSender::PluginMessage { plugin_id }),
                (None, _, PromptOrigin::Plugin) => Some(PendingTurnSender::Plugin),
                (None, Some(session_id), _) => Some(PendingTurnSender::Session { session_id }),
                (None, None, PromptOrigin::Dashboard | PromptOrigin::Tui | PromptOrigin::Cli) => {
                    Some(PendingTurnSender::User)
                }
                _ => None,
            };
            let continues = sender.is_none() && origin == PromptOrigin::Aoe;
            let prompt = InterruptedPrompt {
                text,
                attachments,
                sender,
            };
            Some((prompt, continues))
        }
        Some(Event::UserDiffCommentsPrompt {
            assembled_markdown, ..
        }) => Some((
            InterruptedPrompt {
                text: assembled_markdown,
                attachments: Vec::new(),
                sender: Some(PendingTurnSender::User),
            },
            false,
        )),
        None => None,
        _ => anyhow::bail!("interrupted prompt anchor does not identify an input"),
    })
}

pub const LEGACY_REPLAY_SKIPPED_NOTICE: &str = "legacy-quota-replay-skipped";
pub(crate) const LEGACY_QUOTA_RESTART_STOP: &str = "restart_legacy_quota";

/// A session parked on a provider rate limit.
#[derive(Debug, Clone)]
pub struct RateLimitPark {
    pub account: Option<String>,
    pub seq: u64,
    pub info: Option<RateLimitInfo>,
    pub recorded_at_ms: i64,
    /// When the park's reset was last reported (epoch ms): `recorded_at_ms`, or the earlier
    /// event an inherited reset was copied from.
    pub observed_at_ms: i64,
    /// The window an inherited reset was reported for; `None` when the park's reset is its own.
    pub inherited_window: Option<String>,
    /// The park survived migration, but its interrupted work was never attested.
    pub legacy_unqualified: bool,
    pub cap_reached: bool,
    pub last_resume_attempt_ms: Option<i64>,
    pub scheduled_wake_failures: i64,
    pub last_scheduled_wake_failure_ms: Option<i64>,
}

fn control_event(conn: &Connection, session_id: &str, seq: u64) -> Result<Option<Event>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT event_json FROM acp_events WHERE session_id=?1 AND seq=?2",
            params![session_id, i64::try_from(seq)?],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| {
        serde_json::from_str(&json)
            .with_context(|| format!("invalid ACP control event at {session_id}@{seq}"))
    })
    .transpose()
}

struct QuotaRecord {
    info: RateLimitInfo,
    provenance: ResetProvenance,
    account: Option<String>,
}
fn quota_at(conn: &Connection, session_id: &str, seq: u64) -> Result<Option<QuotaRecord>> {
    let record = conn
        .query_row(
            &format!(
                "SELECT event_json,
                        COALESCE(json_extract(event_json, '$.RateLimit.{INHERITED_OBSERVATION_KEY}'),
                                 created_at),
                        json_extract(event_json, '$.RateLimit.{INHERITED_WINDOW_KEY}'),json_extract(event_json,'$.RateLimit.{ACCOUNT_KEY}')
                 FROM acp_events WHERE session_id=?1 AND seq=?2"
            ),
            params![session_id, i64::try_from(seq)?],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    ResetProvenance {
                        observed_at_ms: row.get(1)?,
                        source_window: row.get(2)?,
                    },row.get(3)?,
                ))
            },
        )
        .optional()?;
    record
        .map(|(json, provenance, account)| {
            match serde_json::from_str(&json)
                .with_context(|| format!("invalid ACP quota event at {session_id}@{seq}"))?
            {
                Event::RateLimit { info } => Ok(QuotaRecord {
                    info,
                    provenance,
                    account,
                }),
                _ => anyhow::bail!("quota anchor does not identify a RateLimit event"),
            }
        })
        .transpose()
}

/// Key the sink adds to a `RateLimit` whose reset it copied from an earlier event: when that
/// reset was originally reported (epoch ms). Decoding ignores it.
pub(super) const INHERITED_OBSERVATION_KEY: &str = "inherited_observed_at_ms";

/// Key beside it naming the window the inherited reset was reported for. Decoding ignores it.
pub(super) const INHERITED_WINDOW_KEY: &str = "inherited_window";

/// Key the sink adds to a `RateLimit` naming the account (its config-root key) of the launch
/// that hit it. Decoding ignores it.
pub(super) const ACCOUNT_KEY: &str = "account";

/// Where the latest `RateLimit`'s reset came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetProvenance {
    /// When the reset was last reported (epoch ms): when the event was recorded, or for an
    /// inherited reset, when its source reported it.
    pub observed_at_ms: i64,
    /// The window an inherited reset was reported for, `None` for one the event carried itself.
    pub source_window: Option<String>,
}

impl EventStore {
    pub fn latest_rate_limit_event(
        &self,
        session_id: &str,
    ) -> Result<Option<(RateLimitInfo, i64)>> {
        self.with_control_snapshot(session_id, |conn, cursor| {
            let Some(quota) = cursor.projection.last_quota else {
                return Ok(None);
            };
            Ok(quota_at(conn, session_id, quota.seq)?
                .map(|record| (record.info, quota.created_at_ms)))
        })
    }

    /// Look up the latest qualified reset and its source in one control snapshot.
    pub fn latest_rate_limit_with_provenance(
        &self,
        session_id: &str,
    ) -> Result<Option<(RateLimitInfo, ResetProvenance)>> {
        self.with_control_snapshot(session_id, |conn, cursor| {
            match cursor.projection.last_quota {
                Some(quota) => Ok(quota_at(conn, session_id, quota.seq)?
                    .map(|record| (record.info, record.provenance))),
                None => Ok(None),
            }
        })
    }

    /// Read quota park knowledge and its exact projection frontier without loading payloads.
    pub fn rate_limit_park_snapshot(
        &self,
        session_id: &str,
    ) -> Result<(u64, ControlKnowledge<Option<bool>>)> {
        self.with_control_snapshot(session_id, |_, cursor| {
            let park = match cursor.projection.park {
                ControlKnowledge::Known(park) => {
                    ControlKnowledge::Known(park.map(|park| park.cap_reached))
                }
                ControlKnowledge::Indeterminate => ControlKnowledge::Indeterminate,
            };
            Ok((cursor.seq, park))
        })
    }

    pub fn rate_limit_park(
        &self,
        session_id: &str,
    ) -> Result<ControlKnowledge<Option<RateLimitPark>>> {
        self.with_control_snapshot(session_id, |conn, cursor| {
            Ok(match cursor.projection.park {
                ControlKnowledge::Known(Some(park)) => {
                    let quota = match park.quota {
                        Some(quota) => quota_at(conn, session_id, quota.seq)?,
                        None => None,
                    };
                    let (info, provenance, account) = match quota {
                        Some(q) => (Some(q.info), Some(q.provenance), q.account),
                        None => (None, None, None),
                    };
                    let (last_scheduled_wake_failure_ms, scheduled_wake_failures) =
                        conn.query_row(
                            "SELECT MAX(created_at), COUNT(*) FROM acp_events
                             WHERE session_id = ?1 AND seq > ?2
                               AND discriminant = 'AgentStartupError'
                               AND json_extract(event_json, '$.AgentStartupError.scheduled_wake') = 1
                               AND json_extract(qualification_json, '$.host_action') = 1",
                            params![session_id, i64::try_from(park.seq)?],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )?;
                    ControlKnowledge::Known(Some(RateLimitPark {
                        account,
                        seq: park.seq,
                        info,
                        recorded_at_ms: park.recorded_at_ms,
                        observed_at_ms: provenance
                            .as_ref()
                            .map_or(park.recorded_at_ms, |source| source.observed_at_ms),
                        inherited_window: provenance.and_then(|source| source.source_window),
                        legacy_unqualified: park.legacy_unqualified,
                        cap_reached: park.cap_reached,
                        last_resume_attempt_ms: park.last_resume_attempt_ms,
                        scheduled_wake_failures,
                        last_scheduled_wake_failure_ms,
                    }))
                }
                ControlKnowledge::Known(None) => ControlKnowledge::Known(None),
                ControlKnowledge::Indeterminate => ControlKnowledge::Indeterminate,
            })
        })
    }

    pub fn rate_limited_turn_prompt(
        &self,
        session_id: &str,
    ) -> Result<ControlKnowledge<Option<InterruptedPrompt>>> {
        self.with_control_snapshot(session_id, |conn, cursor| {
            match cursor.projection.interrupted_prompt {
                ControlKnowledge::Known(Some(seq)) => interrupted_prompt(conn, session_id, seq),
                ControlKnowledge::Known(None) => Ok(ControlKnowledge::Known(None)),
                ControlKnowledge::Indeterminate => Ok(ControlKnowledge::Indeterminate),
            }
        })
    }

    pub fn rate_limit_interrupted_agent_turn(
        &self,
        session_id: &str,
    ) -> Result<ControlKnowledge<bool>> {
        self.with_control_snapshot(session_id, |_, cursor| {
            Ok(cursor.projection.interrupted_agent)
        })
    }

    pub fn restart_rate_limit_interruption(
        &self,
        session_id: &str,
        park_seq: u64,
        context: NativeEventContext,
        generation: u64,
    ) -> Result<ControlKnowledge<(Option<InterruptedPrompt>, bool)>> {
        use ControlKnowledge::{Indeterminate, Known};
        self.with_control_snapshot(session_id, |conn, cursor| {
            let Known(Some(park)) = cursor.projection.park else {
                return Ok(Indeterminate);
            };
            if park.seq != park_seq {
                return Ok(Indeterminate);
            }
            if park.legacy_unqualified {
                return Ok(Known((None, false)));
            }
            let Known(prompt_seq) = cursor.projection.interrupted_prompt else {
                return Ok(Indeterminate);
            };
            let Known(agent_turn) = cursor.projection.interrupted_agent else {
                return Ok(Indeterminate);
            };
            let Some(quota) = park.quota else {
                return Ok(Indeterminate);
            };
            // A repaired idle park is host-owned, not tied to the retired worker.
            if park.repaired_idle {
                return Ok(Known((None, agent_turn)));
            }
            let anchor = quota.seq;
            if prompt_seq.is_some()
                && !matches!(cursor.projection.stopped_through, Known(seq) if seq >= anchor)
            {
                return Ok(Indeterminate);
            }
            let quota_metadata = conn
                .query_row(
                    "SELECT scope, qualification_json FROM acp_events
                     WHERE session_id = ?1 AND seq = ?2 AND discriminant = 'RateLimit'",
                    params![session_id, i64::try_from(anchor)?],
                    |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            let Some((scope, qualification)) = quota_metadata else {
                return Ok(Indeterminate);
            };
            let metadata = EventMetadata::decode_private(scope, qualification.as_deref())?;
            if !metadata.native_origin.is_some_and(|origin| {
                origin.context == context && origin.generation == generation
            }) {
                return Ok(Indeterminate);
            }
            // An assignment after the interrupted turn's terminal fences its input.
            let replaced: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM acp_events
                 WHERE session_id = ?1 AND discriminant = 'AcpSessionAssigned'
                   AND scope IN (?4, ?5) AND seq > MIN(?2, COALESCE((
                     SELECT MIN(seq) FROM acp_events
                     WHERE session_id = ?1 AND seq > ?3 AND discriminant = 'Stopped'
                       AND (scope IN (?4, ?5) OR json_extract(qualification_json, '$.host_action') = 1)
                   ), ?2)))",
                params![
                    session_id,
                    i64::try_from(anchor)?,
                    i64::try_from(prompt_seq.unwrap_or(anchor))?,
                    EventScope::SessionCurrent as i64,
                    EventScope::OperationCurrent as i64,
                ],
                |row| row.get(0),
            )?;
            if replaced {
                return Ok(Known((None, false)));
            }
            let prompt = match prompt_seq {
                Some(seq) => match interrupted_prompt(conn, session_id, seq)? {
                    Known(prompt) => prompt,
                    Indeterminate => return Ok(Indeterminate),
                },
                None => None,
            };
            Ok(Known((prompt, agent_turn)))
        })
    }

    pub fn rate_limit_cap_frontier(
        &self,
        session_id: &str,
        park_seq: u64,
        max_redeliveries: i64,
    ) -> Result<Option<u64>> {
        self.with_control_snapshot(session_id, |_, cursor| {
            use ControlKnowledge::Known;
            Ok(matches!(
                (cursor.projection.park, cursor.projection.budget),
                (Known(Some(park)), Known(budget))
                    if park.seq == park_seq && !park.cap_reached && budget.spent >= max_redeliveries
            )
            .then_some(cursor.seq))
        })
    }

    pub fn rate_limit_redelivery_streak(&self, session_id: &str) -> Result<ControlKnowledge<i64>> {
        self.with_control_snapshot(session_id, |_, cursor| {
            Ok(match cursor.projection.budget {
                ControlKnowledge::Known(budget) => ControlKnowledge::Known(budget.spent),
                ControlKnowledge::Indeterminate => ControlKnowledge::Indeterminate,
            })
        })
    }

    /// The newest startup error, its recorded time (epoch ms) and its cause, unless a session
    /// assignment followed it: an assigned worker got past login.
    pub fn unassigned_startup_error(
        &self,
        session_id: &str,
    ) -> Option<(String, i64, Option<StartupCause>)> {
        self.read_unassigned_startup_error(session_id).flatten()
    }

    /// The session's container is gone and nothing has started it since: automatic restarts
    /// wait for an explicit start. `None` when the log can't be read.
    pub fn logged_missing_container(&self, session_id: &str) -> Option<bool> {
        Some(matches!(
            self.read_unassigned_startup_error(session_id)?,
            Some((_, _, Some(StartupCause::ContainerMissing)))
        ))
    }

    /// `None` when the read fails; `Some(None)` when there is no unassigned startup error.
    fn read_unassigned_startup_error(
        &self,
        session_id: &str,
    ) -> Option<Option<(String, i64, Option<StartupCause>)>> {
        let row: Option<(String, i64, bool)> = logged(
            self.conn()
                .query_row(
                    "SELECT event_json, created_at, EXISTS(
                         SELECT 1 FROM acp_events a
                         WHERE a.session_id = ?1 AND a.seq > e.seq
                           AND a.discriminant = 'AcpSessionAssigned')
                     FROM acp_events e
                     WHERE e.session_id = ?1 AND e.discriminant = 'AgentStartupError'
                     ORDER BY e.seq DESC LIMIT 1",
                    params![session_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
            "unassigned_startup_error",
            session_id,
        )?;
        let Some((json, created_at, false)) = row else {
            return Some(None);
        };
        match decode_logged(&json, session_id, "unassigned_startup_error")? {
            Event::AgentStartupError { message, cause, .. } => {
                Some(Some((message, created_at, cause)))
            }
            _ => None,
        }
    }
}

pub(super) fn preserve_legacy_budgets(
    conn: &rusqlite::Transaction<'_>,
    schema: &events::Schema,
) -> Result<()> {
    let table = schema.rate_limit_budgets_table();
    let mut existing = conn.prepare(&format!("SELECT session_id, spent, armed FROM {table}"))?;
    let mut rows = existing.query([])?;
    while let Some(row) = rows.next()? {
        let _: String = row.get(0)?;
        let spent: i64 = row.get(1)?;
        let armed: i64 = row.get(2)?;
        anyhow::ensure!(
            spent >= 0 && matches!(armed, 0 | 1),
            "invalid durable rate-limit budget"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
    use crate::time::Timestamp;
    use ControlKnowledge::{Indeterminate, Known};

    fn rate_limit_event(secs_until_reset: i64) -> Event {
        Event::RateLimit {
            info: RateLimitInfo {
                status: "usage limit reached".into(),
                resets_at: Some(
                    Timestamp::now() + crate::time::Duration::seconds(secs_until_reset),
                ),
                kind: "rate_limit".into(),
            },
        }
    }

    fn resume(manual: bool) -> Event {
        Event::RateLimitAutoResumed {
            resets_at: Timestamp::now(),
            manual,
        }
    }

    #[test]
    fn only_a_host_notice_releases_a_migrated_park() {
        let (_tmp, store) = open_store(0);
        let id = "migrated";
        record_from(&store, id, 1, [rate_limit_event(0)]);
        store
            .test_conn()
            .execute(
                "UPDATE acp_events SET scope=?2, qualification_json=NULL WHERE session_id=?1",
                params![id, EventScope::LegacyUnqualified as i64],
            )
            .unwrap();
        store.control_cache.forget(id);

        let restart_stop = stopped(LEGACY_QUOTA_RESTART_STOP);
        store
            .record(id, 2, &restart_stop, &EventMetadata::host(&restart_stop))
            .unwrap();
        let notice = Event::SessionNotice {
            key: Some(LEGACY_REPLAY_SKIPPED_NOTICE.into()),
            severity: "warning".into(),
            title: "Interrupted message was not sent again".into(),
            description: None,
        };
        store
            .record(id, 3, &notice, &EventMetadata::history())
            .unwrap();
        store.control_cache.forget(id);
        assert_eq!(
            store.rate_limit_park_snapshot(id).unwrap(),
            (3, Known(Some(false)))
        );

        store
            .record(id, 4, &notice, &EventMetadata::host(&notice))
            .unwrap();
        store.control_cache.forget(id);
        assert_eq!(
            store.rate_limit_park_snapshot(id).unwrap(),
            (4, Known(None))
        );
        assert_eq!(store.rate_limit_redelivery_streak(id).unwrap(), Known(0));

        store
            .record(id, 5, &restart_stop, &EventMetadata::host(&restart_stop))
            .unwrap();
        assert_eq!(
            store.rate_limit_park_snapshot(id).unwrap(),
            (5, Known(None))
        );
    }

    #[test]
    fn checked_rate_limit_queries_distinguish_bad_history_from_no_park() {
        let (_tmp, store) = open_store(0);
        let id = "checked";
        assert!(matches!(store.rate_limit_park(id).unwrap(), Known(None)));
        assert_eq!(store.rate_limited_turn_prompt(id).unwrap(), Known(None));
        assert_eq!(
            store.rate_limit_interrupted_agent_turn(id).unwrap(),
            Known(false)
        );

        record_projection(
            &store,
            id,
            1,
            [
                user_prompt("interrupted"),
                Event::ThinkingStarted,
                rate_limit_event(0),
                stopped("rate_limited"),
            ],
        );
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json = 'invalid' WHERE session_id = ?1 AND seq = 4",
                [id],
            )
            .unwrap();
        store.control_cache.forget(id);
        assert!(store.rate_limit_park(id).is_err());
        assert!(store.rate_limited_turn_prompt(id).is_err());
        assert!(store.rate_limit_interrupted_agent_turn(id).is_err());
    }

    #[test]
    fn restart_replay_fences_a_terminal_followed_by_assignment() {
        let (_tmp, store) = open_store(0);
        let id = "restart-current-park";
        record_projection(
            &store,
            id,
            1,
            [
                user_prompt("old"),
                Event::ThinkingStarted,
                rate_limit_event(0),
                stopped("rate_limited"),
            ],
        );
        let (scope, json): (i64, String) = store
            .conn()
            .query_row(
                "SELECT scope, qualification_json FROM acp_events WHERE session_id = ?1 AND seq = 3",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let origin = EventMetadata::decode_private(scope, Some(&json))
            .unwrap()
            .native_origin
            .unwrap();
        let read = |park, generation| {
            store
                .restart_rate_limit_interruption(id, park, origin.context, generation)
                .unwrap()
        };
        assert_eq!(
            read(3, origin.generation),
            Known((
                Some(InterruptedPrompt {
                    text: "old".into(),
                    attachments: vec![],
                    sender: None,
                }),
                false
            ))
        );
        assert_eq!(read(4, origin.generation), Indeterminate);
        assert_eq!(read(3, origin.generation + 1), Indeterminate);

        let assignment = Event::AcpSessionAssigned {
            acp_session_id: "native".into(),
            connection_ready: true,
            native_subject: None,
        };
        record_from(&store, id, 5, [assignment.clone()]);
        assert!(matches!(
            read(3, origin.generation),
            Known((Some(_), false))
        ));
        store
            .record(
                id,
                6,
                &assignment,
                &EventMetadata {
                    scope: EventScope::SessionCurrent,
                    native_origin: Some(origin),
                    ..EventMetadata::history()
                },
            )
            .unwrap();
        assert_eq!(read(3, origin.generation), Known((None, false)));
    }

    #[test]
    fn quota_snapshot_tracks_canonical_park_frontier_across_history_and_reopen() {
        let (tmp, store) = open_store(0);
        assert_eq!(
            store.rate_limit_park_snapshot("s").unwrap(),
            (0, Known(None))
        );
        record_projection(
            &store,
            "s",
            1,
            [Event::ThinkingStarted, rate_limit_event(60)],
        );
        assert_eq!(
            store.rate_limit_park_snapshot("s").unwrap(),
            (2, Known(Some(false)))
        );
        record_from(
            &store,
            "s",
            3,
            [
                stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON),
                user_prompt("historical input"),
                resume(false),
            ],
        );
        assert_eq!(
            store.rate_limit_park_snapshot("s").unwrap(),
            (5, Known(Some(false)))
        );
        record_projection(
            &store,
            "s",
            6,
            [stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON)],
        );
        assert_eq!(
            store.rate_limit_park_snapshot("s").unwrap(),
            (6, Known(Some(true)))
        );
        drop(store);
        let cold = EventStore::open(&tmp.path().join("acp.db"), 0, Default::default()).unwrap();
        assert_eq!(
            cold.rate_limit_park_snapshot("s").unwrap(),
            (6, Known(Some(true)))
        );
        record_projection(&cold, "s", 7, [user_prompt("new explicit input")]);
        assert_eq!(
            cold.rate_limit_park_snapshot("s").unwrap(),
            (7, Known(None))
        );

        record_from(&cold, "legacy", 1, [stopped("rate_limited")]);
        cold.control_cache.forget("legacy");
        assert_eq!(
            cold.rate_limit_park_snapshot("legacy").unwrap(),
            (1, Indeterminate)
        );
    }

    #[test]
    fn qualified_parks_preserve_limit_and_resume_attempt_until_host_boundary() {
        for (tail, parked, cap, attempted) in [
            (vec![], true, false, false),
            (vec![resume(false)], true, false, true),
            (
                vec![
                    resume(true),
                    Event::AcpSessionAssigned {
                        acp_session_id: "read-only".into(),
                        connection_ready: false,
                        native_subject: None,
                    },
                ],
                true,
                false,
                true,
            ),
            (
                vec![stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON)],
                true,
                true,
                false,
            ),
            (vec![user_prompt("next")], false, false, false),
            (vec![Event::SessionCleared], false, false, false),
            (vec![stopped("user_stopped")], false, false, false),
            (
                vec![Event::AgentSwitched {
                    from: "claude".into(),
                    to: "codex".into(),
                    reason: "explicit".into(),
                }],
                false,
                false,
                false,
            ),
        ] {
            let (_tmp, store) = open_store(0);
            // Admission is stored SDK metadata, not Native establishment.
            record_projection(
                &store,
                "s",
                1,
                [Event::ThinkingStarted, rate_limit_event(60)],
            );
            record_projection(&store, "s", 3, tail);
            match store.rate_limit_park("s").unwrap() {
                Known(Some(park)) if parked => {
                    assert_eq!(park.cap_reached, cap);
                    assert!(park.info.is_some());
                    assert_eq!(park.last_resume_attempt_ms.is_some(), attempted);
                }
                Known(None) if !parked => {}
                actual => panic!("unexpected park: {actual:?}"),
            }
        }
        let (_tmp, store) = open_store(0);
        let cap = stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON);
        store
            .record(
                "s",
                1,
                &cap,
                &crate::acp::event_sender::EventMetadata::host(&cap),
            )
            .unwrap();
        let Known(Some(park)) = store.rate_limit_park("s").unwrap() else {
            panic!("cap park");
        };
        assert!(park.cap_reached && park.info.is_none());
    }

    #[test]
    fn interrupted_input_preserves_attachments_and_diff_comments() {
        let attachment = crate::daemon::PromptAttachmentRef {
            id: "att-1".into(),
            kind: crate::daemon::PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: Some("shot.png".into()),
            size: 42,
        };
        for (input, text, attachments) in [
            (user_prompt("plain"), "plain", vec![]),
            (
                Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    prompt_id: None,
                    text: "image".into(),
                    attachments: vec![attachment.clone()],
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
                "image",
                vec![attachment],
            ),
            (
                Event::UserDiffCommentsPrompt {
                    intro: String::new(),
                    outro: String::new(),
                    is_multi_repo: false,
                    comments: vec![],
                    assembled_markdown: "review notes".into(),
                },
                "review notes",
                vec![],
            ),
        ] {
            let (_tmp, store) = open_store(0);
            record_projection(
                &store,
                "s",
                1,
                [
                    input,
                    Event::ThinkingStarted,
                    rate_limit_event(60),
                    stopped("rate_limited"),
                ],
            );
            let Known(Some(got)) = store.rate_limited_turn_prompt("s").unwrap() else {
                panic!("expected Known(Some(_))");
            };
            assert_eq!((got.text, got.attachments), (text.to_owned(), attachments));
            assert_eq!(
                store.rate_limit_interrupted_agent_turn("s").unwrap(),
                Known(false)
            );
        }
    }

    #[test]
    fn a_twice_limited_prompt_keeps_its_first_sender() {
        use crate::daemon::PromptOrigin::{Aoe, Dashboard, Plugin, Unknown};
        use crate::session::PendingTurnSender;
        let sent = |text: &str, from| Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: text.into(),
            attachments: Vec::new(),
            synthesized: from == Aoe,
            origin_plugin: None,
            origin_session: None,
            origin: from,
        };
        let limited = || vec![rate_limit_event(60), stopped("rate_limited")];
        let twice = || [limited(), vec![Event::ThinkingStarted], limited()].concat();
        let restarted = || [limited(), vec![stopped("rate_limited")]].concat();
        let own_turn = || [vec![stopped("prompt_complete")], limited()].concat();
        let user = Some(PendingTurnSender::User);
        for (first, ending, second, expected) in [
            (("go", Dashboard), limited(), ("go", Aoe), user.clone()),
            (("go", Dashboard), restarted(), ("go", Aoe), user),
            // The limit stopped the agent's own turn, not the prompt's.
            (("go", Dashboard), own_turn(), ("go", Aoe), None),
            (("go", Dashboard), twice(), ("go", Aoe), None),
            (
                ("go", Plugin),
                limited(),
                ("go", Aoe),
                Some(PendingTurnSender::Plugin),
            ),
            (("go", Unknown), limited(), ("go", Aoe), None),
            (("other", Dashboard), limited(), ("go", Aoe), None),
            (("go", Dashboard), limited(), ("go", Unknown), None),
        ] {
            let (_tmp, store) = open_store(0);
            let case = format!("{first:?}, {ending:?}, {second:?}");
            let events = [(first, ending), (second, limited()), (second, limited())]
                .into_iter()
                .flat_map(|((text, from), ending)| {
                    [vec![sent(text, from), Event::ThinkingStarted], ending].concat()
                });
            record_projection(&store, "s", 1, events);
            let Known(Some(got)) = store.rate_limited_turn_prompt("s").unwrap() else {
                panic!("{case}: no interrupted prompt");
            };
            assert_eq!(got.sender, expected, "{case}");
        }
    }

    #[test]
    fn qualified_quota_can_identify_unprompted_work_before_the_stop() {
        let (_tmp, store) = open_store(0);
        record_projection(
            &store,
            "s",
            1,
            [
                user_prompt("completed"),
                Event::ThinkingStarted,
                stopped("end_turn"),
                Event::ThinkingStarted,
                agent_chunk("working"),
                rate_limit_event(60),
            ],
        );
        assert_eq!(
            store.rate_limit_interrupted_agent_turn("s").unwrap(),
            Known(true)
        );
        assert_eq!(store.has_in_flight_turn("s").unwrap(), Known(true));
        record_projection(&store, "s", 7, [stopped("end_turn")]);
        assert_eq!(
            store.rate_limit_interrupted_agent_turn("s").unwrap(),
            Known(false)
        );
    }

    #[test]
    fn latest_quota_is_result_option_and_preserves_recording_time() {
        let (_tmp, store) = open_store(0);
        let before = Timestamp::now().as_millis();
        let latest = rate_limit_event(120);
        let Event::RateLimit { info: expected } = &latest else {
            unreachable!()
        };
        let expected_resets = expected.resets_at;
        record_projection(
            &store,
            "s",
            1,
            [
                Event::ThinkingStarted,
                rate_limit_event(60),
                stopped("rate_limited"),
                Event::ThinkingStarted,
                latest,
            ],
        );
        let after = Timestamp::now().as_millis();
        let (info, at) = store
            .latest_rate_limit_event("s")
            .unwrap()
            .expect("stored quota");
        assert_eq!(info.resets_at, expected_resets);
        assert!((before..=after).contains(&at));
        assert!(store.latest_rate_limit_event("missing").unwrap().is_none());
    }

    #[test]
    fn inherited_reset_reads_the_qualified_quota_anchor() {
        use crate::acp::event_sender::EventMetadata;
        use crate::acp::protocol::{
            AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };
        let (_tmp, store) = open_store(0);
        record_projection(&store, "s", 1, [Event::ThinkingStarted]);
        let mut metadata = store.replay_from("s", 0).unwrap().pop().unwrap().metadata;
        metadata.operation.as_mut().unwrap().outcome = Some(AcpOriginalRequestResult::Failed);
        metadata.prompt_observation = Some(AcpPromptObservation::Written {
            window_id: AcpPromptWindowId::new(),
        });
        let quota = rate_limit_event(120);
        let inherited_at = Timestamp::now().as_millis() - 60_000;
        store
            .record_inherited_rate_limit("s", 2, &quota, &metadata, inherited_at, "rate_limit")
            .unwrap();
        store
            .record("s", 3, &rate_limit_event(240), &EventMetadata::history())
            .unwrap();
        store.control_cache.forget("s");

        let (info, source) = store
            .latest_rate_limit_with_provenance("s")
            .unwrap()
            .unwrap();
        let Known(Some(park)) = store.rate_limit_park("s").unwrap() else {
            panic!("qualified quota park survives historical output");
        };
        assert_eq!(park.info.unwrap().resets_at, info.resets_at);
        assert_eq!(park.observed_at_ms, inherited_at);
        assert_eq!(park.inherited_window.as_deref(), Some("rate_limit"));
        assert_eq!(source.observed_at_ms, inherited_at);
        assert_eq!(source.source_window, park.inherited_window);
    }

    #[test]
    fn interrupted_agent_requires_work_in_admitted_unprompted_operation() {
        for (prefix, work, expected) in [
            (vec![], true, true),
            (vec![], false, false),
            (vec![user_prompt("work")], true, false),
            (
                vec![
                    user_prompt("old"),
                    Event::ThinkingStarted,
                    stopped("prompt_complete"),
                    Event::SessionCleared,
                ],
                true,
                true,
            ),
            (
                vec![
                    Event::ThinkingStarted,
                    agent_chunk("old"),
                    stopped("agent_idle"),
                ],
                false,
                false,
            ),
        ] {
            let (_tmp, store) = open_store(0);
            let mut events = prefix;
            events.push(Event::ThinkingStarted);
            if work {
                events.push(agent_chunk("new"));
            }
            events.extend([rate_limit_event(0), stopped("rate_limited")]);
            record_projection(&store, "s", 1, events);
            assert_eq!(
                store.rate_limit_interrupted_agent_turn("s").unwrap(),
                Known(expected)
            );
        }
    }

    #[test]
    fn durable_budget_survives_retention_and_missing_budget_never_uses_history_arithmetic() {
        for cap in [0, 1, 3] {
            for durable in [None, Some((7, 1, 1)), Some((4, 1, 0))] {
                let (tmp, store) = open_store(cap);
                record_from(
                    &store,
                    "s",
                    1,
                    [
                        user_prompt("historical"),
                        resume(false),
                        user_prompt("historical redelivery"),
                        stopped("prompt_complete"),
                    ],
                );
                {
                    let conn = store.conn();
                    conn.execute(
                        "DELETE FROM acp_rate_limit_budgets WHERE session_id='s'",
                        [],
                    )
                    .unwrap();
                    if let Some((spent, armed, known)) = durable {
                        conn.execute(
                            "INSERT INTO acp_rate_limit_budgets VALUES('s',?1,?2,?3)",
                            params![spent, armed, known],
                        )
                        .unwrap();
                    }
                }
                store.control_cache.forget("s");
                let expected = match durable {
                    Some((spent, _, 1)) => Known(spent),
                    _ => Indeterminate,
                };
                assert_eq!(store.rate_limit_redelivery_streak("s").unwrap(), expected);
                drop(store);
                let cold =
                    EventStore::open(&tmp.path().join("acp.db"), cap, Default::default()).unwrap();
                assert_eq!(cold.rate_limit_redelivery_streak("s").unwrap(), expected);
                // An explicit input neither seeds a lost budget nor spends a historical resume.
                let input = user_prompt("new explicit input");
                cold.record(
                    "s",
                    5,
                    &input,
                    &crate::acp::event_sender::EventMetadata::host(&input),
                )
                .unwrap();
                let expected = match durable {
                    Some((spent, 1, 1)) => Known(spent + 1),
                    _ => expected,
                };
                assert_eq!(cold.rate_limit_redelivery_streak("s").unwrap(), expected);
                record_projection(&cold, "s", 6, [Event::ThinkingStarted]);
                assert_eq!(cold.rate_limit_redelivery_streak("s").unwrap(), expected);
            }
        }
    }

    #[test]
    fn stored_sdk_retry_budget_arms_spends_disarms_and_resets() {
        for (tail, expected) in [
            (vec![resume(false)], 0),
            (vec![resume(false), user_prompt("retry")], 1),
            (vec![resume(true), user_prompt("manual retry")], 0),
            (
                vec![
                    resume(false),
                    Event::startup_error("spawn failed"),
                    user_prompt("later explicit"),
                ],
                0,
            ),
            (
                vec![
                    resume(false),
                    user_prompt("retry"),
                    stopped("prompt_complete"),
                ],
                0,
            ),
            (
                vec![
                    resume(false),
                    user_prompt("retry"),
                    Event::AgentSwitched {
                        from: "claude".into(),
                        to: "codex".into(),
                        reason: "explicit".into(),
                    },
                ],
                0,
            ),
        ] {
            let (_tmp, store) = open_store(0);
            let mut events = vec![
                user_prompt("original"),
                Event::ThinkingStarted,
                rate_limit_event(0),
                stopped("rate_limited"),
            ];
            events.extend(tail);
            record_projection(&store, "s", 1, events);
            assert_eq!(
                store.rate_limit_redelivery_streak("s").unwrap(),
                Known(expected)
            );
        }
    }

    #[test]
    fn historical_controls_cannot_park_interrupt_or_rearm_budget() {
        let (_tmp, store) = open_store(0);
        record_from(
            &store,
            "s",
            1,
            [
                user_prompt("old"),
                Event::ThinkingStarted,
                agent_chunk("old work"),
                rate_limit_event(0),
                stopped("rate_limited"),
                resume(false),
            ],
        );
        assert!(matches!(store.rate_limit_park("s").unwrap(), Known(None)));
        assert_eq!(store.rate_limited_turn_prompt("s").unwrap(), Known(None));
        assert_eq!(
            store.rate_limit_interrupted_agent_turn("s").unwrap(),
            Known(false)
        );
        assert_eq!(store.rate_limit_redelivery_streak("s").unwrap(), Known(0));
        assert!(store.latest_rate_limit_event("s").unwrap().is_none());
    }

    #[test]
    fn quota_payload_and_projection_storage_errors_are_results() {
        let (_tmp, store) = open_store(0);
        record_projection(
            &store,
            "s",
            1,
            [Event::ThinkingStarted, rate_limit_event(0)],
        );
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json='not json' WHERE session_id='s' AND seq=2",
                [],
            )
            .unwrap();
        // Keep the cached anchor, then require payload reads to report corruption.
        assert!(store.latest_rate_limit_event("s").is_err());
        assert!(store.rate_limit_park("s").is_err());
        store.control_cache.forget("s");
        assert!(store.rate_limit_redelivery_streak("s").is_err());
        assert!(store.rate_limited_turn_prompt("s").is_err());
        assert!(store.rate_limit_interrupted_agent_turn("s").is_err());
    }
}
