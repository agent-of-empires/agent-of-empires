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
