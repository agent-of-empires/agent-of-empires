//! One-time codes for the open Tunnel view: made, watched and renewed on a thread of their own.
//! Closing the view ends the code.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::Method;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::acp::client::{CodedError, HttpClient};
use crate::daemon::{ApiErrorCode, DeviceCodeStatus, NewDeviceCode};

const POLL_EVERY: Duration = Duration::from_secs(1);
/// How long to wait after asking for a code failed.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// The same after the Daemon refused, which it logs each time.
const RETRY_REFUSED: Duration = Duration::from_secs(60);
/// The least an allowed code lives on in the Daemon.
const ALLOWED_FOR: Duration = Duration::from_secs(30);
/// How long the end of a code stays announced before the next one shows.
const ANNOUNCED_FOR: Duration = Duration::from_secs(4);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CODES: &str = "/api/login/device-codes";

/// Without `Debug`, as it holds the code.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) enum DeviceStep {
    /// The Daemon makes no code here, so the view shows its own link.
    #[default]
    Unavailable,
    /// A code is still being made.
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
    /// Answered here; the Daemon has yet to say how it went.
    Answered {
        allow: bool,
        device: String,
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
struct Answer {
    id: String,
    allow: bool,
}

pub(super) struct DeviceCodes {
    step: Arc<Mutex<DeviceStep>>,
    /// Dropping it ends the worker, which ends the code.
    answers: mpsc::UnboundedSender<Answer>,
}

impl DeviceCodes {
    pub(super) fn open() -> Self {
        // Looked up once, so that every request goes to the Daemon this view was opened on.
        Self::spawn(LocalDaemon {
            socket: crate::daemon::host_transport::local_socket_path().ok(),
        })
    }

    fn spawn(daemon: impl Daemon + Send + 'static) -> Self {
        let step = Arc::new(Mutex::new(DeviceStep::Starting));
        let (answers, receiver) = mpsc::unbounded_channel();
        let shown = Arc::clone(&step);
        let started = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .and_then(|runtime| {
                std::thread::Builder::new()
                    .name("aoe-device-codes".to_owned())
                    .spawn(move || runtime.block_on(run(daemon, &shown, receiver)))
            });
        if let Err(error) = started {
            tracing::warn!(target: "tui.dialog", %error, "Device code worker could not start");
            *lock(&step) = DeviceStep::Unavailable;
        }
        Self { step, answers }
    }

    pub(super) fn step(&self) -> DeviceStep {
        lock(&self.step).clone()
    }

    /// Answers the question about the code `id`, once: it then no longer asks.
    pub(super) fn answer(&self, id: &str, allow: bool) {
        let mut step = lock(&self.step);
        let device = match &*step {
            DeviceStep::Asking {
                id: asked, device, ..
            } if asked == id => device.clone(),
            _ => return,
        };
        // Sent under the lock, see `run`.
        if self
            .answers
            .send(Answer {
                id: id.to_owned(),
                allow,
            })
            .is_ok()
        {
            *step = DeviceStep::Answered { allow, device };
        }
    }
}

fn lock(step: &Mutex<DeviceStep>) -> MutexGuard<'_, DeviceStep> {
    step.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The code has ended; another can be made.
    Ended,
    /// This Daemon makes no codes, as without a passphrase or in an older version.
    Refused,
    Other,
}

impl From<CodedError> for Failure {
    fn from(error: CodedError) -> Self {
        match error {
            CodedError::Api {
                code: Some(ApiErrorCode::DeviceCodeEnded),
                ..
            } => Self::Ended,
            CodedError::Api { status, .. } if status.is_client_error() => Self::Refused,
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
struct LocalDaemon {
    socket: Option<PathBuf>,
}

impl LocalDaemon {
    async fn call(&self, method: Method, path: &str) -> Result<serde_json::Value, Failure> {
        // A missing socket file is no refusal: a Daemon that restarts has none for a moment.
        let socket = self.socket.clone().ok_or(Failure::Refused)?;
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
        // The Daemon owns expiry even if this best-effort close never reaches it.
        _ = self.call(Method::DELETE, &format!("{CODES}/{id}")).await;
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
    let show = |step| *lock(shown) = step;
    let in_secs = |secs| Instant::now() + Duration::from_secs(secs);
    while !answers.is_closed() {
        let made = match daemon.make().await {
            Ok(made) => made,
            Err(failure) => {
                // Only a Daemon that makes no codes brings the token's QR code back.
                let (step, pause) = match failure {
                    Failure::Refused => (DeviceStep::Unavailable, RETRY_REFUSED),
                    Failure::Ended | Failure::Other => (DeviceStep::Starting, RETRY_AFTER),
                };
                show(step);
                if !open_for(pause, &mut answers).await {
                    return;
                }
                continue;
            }
        };
        let id = made.id;
        let mut expires_at = in_secs(made.expires_in_secs);
        show(DeviceStep::Code {
            code: made.code,
            link: made.link,
            address: made.address,
        });
        let mut device = String::new();
        let (mut allowed, mut refused) = (false, false);
        // Whether the last answer was "allowed".
        let mut seen_allowed = false;
        let pause = loop {
            tokio::select! {
                () = tokio::time::sleep(POLL_EVERY) => {}
                answer = answers.recv() => match answer {
                    // Once a device is allowed, the Daemon lets it finish.
                    None => return daemon.close(&id).await,
                    Some(answer) if answer.id != id => {}
                    // Either may get lost, or come too late to change anything: the status tells.
                    Some(Answer { allow: true, .. }) => {
                        allowed = matches!(daemon.allow(&id).await, Ok(()) | Err(Failure::Other));
                    }
                    Some(Answer { allow: false, .. }) => {
                        refused = true;
                        daemon.close(&id).await;
                    }
                },
            }
            match daemon.status(&id).await {
                Ok(DeviceCodeStatus::Open { expires_in_secs }) => {
                    expires_at = in_secs(expires_in_secs);
                }
                Ok(DeviceCodeStatus::Claimed {
                    number,
                    user_agent,
                    ip,
                    expires_in_secs,
                }) => {
                    expires_at = in_secs(expires_in_secs);
                    allowed = false;
                    device = device_label(&user_agent);
                    let mut shown = lock(shown);
                    // An answer given during the request is still to be sent, so don't ask again.
                    if answers.is_empty() {
                        *shown = DeviceStep::Asking {
                            id: id.clone(),
                            number,
                            device: device.clone(),
                            ip,
                        };
                    }
                }
                Ok(DeviceCodeStatus::Allowed) => {
                    allowed = true;
                    seen_allowed = true;
                    expires_at = Instant::now() + ALLOWED_FOR;
                    show(DeviceStep::SigningIn {
                        device: device.clone(),
                    });
                }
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
                // Without an answer, what is shown stays while the code can still live.
                Err(Failure::Refused | Failure::Other) if Instant::now() < expires_at => {
                    seen_allowed = false;
                }
                Err(_) if device.is_empty() || (refused && !allowed) => break Duration::ZERO,
                Err(failure) => {
                    // The Daemon shows a sign-in for minutes, so a code that ends right after
                    // "allowed" was not used. A missed answer may hide a restart, which forgets both.
                    let unused = seen_allowed && failure == Failure::Ended;
                    show(DeviceStep::Ended(if allowed && !unused {
                        "That device may be signed in. See the dashboard: Settings, Devices & passkeys."
                    } else {
                        "That device did not sign in. A new code follows."
                    }));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Codes "1", "2" and so on, all in the state a test sets.
    #[derive(Clone)]
    struct FakeDaemon {
        makes: Arc<Mutex<Result<(), Failure>>>,
        status: Arc<Mutex<Result<DeviceCodeStatus, Failure>>>,
        calls: Arc<Mutex<Vec<String>>>,
        /// How long a status takes, and how many were given.
        slow: Arc<Mutex<Duration>>,
        answered: Arc<Mutex<usize>>,
    }

    impl FakeDaemon {
        fn new() -> Self {
            Self {
                makes: Arc::new(Mutex::new(Ok(()))),
                status: Arc::new(Mutex::new(Err(Failure::Other))),
                calls: Arc::default(),
                slow: Arc::default(),
                answered: Arc::default(),
            }
        }

        fn set(&self, status: Result<DeviceCodeStatus, Failure>) {
            *self.status.lock().unwrap() = status;
        }

        fn claimed(&self) {
            self.set(Ok(DeviceCodeStatus::Claimed {
                number: 47,
                user_agent: "\u{1b}[31m (iPhone) Safari/604.1".to_owned(),
                ip: "203.0.113.7".to_owned(),
                expires_in_secs: 120,
            }));
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Daemon for FakeDaemon {
        async fn make(&self) -> Result<NewDeviceCode, Failure> {
            (*self.makes.lock().unwrap())?;
            let id = (self.calls().iter().filter(|call| *call == "make").count() + 1).to_string();
            self.log("make".to_owned());
            self.set(Ok(DeviceCodeStatus::Open {
                expires_in_secs: 120,
            }));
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
            let status = self.status.lock().unwrap().clone();
            let slow = *self.slow.lock().unwrap();
            tokio::time::sleep(slow).await;
            *self.answered.lock().unwrap() += 1;
            status
        }

        async fn allow(&self, id: &str) -> Result<(), Failure> {
            self.log(format!("allow {id}"));
            let mut status = self.status.lock().unwrap();
            status.clone()?;
            *status = Ok(DeviceCodeStatus::Allowed);
            Err(Failure::Other)
        }

        async fn close(&self, id: &str) {
            self.log(format!("close {id}"));
            // As the real one, it keeps an allowed code.
            let mut status = self.status.lock().unwrap();
            if !matches!(
                *status,
                Ok(DeviceCodeStatus::Allowed | DeviceCodeStatus::SignedIn)
            ) {
                *status = Err(Failure::Ended);
            }
        }
    }

    struct View {
        daemon: FakeDaemon,
        codes: DeviceCodes,
        worker: tokio::task::JoinHandle<()>,
    }

    impl View {
        fn open() -> Self {
            let daemon = FakeDaemon::new();
            let step = Arc::new(Mutex::new(DeviceStep::Starting));
            let (answers, receiver) = mpsc::unbounded_channel();
            let (theirs, shown) = (daemon.clone(), Arc::clone(&step));
            let worker = tokio::spawn(async move { run(theirs, &shown, receiver).await });
            Self {
                daemon,
                codes: DeviceCodes { step, answers },
                worker,
            }
        }

        async fn until(&self, wanted: impl Fn(&DeviceStep) -> bool) {
            tokio::time::timeout(Duration::from_secs(300), async {
                while !wanted(&self.codes.step()) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
        }

        async fn shows_code(&self, id: &str) {
            let made = format!("code {id}");
            self.until(|step| matches!(step, DeviceStep::Code { code, .. } if *code == made))
                .await;
        }

        /// Waits for the code numbered `id`, has a phone use it, and waits for the question.
        async fn asks(&self, id: &str) {
            self.shows_code(id).await;
            self.daemon.claimed();
            self.until(|step| {
                matches!(step, DeviceStep::Asking { number: 47, device, .. } if device == "Safari · iOS")
            })
            .await;
        }

        async fn close(self) -> Vec<String> {
            drop(self.codes);
            self.worker.await.unwrap();
            self.daemon.calls()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_answer_to_the_shown_device_counts() {
        let view = View::open();
        view.asks("1").await;
        view.codes.answer("0", true);
        tokio::time::sleep(POLL_EVERY * 3).await;
        assert_eq!(view.daemon.calls(), ["make"]);

        // The answer to Allow is lost, but the status tells.
        view.codes.answer("1", true);
        view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
            .await;
        view.daemon.set(Ok(DeviceCodeStatus::SignedIn));
        view.asks("2").await;
        view.codes.answer("2", false);
        view.asks("3").await;
        assert_eq!(
            view.close().await,
            ["make", "allow 1", "make", "close 2", "make", "close 3"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_comes_after_allow_still_shows_the_sign_in() {
        let view = View::open();
        view.asks("1").await;
        for allow in [true, false] {
            let id = "1".to_owned();
            assert!(view.codes.answers.send(Answer { id, allow }).is_ok());
        }
        view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
            .await;
        view.daemon.set(Ok(DeviceCodeStatus::SignedIn));
        view.until(|step| matches!(step, DeviceStep::SignedIn { .. }))
            .await;
        view.shows_code("2").await;
        assert_eq!(
            view.close().await,
            ["make", "allow 1", "close 1", "make", "close 2"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_answer_changes_nothing_until_the_code_has_run_out() {
        let view = View::open();
        for (id, allow, told) in [
            ("1", false, "did not sign in"),
            ("2", true, "may be signed in"),
        ] {
            view.asks(id).await;
            if allow {
                view.codes.answer(id, true);
                view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
                    .await;
            }
            let shown = view.codes.step();
            view.daemon.set(Err(Failure::Other));
            tokio::time::sleep(POLL_EVERY * 5).await;
            assert!(view.codes.step() == shown);
            view.until(|step| matches!(step, DeviceStep::Ended(why) if why.contains(told)))
                .await;
        }
        view.shows_code("3").await;
        view.daemon.set(Err(Failure::Other));
        view.shows_code("4").await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_allowed_code_that_ends_tells_a_failed_sign_in_from_an_unseen_one() {
        let view = View::open();
        // A slow answer is not a missed one.
        *view.daemon.slow.lock().unwrap() = POLL_EVERY * 2;
        for (id, missed, told) in [
            ("1", false, "did not sign in"),
            ("2", true, "may be signed in"),
        ] {
            view.asks(id).await;
            view.codes.answer(id, true);
            view.until(|step| matches!(step, DeviceStep::SigningIn { .. }))
                .await;
            if missed {
                view.daemon.set(Err(Failure::Other));
                let answered = *view.daemon.answered.lock().unwrap();
                view.until(|_| *view.daemon.answered.lock().unwrap() > answered)
                    .await;
            }
            view.daemon.set(Err(Failure::Ended));
            view.until(|step| matches!(step, DeviceStep::Ended(why) if why.contains(told)))
                .await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_allow_the_daemon_did_not_take_signs_nothing_in() {
        let view = View::open();
        for (id, failure) in [("1", Failure::Other), ("2", Failure::Ended)] {
            view.asks(id).await;
            view.daemon.set(Err(failure));
            view.codes.answer(id, true);
            let sent = format!("allow {id}");
            view.until(|_| view.daemon.calls().contains(&sent)).await;
            if failure == Failure::Other {
                // It got lost, so the Daemon still waits for Allow and the view asks again.
                view.daemon.claimed();
                view.until(|step| matches!(step, DeviceStep::Asking { .. }))
                    .await;
                view.daemon.set(Err(Failure::Ended));
            }
            view.until(
                |step| matches!(step, DeviceStep::Ended(why) if why.contains("did not sign in")),
            )
            .await;
        }
    }

    /// Unavailable shows the access token.
    #[tokio::test(start_paused = true)]
    async fn only_a_refusal_makes_codes_unavailable() {
        let view = View::open();
        view.shows_code("1").await;
        *view.daemon.makes.lock().unwrap() = Err(Failure::Other);
        view.daemon.set(Err(Failure::Ended));
        view.until(|step| matches!(step, DeviceStep::Starting))
            .await;
        *view.daemon.makes.lock().unwrap() = Err(Failure::Refused);
        view.until(|step| matches!(step, DeviceStep::Unavailable))
            .await;
        *view.daemon.makes.lock().unwrap() = Ok(());
        view.shows_code("2").await;
    }

    #[tokio::test]
    async fn a_missing_socket_file_is_no_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let socket = Some(dir.path().join("api.sock"));
        let made = LocalDaemon { socket }.make().await;
        assert_eq!(made.err(), Some(Failure::Other));
    }

    #[cfg(feature = "web")]
    #[test]
    fn an_open_tunnel_view_shows_the_code_asks_and_takes_one_answer() {
        use super::super::{tests, PendingConfirm, ServeJobs, ServeMode, ServeView};
        use crossterm::event::{KeyCode, KeyEvent};

        let _home = crate::session::test_support::isolate_app_dir();
        let daemon = FakeDaemon::new();
        let mut jobs = ServeJobs::default();
        let mut view =
            ServeView::with_state(tests::active_state(ServeMode::Tunnel), jobs.submitter());
        view.target = Some(crate::cli::serve::tui_control_target().unwrap());
        // No worker here re-reads the Daemon's addresses.
        view.access_checked_at = Some(std::time::Instant::now() + Duration::from_secs(60));
        view.device_codes = Some(DeviceCodes::spawn(daemon.clone()));
        let until = |view: &mut ServeView, wanted: fn(&DeviceStep) -> bool| {
            tests::wait_for(view, |view| wanted(&view.device));
        };
        until(&mut view, |step| matches!(step, DeviceStep::Code { .. }));
        view.handle_key(KeyEvent::from(KeyCode::Char('a')));
        daemon.claimed();
        until(&mut view, |step| matches!(step, DeviceStep::Asking { .. }));

        view.pending_confirm = Some((PendingConfirm::Restart, std::time::Instant::now()));
        view.handle_key(KeyEvent::from(KeyCode::Char('n')));
        assert!(matches!(view.device, DeviceStep::Asking { .. }));

        view.handle_key(KeyEvent::from(KeyCode::Char('a')));
        assert!(matches!(
            view.device,
            DeviceStep::Answered { allow: true, .. }
        ));
        view.handle_key(KeyEvent::from(KeyCode::Char('n')));
        until(&mut view, |step| {
            matches!(step, DeviceStep::SigningIn { .. })
        });
        assert_eq!(daemon.calls(), ["make", "allow 1"]);
    }
}
