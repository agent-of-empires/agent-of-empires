//! One-time codes for the open Tunnel view: made, watched and renewed on a thread of their own.
//! Closing the view ends the code.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::Method;
use tokio::sync::mpsc;

use crate::acp::client::{CodedError, HttpClient};
use crate::daemon::{ApiErrorCode, DeviceCodeStatus, NewDeviceCode};

const POLL_EVERY: Duration = Duration::from_secs(1);
/// How long to wait after the Daemon made no code.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long the end of a code stays announced before the next one shows.
const ANNOUNCED_FOR: Duration = Duration::from_secs(4);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CODES: &str = "/api/login/device-codes";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum DeviceStep {
    /// The Daemon makes no code here, so the view shows its own link.
    #[default]
    Unavailable,
    /// The first code is still being made.
    Starting,
    Code {
        code: String,
        link: String,
        address: String,
    },
    Asking {
        id: String,
        number: u8,
        device: String,
        ip: String,
    },
    /// Why the last code ended without a sign-in.
    Ended(&'static str),
    SigningIn {
        device: String,
    },
    SignedIn {
        device: String,
    },
}

/// Names the code it answers, so an answer that arrives late can't reach the next device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Answer {
    Allow(String),
    Refuse(String),
}

pub(super) struct DeviceCodes {
    step: Arc<Mutex<DeviceStep>>,
    /// Dropping it ends the worker, which ends the code.
    answers: mpsc::UnboundedSender<Answer>,
}

impl DeviceCodes {
    pub(super) fn open() -> Self {
        Self::spawn(LocalDaemon)
    }

    fn spawn(daemon: impl Daemon + Send + 'static) -> Self {
        let step = Arc::new(Mutex::new(DeviceStep::Starting));
        let (answers, receiver) = mpsc::unbounded_channel();
        let shown = Arc::clone(&step);
        let run = move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                runtime.block_on(run(daemon, &shown, receiver));
            }
        };
        if let Err(error) = std::thread::Builder::new()
            .name("aoe-device-codes".to_owned())
            .spawn(run)
        {
            tracing::warn!(target: "tui.dialog", %error, "Device code worker could not start");
        }
        Self { step, answers }
    }

    pub(super) fn step(&self) -> DeviceStep {
        self.step
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn answer(&self, answer: Answer) {
        let _ = self.answers.send(answer);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The code has ended; another can be made.
    Ended,
    Other,
}

impl From<CodedError> for Failure {
    fn from(error: CodedError) -> Self {
        match error {
            CodedError::Api {
                code: Some(ApiErrorCode::DeviceCodeEnded),
                ..
            } => Self::Ended,
            _ => Self::Other,
        }
    }
}

trait Daemon {
    fn make(&self) -> impl Future<Output = Result<NewDeviceCode, Failure>> + Send;
    fn status(&self, id: &str) -> impl Future<Output = Result<DeviceCodeStatus, Failure>> + Send;
    fn allow(&self, id: &str) -> impl Future<Output = Result<(), Failure>> + Send;
    fn close(&self, id: &str) -> impl Future<Output = ()> + Send;
}

/// The Daemon on this computer, over its owner-verified socket: the view shows that one's
/// dashboard even while `AOE_DAEMON_URL` names another.
struct LocalDaemon;

impl LocalDaemon {
    async fn call(&self, method: Method, path: &str) -> Result<serde_json::Value, Failure> {
        let socket =
            crate::daemon::host_transport::local_socket_path().map_err(|_| Failure::Other)?;
        let client = HttpClient::new(crate::daemon::local_unix_endpoint(socket, None))
            .map_err(|_| Failure::Other)?;
        Ok(client
            .mutate_coded_within(method, path, None, REQUEST_TIMEOUT)
            .await?)
    }
}

impl Daemon for LocalDaemon {
    async fn make(&self) -> Result<NewDeviceCode, Failure> {
        let made = self.call(Method::POST, CODES).await?;
        serde_json::from_value(made).map_err(|_| Failure::Other)
    }

    async fn status(&self, id: &str) -> Result<DeviceCodeStatus, Failure> {
        let status = self.call(Method::GET, &format!("{CODES}/{id}")).await?;
        serde_json::from_value(status).map_err(|_| Failure::Other)
    }

    async fn allow(&self, id: &str) -> Result<(), Failure> {
        self.call(Method::POST, &format!("{CODES}/{id}/allow"))
            .await
            .map(drop)
    }

    async fn close(&self, id: &str) {
        let _ = self.call(Method::DELETE, &format!("{CODES}/{id}")).await;
    }
}

/// Waits `time`, dropping answers. False once the view has closed.
async fn open_for(time: Duration, answers: &mut mpsc::UnboundedReceiver<Answer>) -> bool {
    let end = tokio::time::sleep(time);
    tokio::pin!(end);
    loop {
        tokio::select! {
            () = &mut end => return true,
            answer = answers.recv() => if answer.is_none() { return false },
        }
    }
}

async fn run(
    daemon: impl Daemon,
    shown: &Mutex<DeviceStep>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
) {
    let show = |step| *shown.lock().unwrap_or_else(PoisonError::into_inner) = step;
    loop {
        let Ok(made) = daemon.make().await else {
            show(DeviceStep::Unavailable);
            if !open_for(RETRY_AFTER, &mut answers).await {
                return;
            }
            continue;
        };
        let id = made.id;
        show(DeviceStep::Code {
            code: made.code,
            link: made.link,
            address: made.address,
        });
        let mut device = String::new();
        // Closing the view must not end a code whose device may be signing in.
        let mut allowed = false;
        let pause = loop {
            tokio::select! {
                () = tokio::time::sleep(POLL_EVERY) => {}
                answer = answers.recv() => match answer {
                    None if allowed => return,
                    None => return daemon.close(&id).await,
                    Some(Answer::Allow(asked)) if asked == id => {
                        allowed = true;
                        // Without an answer, the status below tells how it ended.
                        let _ = daemon.allow(&id).await;
                    }
                    Some(Answer::Refuse(asked)) if asked == id => {
                        daemon.close(&id).await;
                        break Duration::ZERO;
                    }
                    Some(_) => {}
                },
            }
            match daemon.status(&id).await {
                // Without an answer, what is shown stays and the next question tells.
                Ok(DeviceCodeStatus::Open { .. }) | Err(Failure::Other) => {}
                Ok(DeviceCodeStatus::Claimed {
                    number,
                    user_agent,
                    ip,
                    ..
                }) => {
                    device = device_label(&user_agent);
                    show(DeviceStep::Asking {
                        id: id.clone(),
                        number,
                        device: device.clone(),
                        ip,
                    });
                }
                Ok(DeviceCodeStatus::Allowed) => show(DeviceStep::SigningIn {
                    device: device.clone(),
                }),
                Ok(DeviceCodeStatus::SignedIn) => {
                    show(DeviceStep::SignedIn { device });
                    break ANNOUNCED_FOR;
                }
                Ok(DeviceCodeStatus::TooManyGuesses) => {
                    show(DeviceStep::Ended(
                        "Too many wrong codes were tried, so that code ended. A new code follows.",
                    ));
                    break ANNOUNCED_FOR;
                }
                Err(Failure::Ended) if device.is_empty() => break Duration::ZERO,
                Err(Failure::Ended) => {
                    show(DeviceStep::Ended(
                        "That device did not sign in. A new code follows.",
                    ));
                    break ANNOUNCED_FOR;
                }
            }
        };
        if !open_for(pause, &mut answers).await {
            return;
        }
    }
}

/// "Safari · iOS" from a user agent, as the dashboard names it. Never the text itself, which the
/// new device chose.
fn device_label(user_agent: &str) -> String {
    let first = |names: &[(&str, &'static str)]| {
        names
            .iter()
            .find(|(mark, _)| user_agent.contains(mark))
            .map_or("Unknown", |(_, name)| name)
    };
    let browser = first(&[
        ("Firefox/", "Firefox"),
        ("Edg/", "Edge"),
        ("Chrome/", "Chrome"),
        ("Safari/", "Safari"),
        ("curl/", "curl"),
    ]);
    let os = first(&[
        ("iPhone", "iOS"),
        ("iPad", "iOS"),
        ("Android", "Android"),
        ("Mac OS X", "macOS"),
        ("Windows", "Windows"),
        ("Linux", "Linux"),
    ]);
    format!("{browser} · {os}")
}

#[cfg(all(test, feature = "web"))]
impl DeviceCodes {
    /// Answers go to the returned receiver; there is no worker.
    pub(super) fn for_test() -> (Self, mpsc::UnboundedReceiver<Answer>) {
        let (answers, receiver) = mpsc::unbounded_channel();
        (
            Self {
                step: Arc::default(),
                answers,
            },
            receiver,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codes "1", "2" and so on, all in the state a test sets.
    #[derive(Clone)]
    struct FakeDaemon {
        status: Arc<Mutex<Result<DeviceCodeStatus, Failure>>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeDaemon {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Daemon for FakeDaemon {
        async fn make(&self) -> Result<NewDeviceCode, Failure> {
            let id = (self.calls().iter().filter(|call| *call == "make").count() + 1).to_string();
            self.log("make".to_owned());
            *self.status.lock().unwrap() = Ok(DeviceCodeStatus::Open {
                expires_in_secs: 120,
            });
            Ok(NewDeviceCode {
                code: format!("code {id}"),
                id,
                address: "https://aoe.example.com".to_owned(),
                link: "https://aoe.example.com/login#code=EXAMPLE".to_owned(),
                qr_svg: None,
                expires_in_secs: 120,
            })
        }

        async fn status(&self, _id: &str) -> Result<DeviceCodeStatus, Failure> {
            self.status.lock().unwrap().clone()
        }

        async fn allow(&self, id: &str) -> Result<(), Failure> {
            self.log(format!("allow {id}"));
            *self.status.lock().unwrap() = Ok(DeviceCodeStatus::Allowed);
            Err(Failure::Other)
        }

        async fn close(&self, id: &str) {
            self.log(format!("close {id}"));
        }
    }

    struct View {
        daemon: FakeDaemon,
        shown: Arc<Mutex<DeviceStep>>,
        answers: mpsc::UnboundedSender<Answer>,
        worker: tokio::task::JoinHandle<()>,
    }

    impl View {
        fn open() -> Self {
            let daemon = FakeDaemon {
                status: Arc::new(Mutex::new(Err(Failure::Other))),
                calls: Arc::default(),
            };
            let shown = Arc::new(Mutex::new(DeviceStep::Starting));
            let (answers, receiver) = mpsc::unbounded_channel();
            let (theirs, step) = (daemon.clone(), Arc::clone(&shown));
            let worker = tokio::spawn(async move { run(theirs, &step, receiver).await });
            Self {
                daemon,
                shown,
                answers,
                worker,
            }
        }

        fn set(&self, status: Result<DeviceCodeStatus, Failure>) {
            *self.daemon.status.lock().unwrap() = status;
        }

        async fn until(&self, wanted: impl Fn(&DeviceStep) -> bool) {
            tokio::time::timeout(Duration::from_secs(60), async {
                while !wanted(&self.shown.lock().unwrap()) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
        }

        /// Waits for the code numbered `id`, has a phone use it, and waits for the question.
        async fn asks(&self, id: &str) {
            let made = format!("code {id}");
            self.until(|step| matches!(step, DeviceStep::Code { code, .. } if *code == made))
                .await;
            self.set(Ok(DeviceCodeStatus::Claimed {
                number: 47,
                user_agent: "\u{1b}[31m (iPhone) Safari/604.1".to_owned(),
                ip: "203.0.113.7".to_owned(),
                expires_in_secs: 120,
            }));
            self.until(|step| {
                matches!(step, DeviceStep::Asking { number: 47, device, .. } if device == "Safari · iOS")
            })
            .await;
        }

        async fn close(self) -> Vec<String> {
            drop(self.answers);
            self.worker.await.unwrap();
            self.daemon.calls()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_answer_to_the_shown_device_counts_and_closing_after_allow_lets_it_finish() {
        let view = View::open();
        view.asks("1").await;
        view.answers.send(Answer::Allow("0".to_owned())).unwrap();
        tokio::time::sleep(POLL_EVERY * 3).await;
        assert_eq!(view.daemon.calls(), ["make"]);

        // The answer to Allow is lost, but the status tells.
        view.answers.send(Answer::Allow("1".to_owned())).unwrap();
        view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
            .await;
        view.set(Ok(DeviceCodeStatus::SignedIn));
        view.asks("2").await;
        view.answers.send(Answer::Refuse("2".to_owned())).unwrap();
        view.asks("3").await;
        view.answers.send(Answer::Allow("3".to_owned())).unwrap();
        view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
            .await;
        assert_eq!(
            view.close().await,
            ["make", "allow 1", "make", "close 2", "make", "allow 3"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_answer_changes_nothing_and_a_device_that_ran_out_of_time_is_named() {
        let view = View::open();
        view.asks("1").await;
        view.set(Err(Failure::Other));
        tokio::time::sleep(POLL_EVERY * 3).await;
        assert!(matches!(
            *view.shown.lock().unwrap(),
            DeviceStep::Asking { .. }
        ));
        view.set(Err(Failure::Ended));
        view.until(
            |step| matches!(step, DeviceStep::Ended(why) if why.contains("did not sign in")),
        )
        .await;
        view.until(|step| matches!(step, DeviceStep::Code { .. }))
            .await;
        assert_eq!(view.close().await, ["make", "make", "close 2"]);
    }
}
