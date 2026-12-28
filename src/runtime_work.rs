//! Background work of the Daemon that a shutdown waits for.

use std::future::Future;

use tokio::{sync::oneshot, task::JoinSet};
use tracing::Instrument;

#[derive(Default)]
pub struct RuntimeWork {
    pub tasks: std::sync::Mutex<JoinSet<()>>,
    pub shutdown: tokio_util::sync::CancellationToken,
}

#[derive(Debug)]
pub enum RuntimeWorkError {
    ShuttingDown,
    Interrupted,
}

impl RuntimeWork {
    pub fn with_shutdown(shutdown: tokio_util::sync::CancellationToken) -> Self {
        Self {
            tasks: std::sync::Mutex::new(JoinSet::new()),
            shutdown,
        }
    }

    fn enqueue_work<F>(work: &mut JoinSet<()>, name: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        while let Some(result) = work.try_join_next() {
            if let Err(error) = result {
                tracing::error!(target: "task.panic", %error, "runtime work failed");
            }
        }
        work.spawn(crate::task_util::supervise(
            name,
            crate::task_util::PanicPolicy::Log,
            future.instrument(tracing::Span::current()),
        ));
    }

    pub fn spawn<F>(&self, name: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Self::enqueue_work(
            &mut self.tasks.lock().expect("runtime work registry poisoned"),
            name,
            future,
        );
    }

    pub async fn run<F, R>(&self, name: &'static str, future: F) -> Result<R, RuntimeWorkError>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        let response = {
            let mut work = self.tasks.lock().expect("runtime work registry poisoned");
            if self.shutdown.is_cancelled() {
                return Err(RuntimeWorkError::ShuttingDown);
            }
            let (sender, receiver) = oneshot::channel();
            Self::enqueue_work(&mut work, name, async move {
                let result = future.await;
                let _ = sender.send(result);
            });
            receiver
        };
        response.await.map_err(|_| RuntimeWorkError::Interrupted)
    }

    // Stop admissions first. Descendants may enqueue while their parents drain.
    pub async fn drain(&self) {
        loop {
            let mut pending = {
                let mut work = self.tasks.lock().expect("runtime work registry poisoned");
                if work.is_empty() {
                    return;
                }
                std::mem::take(&mut *work)
            };
            while let Some(result) = pending.join_next().await {
                if let Err(error) = result {
                    tracing::error!(target: "task.panic", %error, "runtime work failed");
                }
            }
        }
    }
}
