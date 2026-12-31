//! First producer reports survive independently of the capped Recent display.

use crate::events::Schema;

/// Shared by the hold query and retention. Only explicit, current producer reports
/// count. A new accepted start, not a history replay, permits another first report.
pub(super) fn first_reports(schema: &Schema) -> String {
    format!(
        "WITH reports AS (
             SELECT f.seq, f.created_at,
                    json_extract(f.event_json, '$.WorkflowRunFinished.run_id') AS run_id,
                    json_extract(f.qualification_json, '$.native_origin.owner') AS owner,
                    (SELECT MAX(s.seq) FROM {events} s
                     WHERE s.session_id = ?1 AND s.discriminant = 'WorkflowRunStarted'
                       AND s.scope IN (2, 3) AND s.seq < f.seq
                       AND json_extract(s.event_json, '$.WorkflowRunStarted.run_id') =
                           json_extract(f.event_json, '$.WorkflowRunFinished.run_id')
                       AND json_extract(s.qualification_json, '$.native_origin.owner')
                           IS json_extract(f.qualification_json, '$.native_origin.owner')) AS start_seq
             FROM {events} f
             WHERE f.session_id = ?1 AND f.discriminant = 'WorkflowRunFinished'
               AND f.scope IN (2, 3)
               AND json_type(f.event_json, '$.WorkflowRunFinished.inferred') = 'false'
         ), first_reports AS (
             SELECT r.* FROM reports r
             WHERE NOT EXISTS (
                 SELECT 1 FROM reports p
                 WHERE p.run_id = r.run_id AND p.owner IS r.owner
                   AND p.start_seq IS r.start_seq AND p.seq < r.seq)
         )",
        events = schema.events_table()
    )
}
