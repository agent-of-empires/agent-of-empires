//! Counts event-store connection acquisitions by call site and reports a 60-second window.
//!
//! `pooled_read` and `shared_read_conn` count read acquisitions; `writer_conn` also counts writes.
//! Replay methods preserve their caller location. Other reads report the store-internal site that
//! acquired the connection. Counts show acquisition frequency, not query size or read syscalls.

use std::collections::HashMap;
use std::panic::Location;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

/// Sites logged per window; the rest are summed into the window total.
const LOGGED_SITES: usize = 20;

type Site = (&'static str, &'static str, u32);

#[derive(Default)]
struct ReadStats {
    counts: Mutex<HashMap<Site, u64>>,
}

impl ReadStats {
    fn record(&self, kind: &'static str, at: &'static Location<'static>) {
        let mut counts = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        *counts.entry((kind, at.file(), at.line())).or_insert(0) += 1;
    }

    /// Counts so far, most frequent first, leaving them in place.
    #[cfg(test)]
    fn snapshot(&self) -> Vec<(Site, u64)> {
        let counts = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        Self::sorted(counts.iter().map(|(site, n)| (*site, *n)).collect())
    }

    /// Counts since the last call, most frequent first.
    fn take(&self) -> (Vec<(Site, u64)>, Instant) {
        let mut counts = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        let rows = Self::sorted(std::mem::take(&mut *counts).into_iter().collect());
        (rows, Instant::now())
    }

    fn sorted(mut rows: Vec<(Site, u64)>) -> Vec<(Site, u64)> {
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        rows
    }
}

static GLOBAL: LazyLock<ReadStats> = LazyLock::new(ReadStats::default);

fn start_window(stats: &ReadStats) -> Instant {
    stats.take().1
}

/// Count one acquisition of kind `kind` at the caller's call site.
#[track_caller]
pub(super) fn record(kind: &'static str) {
    GLOBAL.record(kind, Location::caller());
}

fn log_window(stats: &ReadStats, started_at: Instant) -> Instant {
    let (rows, ended_at) = stats.take();
    if rows.is_empty() {
        return ended_at;
    }
    let total: u64 = rows.iter().map(|(_, n)| n).sum();
    tracing::info!(
        target: "acp.event_store",
        window_s = ended_at.duration_since(started_at).as_secs_f64(),
        total,
        sites = rows.len(),
        "read_stats window"
    );
    for ((kind, file, line), calls) in rows.into_iter().take(LOGGED_SITES) {
        tracing::debug!(
            target: "acp.event_store",
            kind,
            site = %format_args!("{file}:{line}"),
            calls,
            "read_stats site"
        );
    }
    ended_at
}

/// Log the window's counts every `period` until `shutdown`.
pub(crate) async fn report_every(period: Duration, shutdown: CancellationToken) {
    let mut window_started = start_window(&GLOBAL);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(period) => {}
        }
        window_started = log_window(&GLOBAL, window_started);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn hit(stats: &ReadStats, kind: &'static str) {
        stats.record(kind, Location::caller());
    }

    #[test]
    fn counts_per_call_site_most_frequent_first_and_resets_on_take() {
        let stats = ReadStats::default();
        let busy = line!() + 1;
        let call_busy = |s: &ReadStats| hit(s, "read");
        let quiet = line!() + 1;
        let call_quiet = |s: &ReadStats| hit(s, "writer_conn");
        for _ in 0..3 {
            call_busy(&stats);
        }
        call_quiet(&stats);

        let rows = stats.snapshot();
        assert_eq!(
            rows.iter()
                .map(|((k, _, l), n)| (*k, *l, *n))
                .collect::<Vec<_>>(),
            [("read", busy, 3), ("writer_conn", quiet, 1)]
        );
        assert_eq!(stats.take().0.len(), 2);
        assert!(stats.take().0.is_empty(), "a window starts empty");
    }

    #[test]
    fn starting_a_window_discards_preexisting_counts() {
        let stats = ReadStats::default();
        stats.record("before", Location::caller());
        let started_at = start_window(&stats);
        stats.record("after", Location::caller());

        let (rows, ended_at) = stats.take();
        assert_eq!(
            rows.iter()
                .map(|((kind, _, _), _)| *kind)
                .collect::<Vec<_>>(),
            ["after"]
        );
        assert!(ended_at >= started_at);
    }

    #[test]
    fn a_replay_is_counted_at_the_line_that_called_it() {
        let (_tmp, store) = super::super::test_support::open_store(1000);
        let called_at = line!() + 1;
        let _ = store.replay_from("s-1", 0);

        let hit = GLOBAL
            .snapshot()
            .into_iter()
            .find(|((kind, file, line), _)| {
                *kind == "pooled_read" && file.ends_with("read_stats.rs") && *line == called_at
            });
        assert!(
            hit.is_some(),
            "the replay is attributed to its caller, not to replay.rs"
        );
    }

    #[test]
    fn writer_fallback_is_counted_once_as_a_writer_connection() {
        let (_tmp, mut store) = super::super::test_support::open_store(1000);
        store.read_conn = None;
        let called_at = line!() + 1;
        let _reader = store.reader();

        let calls: Vec<_> = GLOBAL
            .snapshot()
            .into_iter()
            .filter(|((_, file, line), _)| file.ends_with("read_stats.rs") && *line == called_at)
            .map(|((kind, _, _), count)| (kind, count))
            .collect();
        assert_eq!(calls, [("writer_conn", 1)]);
    }

    #[test]
    fn shared_reader_fallback_is_counted_once_as_a_writer_connection() {
        let (_tmp, mut store) = super::super::test_support::open_store(1000);
        store.read_conn = None;
        let called_at = line!() + 1;
        let _conn = store.read_conn();

        let calls: Vec<_> = GLOBAL
            .snapshot()
            .into_iter()
            .filter(|((_, file, line), _)| file.ends_with("read_stats.rs") && *line == called_at)
            .map(|((kind, _, _), count)| (kind, count))
            .collect();
        assert_eq!(calls, [("writer_conn", 1)]);
    }

    #[test]
    fn backward_replay_is_counted_at_the_call_site() {
        let (_tmp, store) = super::super::test_support::open_store(1000);
        let called_at = line!() + 1;
        let _ = store.replay_page_before("s-1", 1, Some(10));

        let hit = GLOBAL
            .snapshot()
            .into_iter()
            .find(|((kind, file, line), _)| {
                *kind == "pooled_read" && file.ends_with("read_stats.rs") && *line == called_at
            });
        assert!(
            hit.is_some(),
            "backward replay is attributed to its caller, not replay.rs"
        );
    }

    #[test]
    fn head_and_last_switch_is_counted_at_the_call_site() {
        let (_tmp, store) = super::super::test_support::open_store(1000);
        let called_at = line!() + 1;
        let _ = store.try_head_and_last_switch("s-1", 0).unwrap();

        let hit = GLOBAL
            .snapshot()
            .into_iter()
            .find(|((kind, file, line), _)| {
                *kind == "pooled_read" && file.ends_with("read_stats.rs") && *line == called_at
            });
        assert!(
            hit.is_some(),
            "head and last-switch reads are attributed to their caller"
        );
    }
}
