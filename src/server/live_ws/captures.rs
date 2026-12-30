//! Share only overlapping unobserved snapshots, never a completed sample.

use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Instant;

use tokio::sync::OnceCell;

use crate::session::LegacyToolObservation;
use crate::tmux::WindowCapture;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    name: Arc<str>,
    lines: usize,
    target: Arc<LegacyToolObservation>,
}

impl Key {
    fn new(
        name: &Arc<str>,
        lines: usize,
        bound: Option<&Arc<LegacyToolObservation>>,
        share: bool,
    ) -> Option<Self> {
        if !share {
            return None;
        }
        let target = bound?.clone();
        Some(Self {
            name: name.clone(),
            lines,
            target,
        })
    }
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub result: Result<Arc<WindowCapture>, Arc<anyhow::Error>>,
    pub pane0: Option<String>,
}

type Joined = Result<Snapshot, Arc<tokio::task::JoinError>>;
type Cell = OnceCell<Joined>;
type WorkResult = (anyhow::Result<WindowCapture>, Option<String>);

#[derive(Default)]
struct Captures {
    flights: Mutex<Vec<(Key, Instant, Weak<Cell>)>>,
}

static CAPTURES: LazyLock<Captures> = LazyLock::new(Captures::default);

struct Flight<'a> {
    registry: &'a Captures,
    cell: Arc<Cell>,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut flights = self.registry.flights.lock().unwrap();
        if self.cell.initialized() || Arc::strong_count(&self.cell) == 1 {
            flights.retain(|(_, _, cell)| cell.as_ptr() != Arc::as_ptr(&self.cell));
        }
    }
}

impl Captures {
    fn invalidate(&self, name: &str, server: &crate::session::TmuxServerIdentity) {
        self.flights.lock().unwrap().retain(|(key, _, _)| {
            key.name.as_ref() != name || key.target.server.as_ref() != server
        });
    }

    fn admit(&self, key: Key, not_before: Option<Instant>) -> Flight<'_> {
        let mut flights = self.flights.lock().unwrap();
        flights.retain(|(_, _, cell)| cell.upgrade().is_some_and(|cell| !cell.initialized()));
        let cell = flights
            .iter()
            .find_map(|(active, admitted, cell)| {
                (*active == key && not_before.is_none_or(|cutoff| *admitted >= cutoff))
                    .then(|| cell.upgrade())
                    .flatten()
            })
            .unwrap_or_else(|| {
                let cell = Arc::new(Cell::new());
                flights.push((key, Instant::now(), Arc::downgrade(&cell)));
                cell
            });
        Flight {
            registry: self,
            cell,
        }
    }

    async fn run(
        &self,
        not_before: Option<Instant>,
        key: Option<Key>,
        work: impl FnOnce() -> WorkResult + Send + 'static,
    ) -> Joined {
        let Some(key) = key else {
            return blocking(work).await;
        };
        let flight = self.admit(key, not_before);
        // Cancellation drops the initializer, so a waiter may retry. Any detached
        // blocking capture still has the Session API's command deadline.
        flight.cell.get_or_init(|| blocking(work)).await.clone()
    }
}

async fn blocking(work: impl FnOnce() -> WorkResult + Send + 'static) -> Joined {
    tokio::task::spawn_blocking(move || {
        let (result, pane0) = work();
        Snapshot {
            result: result.map(Arc::new).map_err(Arc::new),
            pane0,
        }
    })
    .await
    .map_err(Arc::new)
}

pub(super) fn invalidate(name: &str, server: &crate::session::TmuxServerIdentity) {
    CAPTURES.invalidate(name, server);
}

pub(super) async fn capture(
    name: Arc<str>,
    lines: usize,
    bound: Option<&Arc<LegacyToolObservation>>,
    pane0: Option<String>,
    share: bool,
    not_before: &mut Option<Instant>,
) -> Joined {
    let key = Key::new(&name, lines, bound, share);
    let bound = bound.cloned();
    let result = CAPTURES
        .run(*not_before, key, move || {
            sample(&name, lines, bound.as_deref(), pane0)
        })
        .await;
    // Even an independent or failed sample advances this viewer's freshness floor.
    *not_before = Some(Instant::now());
    result
}

fn sample(
    name: &str,
    lines: usize,
    bound: Option<&LegacyToolObservation>,
    mut pane0: Option<String>,
) -> WorkResult {
    let session = crate::tmux::Session::from_name(name);
    let result = match bound {
        Some(receipt) => session.capture_bound_window_with_wraps(lines, receipt),
        None => session.capture_window_with_wraps_cached(lines, &mut pane0),
    };
    (result, pane0)
}

#[cfg(test)]
mod tests;
