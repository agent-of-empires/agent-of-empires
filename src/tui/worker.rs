//! Generic request/response worker thread for the TUI.
//!
//! Long-running operations (docker stop/start, worktree removal, tmux
//! batch queries) must not run on the UI event loop. Each poller wraps a
//! `Worker`: requests go to a dedicated named thread, results come back
//! over a channel the main loop drains each frame.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

type Handler<Req, Res> = Box<dyn FnMut(Req) -> Res + Send>;
type LoopState<Req, Res> = (mpsc::Receiver<Req>, mpsc::Sender<Res>, Handler<Req, Res>);

/// A failed spawn or a panic in `work` arrives as `Disconnected`.
pub(crate) fn spawn_once<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> mpsc::Receiver<Result<T, String>> {
    let (tx, rx) = mpsc::channel();
    let run = move || {
        let _ = tx.send(work());
    };
    if let Err(error) = thread::Builder::new().name(name.to_string()).spawn(run) {
        tracing::warn!(target: "tui.worker", worker = name, %error, "could not start the worker thread");
    }
    rx
}

pub struct Worker<Req, Res> {
    name: String,
    request_tx: mpsc::Sender<Req>,
    result_rx: mpsc::Receiver<Res>,
    _handle: thread::JoinHandle<()>,
}

impl<Req: Send + 'static, Res: Send + 'static> Worker<Req, Res> {
    /// Spawn a named worker thread running a recv -> handle -> send loop.
    /// The loop exits when the `Worker` is dropped (the request channel
    /// disconnects) or when the result channel is gone.
    pub fn spawn(thread_name: &str, handler: impl FnMut(Req) -> Res + Send + 'static) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Req>();
        let (result_tx, result_rx) = mpsc::channel::<Res>();

        // The loop state is parked in a shared cell so that a failed named
        // spawn can hand the same channels to a bare `thread::spawn` instead
        // of panicking (`thread::Builder::spawn` consumes its closure even
        // on failure, so a plain retry cannot reuse it).
        let state: Arc<Mutex<Option<LoopState<Req, Res>>>> =
            Arc::new(Mutex::new(Some((request_rx, result_tx, Box::new(handler)))));

        let run = {
            let state = Arc::clone(&state);
            move || Self::run_loop(&state)
        };
        let handle = match thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(run)
        {
            Ok(handle) => handle,
            Err(e) => {
                tracing::warn!(
                    target: "tui.worker",
                    worker = thread_name,
                    error = %e,
                    "named worker spawn failed; falling back to unnamed thread",
                );
                thread::spawn(move || Self::run_loop(&state))
            }
        };

        Self {
            name: thread_name.to_string(),
            request_tx,
            result_rx,
            _handle: handle,
        }
    }

    fn run_loop(state: &Mutex<Option<LoopState<Req, Res>>>) {
        let taken = state.lock().ok().and_then(|mut slot| slot.take());
        let Some((request_rx, result_tx, mut handler)) = taken else {
            return;
        };
        while let Ok(request) = request_rx.recv() {
            if result_tx.send(handler(request)).is_err() {
                break;
            }
        }
    }

    /// Enqueue a request. A send failure means the worker thread is gone, so
    /// log it rather than dropping silently.
    pub fn request(&self, req: Req) {
        if let Err(e) = self.request_tx.send(req) {
            tracing::warn!(
                target: "tui.worker",
                worker = %self.name,
                error = %e,
                "request dropped; worker thread unavailable",
            );
        }
    }

    /// Non-blocking poll. Surfaces `Disconnected` rather than collapsing it
    /// into `None`, so callers can clear state stuck on a dead worker.
    pub fn try_recv(&self) -> Result<Res, mpsc::TryRecvError> {
        self.result_rx.try_recv()
    }

    /// Test-only worker with one pre-seeded result; requests are ignored.
    #[cfg(test)]
    pub(crate) fn seeded_for_test(thread_name: &str, result: Res) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Req>();
        let (result_tx, result_rx) = mpsc::channel::<Res>();
        result_tx.send(result).expect("seed worker result");

        let handle = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                while request_rx.recv().is_ok() {}
                drop(result_tx);
            })
            .expect("failed to spawn test worker thread");

        Self {
            name: thread_name.to_string(),
            request_tx,
            result_rx,
            _handle: handle,
        }
    }
}
