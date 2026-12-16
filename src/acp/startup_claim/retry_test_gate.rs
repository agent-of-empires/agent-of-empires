//! Test-only pauses inside a Retry.

use tokio::sync::oneshot;

type Fault = fn() -> anyhow::Error;
static PREPARATION_FAULTS: std::sync::Mutex<Vec<(String, Fault)>> =
    std::sync::Mutex::new(Vec::new());

/// Test-only: `id`'s next sandbox preparation fails with `fault()`.
pub(crate) fn fail_next_preparation(id: &str, fault: Fault) {
    PREPARATION_FAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id.to_owned(), fault));
}

pub(crate) fn take_preparation_fault(id: &str) -> Option<anyhow::Error> {
    let mut faults = PREPARATION_FAULTS.lock().unwrap_or_else(|e| e.into_inner());
    let at = faults.iter().position(|(fault, _)| fault == id)?;
    Some(faults.remove(at).1())
}

type Gate = (Option<oneshot::Sender<()>>, Option<oneshot::Receiver<()>>);
static GATES: std::sync::Mutex<Vec<(String, Gate)>> = std::sync::Mutex::new(Vec::new());

/// Test-only: parks a Retry for `id` until released: its rollback, before it takes
/// `instances`; with `id#mode`, a spawn applying its mode to an installed worker; or with
/// `id#launched`, a spawn past both; with `id#retire`, an install between publishing for the
/// retired worker and its final cutoff; with `id#evidence`, a status read between its scan
/// and its apply; with `id#prepare`, a Retry before its sandbox is prepared. Dropping the
/// gate releases a parked Retry.
pub(crate) struct RevertGate {
    id: String,
    release: Option<oneshot::Sender<()>>,
}

impl RevertGate {
    /// The gate, and a receiver that fires when a rollback parks at it.
    pub(crate) fn arm(id: &str) -> (Self, oneshot::Receiver<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id.to_owned(), (Some(entered_tx), Some(release_rx))));
        let gate = Self {
            id: id.to_owned(),
            release: Some(release_tx),
        };
        (gate, entered_rx)
    }

    pub(crate) fn release(mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }

    pub(crate) async fn wait(id: &str) {
        let gate = {
            let mut gates = GATES.lock().unwrap_or_else(|e| e.into_inner());
            gates
                .iter_mut()
                .find(|(gated, _)| gated == id)
                .map(|(_, (entered, release))| (entered.take(), release.take()))
        };
        if let Some((entered, Some(release))) = gate {
            if let Some(entered) = entered {
                let _ = entered.send(());
            }
            // A dropped gate closes the channel, which releases the rollback too.
            let _ = release.await;
        }
    }
}

impl Drop for RevertGate {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(gated, _)| gated != &self.id);
    }
}

type BlockingSlot = (
    Option<oneshot::Sender<()>>,
    Option<std::sync::mpsc::Receiver<()>>,
);
static BLOCKING_GATES: std::sync::Mutex<Vec<(String, BlockingSlot)>> =
    std::sync::Mutex::new(Vec::new());

/// Test-only: parks a startup error's allocation, which runs off the async workers, until
/// released: with `id#counter`, before it takes the session's seq counter; with `id#claim`,
/// holding the counter, before it re-checks ownership; with `id#allocate`, past the claim,
/// before it allocates. A parked thread gives up after 30 s, and dropping the gate
/// releases it.
pub(crate) struct BlockingGate {
    id: String,
    release: Option<std::sync::mpsc::SyncSender<()>>,
}

impl BlockingGate {
    /// The gate, and a receiver that fires when an allocation parks at it.
    pub(crate) fn arm(id: &str) -> (Self, oneshot::Receiver<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        BLOCKING_GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id.to_owned(), (Some(entered_tx), Some(release_rx))));
        let gate = Self {
            id: id.to_owned(),
            release: Some(release_tx),
        };
        (gate, entered_rx)
    }

    pub(crate) fn release(mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }

    pub(crate) fn wait(id: &str) {
        let gate = {
            let mut gates = BLOCKING_GATES.lock().unwrap_or_else(|e| e.into_inner());
            gates
                .iter_mut()
                .find(|(gated, _)| gated == id)
                .map(|(_, (entered, release))| (entered.take(), release.take()))
        };
        if let Some((entered, Some(release))) = gate {
            if let Some(entered) = entered {
                let _ = entered.send(());
            }
            // A dropped gate disconnects the channel, which releases the thread too.
            let _ = release.recv_timeout(std::time::Duration::from_secs(30));
        }
    }
}

impl Drop for BlockingGate {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        BLOCKING_GATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(gated, _)| gated != &self.id);
    }
}
