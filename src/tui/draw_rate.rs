//! Draws-per-second probe: one `tui.perf` debug event per second while draws happen.

use std::sync::Mutex;
use std::time::{Duration, Instant};

static WINDOW: Mutex<Option<(Instant, u32)>> = Mutex::new(None);

pub(crate) fn note_draw() {
    if !tracing::enabled!(target: "tui.perf", tracing::Level::DEBUG) {
        return;
    }
    let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let (start, count) = window.get_or_insert((now, 0));
    *count += 1;
    let elapsed = now.duration_since(*start);
    if elapsed >= Duration::from_secs(1) {
        tracing::debug!(
            target: "tui.perf",
            draws = *count,
            per_second = f64::from(*count) / elapsed.as_secs_f64(),
            "tui draws"
        );
        *window = Some((now, 0));
    }
}
