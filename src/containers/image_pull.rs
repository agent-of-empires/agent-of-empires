//! One image pull, and one build of sandbox image layers, per Container runtime and image in this
//! process. Every caller waits on the running one as a waiter, so a second caller never starts a
//! second runtime process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::error::{DockerError, Result};
use super::pull_progress::{LayerUpdate, Progress, ProgressSnapshot};

/// How often a waiter checks its own cancellation.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Why a pull failed, read from the runtime's stderr. Only Docker's stderr has been captured
/// (`tests/fixtures/pull-stderr`), so other runtimes' failures read as `Other` until they are.
///
/// Ordered as `classify` checks them, so the least of several is the one it would pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullFailureReason {
    Timeout,
    DiskSpace,
    Network,
    Auth,
    /// Also a reason a newer Daemon reports that this client doesn't know.
    #[serde(other)]
    Other,
}

impl PullFailureReason {
    /// The wording both clients show.
    pub fn user_text(self) -> String {
        let why = match self {
            Self::Timeout => "it took longer than 10 minutes",
            Self::Network => "no network connection",
            Self::DiskSpace => "not enough disk space",
            Self::Auth => "the registry needs you to sign in",
            Self::Other => "see aoe logs",
        };
        format!("Couldn't download the sandbox image: {why}.")
    }

    /// Network is checked before auth, so a connection error can't read as a sign-in problem.
    pub(crate) fn classify(stderr: &str) -> Self {
        let has = |phrases: &[&str]| phrases.iter().any(|p| stderr.contains(p));
        if has(&["no space left on device"]) {
            Self::DiskSpace
        } else if has(&["no such host", "dial tcp"]) {
            Self::Network
        } else if has(&[
            "pull access denied",
            "error from registry: denied",
            "unauthorized",
        ]) {
            Self::Auth
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PullState {
    Idle,
    Running(ProgressSnapshot),
    /// `digest` is the repo digest the runtime reports for the image just pulled, so a client can
    /// tell which update it installed; None where the runtime has none (Apple's) or can't say.
    Done {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
    },
    /// Ended by an explicit `cancel`; a pull its last waiter left ends `Idle`.
    Cancelled,
    /// `message` is `reason`'s shared wording; `error` is the runtime's output, for Details.
    Failed {
        reason: PullFailureReason,
        message: String,
        error: String,
    },
    /// A state a newer Daemon reports that this client doesn't know; never sent.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PullKey {
    pub operation: Operation,
    pub runtime: &'static str,
    pub image: String,
    /// `RuntimeBase::routing`: the same image on another engine is another operation.
    pub routing: Vec<(String, String)>,
}

/// In the key, so different operations on one image never share a result or a cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    Pull,
    Build,
    Save,
}

struct Flight {
    /// Tells this flight apart from a later one for the same key.
    id: u64,
    /// Cancelled when the last waiter leaves or on [`cancel`]; kills the runtime process.
    kill: CancellationToken,
    state: Mutex<FlightState>,
    finished: Condvar,
    progress: Mutex<Progress>,
    installed: Mutex<Option<String>>,
}

/// What a running pull is handed: the token that kills it, where its progress goes, and where
/// it says what it installed.
pub struct PullContext<'a> {
    pub kill: &'a CancellationToken,
    pub(crate) progress: &'a Mutex<Progress>,
    pub(crate) installed: &'a Mutex<Option<String>>,
}

impl PullContext<'_> {
    pub(crate) fn report(&self, update: LayerUpdate) {
        lock(self.progress).apply(update);
    }

    /// The digest a successful pull installed, for its `Done`.
    pub fn installed(&self, digest: Option<String>) {
        *lock(self.installed) = digest;
    }
}

struct FlightState {
    waiters: usize,
    outcome: Option<Result<()>>,
    /// Set by [`cancel`]: the pull ends `Cancelled` for every waiter.
    cancel_requested: bool,
}

/// Flight ids start from this process's start time in microseconds, so a restarted Daemon
/// doesn't hand out an id a client still holds. They stay below 2^53, so the dashboard's numbers
/// keep them exact.
static NEXT_FLIGHT: LazyLock<AtomicU64> = LazyLock::new(|| {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    AtomicU64::new(u64::try_from(started.as_micros()).unwrap_or(0))
});

impl Flight {
    /// Gives up one waiter's place; the last one out kills the pull. Returns whether it was last.
    fn leave(&self, state: &mut FlightState) -> bool {
        state.waiters -= 1;
        #[cfg(any(test, debug_assertions))]
        WAITER_CHANGES.notify_waiters();
        if state.waiters > 0 {
            return false;
        }
        self.kill.cancel();
        true
    }
}

enum Entry {
    Running(Arc<Flight>),
    /// The last flight's outcome, with its id, so a client can tell it from another's.
    Finished {
        state: PullState,
        flight: u64,
    },
}

static FLIGHTS: LazyLock<Mutex<HashMap<PullKey, Entry>>> = LazyLock::new(Mutex::default);

#[cfg(any(test, debug_assertions))]
static WAITER_CHANGES: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A caller's place in a running pull.
pub struct Waiter {
    flight: Arc<Flight>,
    image: String,
    /// Still counted in the flight's waiters.
    joined: bool,
}

/// Joins `key`'s running pull, or starts `pull` on its own thread when none is running.
pub fn join_with<F>(key: PullKey, pull: F) -> Waiter
where
    F: FnOnce(&PullContext) -> Result<()> + Send + 'static,
{
    let mut flights = lock(&FLIGHTS);
    if let Some(Entry::Running(flight)) = flights.get(&key) {
        let mut state = lock(&flight.state);
        // Under the flight's lock, so a pull its last waiter is killing can't gain a waiter.
        if !flight.kill.is_cancelled() {
            state.waiters += 1;
            #[cfg(any(test, debug_assertions))]
            WAITER_CHANGES.notify_waiters();
            return Waiter {
                flight: flight.clone(),
                image: key.image,
                joined: true,
            };
        }
    }
    let flight = Arc::new(Flight {
        id: NEXT_FLIGHT.fetch_add(1, Ordering::Relaxed),
        kill: CancellationToken::new(),
        state: Mutex::new(FlightState {
            waiters: 1,
            outcome: None,
            cancel_requested: false,
        }),
        finished: Condvar::new(),
        progress: Mutex::default(),
        installed: Mutex::default(),
    });
    flights.insert(key.clone(), Entry::Running(flight.clone()));
    drop(flights);
    #[cfg(any(test, debug_assertions))]
    WAITER_CHANGES.notify_waiters();
    let runner = flight.clone();
    let image = key.image.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let context = PullContext {
            kill: &runner.kill,
            progress: &runner.progress,
            installed: &runner.installed,
        };
        // A panic still finishes the flight; otherwise its waiters and every later joiner hang.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pull(&context)))
            .unwrap_or_else(|_| {
                Err(DockerError::ImagePullFailed {
                    runtime: key.runtime,
                    image: key.image.clone(),
                    detail: "the pull or build panicked".into(),
                    reason: PullFailureReason::Other,
                })
            });
        let duration_ms = started.elapsed().as_millis();
        match &outcome {
            Ok(()) => {
                tracing::info!(target: "containers.image", image = %key.image, runtime = key.runtime, ok = true, duration_ms, "image pull or build finished")
            }
            Err(error) => {
                tracing::warn!(target: "containers.image", image = %key.image, runtime = key.runtime, ok = false, duration_ms, %error, "image pull or build finished")
            }
        }
        let mut flights = lock(&FLIGHTS);
        // A pull started after this one was killed owns the entry now.
        if matches!(flights.get(&key), Some(Entry::Running(f)) if Arc::ptr_eq(f, &runner)) {
            let cancel_requested = lock(&runner.state).cancel_requested;
            match finished_state(&outcome, cancel_requested, lock(&runner.installed).clone()) {
                Some(state) => flights.insert(
                    key,
                    Entry::Finished {
                        state,
                        flight: runner.id,
                    },
                ),
                None => flights.remove(&key),
            };
        }
        drop(flights);
        #[cfg(any(test, debug_assertions))]
        WAITER_CHANGES.notify_waiters();
        lock(&runner.state).outcome = Some(outcome);
        runner.finished.notify_all();
    });
    Waiter {
        flight,
        image,
        joined: true,
    }
}

fn finished_state(
    outcome: &Result<()>,
    cancel_requested: bool,
    installed: Option<String>,
) -> Option<PullState> {
    match outcome {
        Ok(()) => Some(PullState::Done { digest: installed }),
        Err(DockerError::Cancelled(_)) if cancel_requested => Some(PullState::Cancelled),
        Err(DockerError::Cancelled(_)) => None,
        Err(error) => {
            let reason = match error {
                DockerError::ImagePullFailed { reason, .. } => *reason,
                _ => PullFailureReason::Other,
            };
            Some(PullState::Failed {
                reason,
                message: reason.user_text(),
                error: error.to_string(),
            })
        }
    }
}

impl Waiter {
    /// Waits for the pull. A cancelled caller leaves it running for the other waiters. The last
    /// one kills it and waits for the outcome, so no runtime process outlives the caller and a
    /// pull that finishes inside the kill's grace still counts.
    pub fn wait(mut self, cancel: &CancellationToken) -> Result<()> {
        let mut state = lock(&self.flight.state);
        loop {
            if let Some(outcome) = &state.outcome {
                return match outcome {
                    Ok(()) => Ok(()),
                    // A caller that cancelled too gets its own cancel; the others learn the pull was.
                    Err(DockerError::Cancelled(_))
                        if self.joined && state.cancel_requested && !cancel.is_cancelled() =>
                    {
                        Err(DockerError::PullCancelled(self.image.clone()))
                    }
                    Err(error) => Err(reissue(error)),
                };
            }
            if self.joined && cancel.is_cancelled() {
                self.joined = false;
                if !self.flight.leave(&mut state) {
                    return Err(DockerError::Cancelled(format!(
                        "wait for image {}",
                        self.image
                    )));
                }
            }
            state = self
                .flight
                .finished
                .wait_timeout(state, CANCEL_POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn flight_id(&self) -> u64 {
        self.flight.id
    }
}

/// A waiter dropped without `wait` leaves like a cancelled one, so it can't keep alive a pull
/// nobody waits for. It doesn't block for the outcome.
impl Drop for Waiter {
    fn drop(&mut self) {
        if !self.joined {
            return;
        }
        let mut state = lock(&self.flight.state);
        if state.outcome.is_none() {
            self.flight.leave(&mut state);
        }
    }
}

/// A copy of the shared outcome for one waiter; `DockerError` isn't `Clone`.
fn reissue(error: &DockerError) -> DockerError {
    match error {
        DockerError::ImagePullFailed {
            runtime,
            image,
            detail,
            reason,
        } => DockerError::ImagePullFailed {
            runtime,
            image: image.clone(),
            detail: detail.clone(),
            reason: *reason,
        },
        DockerError::LayerBuildFailed(reason) => DockerError::LayerBuildFailed(*reason),
        DockerError::ImageNotFound(image) => DockerError::ImageNotFound(image.clone()),
        DockerError::NotInstalled => DockerError::NotInstalled,
        DockerError::Cancelled(what) => DockerError::Cancelled(what.clone()),
        DockerError::DaemonNotRunning => DockerError::DaemonNotRunning,
        DockerError::PermissionDenied => DockerError::PermissionDenied,
        DockerError::IoError(io) => {
            DockerError::IoError(std::io::Error::new(io.kind(), io.to_string()))
        }
        other => DockerError::IoError(std::io::Error::other(other.to_string())),
    }
}

/// The running pull's state, or the last one's outcome.
#[cfg(any(test, debug_assertions))]
pub(crate) fn state(key: &PullKey) -> PullState {
    state_and_flight(key).0
}

/// [`state`], with the id of the pull it describes, running or finished, from the same
/// lookup: a client names a running one in a [`cancel`], and matches an outcome to the pull it
/// watched.
pub(crate) fn state_and_flight(key: &PullKey) -> (PullState, Option<u64>) {
    match lock(&FLIGHTS).get(key) {
        Some(Entry::Running(flight)) => (
            PullState::Running(lock(&flight.progress).snapshot()),
            Some(flight.id),
        ),
        Some(Entry::Finished { state, flight }) => (state.clone(), Some(*flight)),
        None => (PullState::Idle, None),
    }
}

/// `cancel` found another pull running than the one it was asked to cancel.
#[derive(Debug, PartialEq, Eq)]
pub struct Replaced;

/// The id of `key`'s running pull, to match against [`Waiter::flight_id`]. A killed pull has
/// none: [`join_with`] won't join it, so a match would stand for a pull nobody can join.
pub(crate) fn running_flight_id(key: &PullKey) -> Option<u64> {
    match lock(&FLIGHTS).get(key) {
        Some(Entry::Running(flight)) if !flight.kill.is_cancelled() => Some(flight.id),
        _ => None,
    }
}

/// Cancels `key`'s running pull for every waiter and waits up to `backstop` for it to end.
/// With `expected`, only that flight: another one running is left alone, checked under the same
/// lock as the kill. Returns that pull's state and id, not a retry's that started meanwhile;
/// still `Running` if the backstop passed first. With no running pull it is the state that
/// lookup found, with the id of the pull it is about, so a pull started just after reads as
/// neither cancelled nor running, and an outcome is never taken for another pull's.
pub(crate) fn cancel(
    key: &PullKey,
    expected: Option<u64>,
    backstop: Duration,
) -> std::result::Result<(PullState, Option<u64>), Replaced> {
    let flight = match lock(&FLIGHTS).get(key) {
        Some(Entry::Running(flight)) if expected.is_some_and(|id| id != flight.id) => {
            return Err(Replaced);
        }
        Some(Entry::Running(flight)) => {
            lock(&flight.state).cancel_requested = true;
            flight.kill.cancel();
            flight.clone()
        }
        Some(Entry::Finished { state, flight }) => return Ok((state.clone(), Some(*flight))),
        None => return Ok((PullState::Idle, None)),
    };
    let deadline = Instant::now() + backstop;
    let mut guard = lock(&flight.state);
    while guard.outcome.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        guard = flight
            .finished
            .wait_timeout(guard, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    let ended = guard.outcome.as_ref().map(|outcome| {
        finished_state(outcome, true, lock(&flight.installed).clone()).unwrap_or(PullState::Idle)
    });
    drop(guard);
    let state = ended.unwrap_or_else(|| PullState::Running(lock(&flight.progress).snapshot()));
    Ok((state, Some(flight.id)))
}

/// Holds a fake pull until its kill. After 10 s it fails the pull as timed out, so a kill that
/// never comes fails the test's outcome instead of leaving the flight stuck for the whole process.
#[cfg(any(test, debug_assertions))]
pub fn until_killed(kill: &CancellationToken) -> Result<()> {
    until_killed_within(kill, Duration::from_secs(10))
}

#[cfg(any(test, debug_assertions))]
fn until_killed_within(kill: &CancellationToken, limit: Duration) -> Result<()> {
    let give_up = Instant::now() + limit;
    while !kill.is_cancelled() {
        if Instant::now() >= give_up {
            return Err(DockerError::ImagePullFailed {
                runtime: "test",
                image: "fake".into(),
                detail: format!("the kill never came within {limit:?}"),
                reason: PullFailureReason::Timeout,
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// How many callers are waiting on `key`'s running pull; 0 when none is running.
#[cfg(any(test, debug_assertions))]
pub fn waiters_for_test(key: &PullKey) -> usize {
    match lock(&FLIGHTS).get(key) {
        Some(Entry::Running(flight)) => lock(&flight.state).waiters,
        _ => 0,
    }
}

/// Event-driven fixture observation, not a gate on the shared flight. Callers
/// provide their own deadline. Register before sampling to avoid a lost wake.
#[cfg(any(test, debug_assertions))]
pub async fn wait_for_waiters_for_test(key: &PullKey, expected: usize) {
    loop {
        let changed = WAITER_CHANGES.notified();
        tokio::pin!(changed);
        let _ = changed.as_mut().enable();
        if waiters_for_test(key) == expected {
            return;
        }
        changed.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    const DEADLINE: Duration = Duration::from_secs(10);

    /// Runs a blocking wait off the test thread so a hang fails the test.
    fn within<T: Send + 'static>(what: &str, wait: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            _ = done.send(wait());
        });
        result
            .recv_timeout(DEADLINE)
            .unwrap_or_else(|_| panic!("{what} did not finish within {DEADLINE:?}"))
    }

    fn key(runtime: &'static str, image: &str) -> PullKey {
        PullKey {
            operation: Operation::Pull,
            runtime,
            image: image.to_string(),
            routing: Vec::new(),
        }
    }

    fn failed(reason: PullFailureReason) -> DockerError {
        DockerError::ImagePullFailed {
            runtime: "Docker",
            image: "img".into(),
            detail: "stderr".into(),
            reason,
        }
    }

    #[test]
    fn requesters_share_one_pull_and_its_outcome() {
        let shared = key("Docker", "shared");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = |result: fn() -> Result<()>, release: Option<mpsc::Receiver<()>>| {
            let calls = calls.clone();
            move |_: &PullContext| {
                calls.fetch_add(1, Ordering::SeqCst);
                if let Some(release) = release {
                    release.recv().unwrap();
                }
                result()
            }
        };
        let (release, gate) = mpsc::channel();
        let first = join_with(
            shared.clone(),
            counted(|| Err(failed(PullFailureReason::Auth)), Some(gate)),
        );
        let second = join_with(shared.clone(), counted(|| Ok(()), None));
        assert!(matches!(state(&shared), PullState::Running(_)));
        release.send(()).unwrap();

        let never = CancellationToken::new();
        for waiter in [first, second] {
            let never = never.clone();
            assert!(matches!(
                within("a shared pull", move || waiter.wait(&never)),
                Err(DockerError::ImagePullFailed {
                    reason: PullFailureReason::Auth,
                    ..
                })
            ));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one runtime process");
        assert!(matches!(
            state(&shared),
            PullState::Failed {
                reason: PullFailureReason::Auth,
                ..
            }
        ));

        let other_runtime = join_with(key("Podman", "shared"), counted(|| Ok(()), None));
        assert!(within("another runtime's pull", move || other_runtime.wait(&never)).is_ok());
        let retry = join_with(shared.clone(), counted(|| Ok(()), None));
        assert!(within("a retry", move || retry.wait(&CancellationToken::new())).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 3, "per runtime, and a retry");
        assert_eq!(state(&shared), PullState::Done { digest: None });
    }

    #[test]
    fn a_cancelled_waiter_detaches_and_the_last_one_kills_the_pull() {
        let killed = key("Docker", "killed");
        let (token_tx, token_rx) = mpsc::channel();
        let (dying_tx, dying_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        // Sees the kill, then stays alive until the test lets it exit.
        let pull = move |pull: &PullContext| {
            let kill = pull.kill;
            token_tx.send(kill.clone()).unwrap();
            until_killed(kill)?;
            dying_tx.send(()).unwrap();
            exit_rx.recv().unwrap();
            Err(DockerError::Cancelled("pull".into()))
        };
        let first = join_with(killed.clone(), pull);
        let second = join_with(killed.clone(), |_: &PullContext| Ok(()));
        let kill = token_rx.recv_timeout(DEADLINE).expect("the pull starts");
        let cancelled = CancellationToken::new();
        cancelled.cancel();

        assert!(matches!(
            within("a detaching waiter", {
                let cancelled = cancelled.clone();
                move || first.wait(&cancelled)
            }),
            Err(DockerError::Cancelled(_))
        ));
        assert!(!kill.is_cancelled(), "another waiter still wants the pull");
        let (last_tx, last) = mpsc::channel();
        std::thread::spawn(move || last_tx.send(second.wait(&cancelled)));
        dying_rx
            .recv_timeout(DEADLINE)
            .expect("the last waiter kills the pull");

        let fresh = join_with(killed.clone(), |_: &PullContext| Ok(()));
        assert!(
            within("a newcomer's pull", move || fresh
                .wait(&CancellationToken::new()))
            .is_ok(),
            "a newcomer starts its own pull instead of joining a dying one"
        );
        // The pull is killed but has not exited, so the last waiter has nothing to return yet.
        assert!(
            last.recv_timeout(Duration::from_millis(200)).is_err(),
            "the last waiter waits for the kill"
        );
        exit_tx.send(()).unwrap();
        assert!(matches!(
            last.recv_timeout(DEADLINE).expect("the killed pull ends"),
            Err(DockerError::Cancelled(_))
        ));
        assert_eq!(
            state(&killed),
            PullState::Done { digest: None },
            "the killed pull leaves the newcomer's outcome alone"
        );
    }

    /// A cancel naming a flight kills only that one: a pull that replaced it keeps running.
    /// An outcome keeps its flight's id, in the state and in a cancel's answer, so it isn't
    /// taken for another pull's. Ids are seeded from the clock, so a restarted Daemon doesn't
    /// reuse a held one.
    #[test]
    fn a_cancel_naming_an_ended_flight_leaves_its_replacement_running() {
        let replaced = key("Docker", "replaced");
        let first = join_with(replaced.clone(), |_: &PullContext| Ok(()));
        let stale = first.flight_id();
        within("the first pull", move || {
            first.wait(&CancellationToken::new())
        })
        .unwrap();
        let done = PullState::Done { digest: None };
        assert_eq!(state_and_flight(&replaced), (done.clone(), Some(stale)));
        assert_eq!(
            cancel(&replaced, Some(stale), DEADLINE),
            Ok((done, Some(stale))),
            "a cancel of the ended pull answers with its outcome and its id"
        );
        let second = join_with(replaced.clone(), |pull: &PullContext| {
            until_killed(pull.kill)?;
            Err(DockerError::Cancelled("pull".into()))
        });
        let current = second.flight_id();
        assert_ne!(current, stale);
        assert_eq!(state_and_flight(&replaced).1, Some(current));
        // 2020-01-01 in microseconds: an unseeded counter starts at 0.
        assert!(stale > 1_577_836_800_000_000, "ids aren't seeded: {stale}");

        assert_eq!(cancel(&replaced, Some(stale), DEADLINE), Err(Replaced));
        // None once its kill is cancelled, which a killed pull's still-Running state can't show.
        assert_eq!(
            running_flight_id(&replaced),
            Some(current),
            "the stale cancel killed the replacement"
        );
        assert_eq!(
            cancel(&replaced, Some(current), DEADLINE),
            Ok((PullState::Cancelled, Some(current)))
        );
        assert_eq!(
            state_and_flight(&replaced),
            (PullState::Cancelled, Some(current)),
            "the replacement's outcome took the first one's id"
        );
        drop(second);
    }

    #[test]
    fn a_pull_and_a_build_of_one_tag_are_separate() {
        let pull_key = key("Docker", "both");
        let build_key = PullKey {
            operation: Operation::Build,
            ..pull_key.clone()
        };
        let (finish, finished) = mpsc::channel();
        let build = join_with(build_key.clone(), move |build: &PullContext| {
            finished.recv_timeout(DEADLINE).unwrap();
            assert!(
                !build.kill.is_cancelled(),
                "the pull's cancel hit the build"
            );
            Ok(())
        });
        let pull = join_with(pull_key.clone(), |pull: &PullContext| {
            until_killed(pull.kill)?;
            Err(DockerError::Cancelled("pull".into()))
        });
        let id = pull.flight_id();
        assert_eq!(
            cancel(&pull_key, None, DEADLINE),
            Ok((PullState::Cancelled, Some(id)))
        );
        assert!(matches!(
            within("the pull", move || pull.wait(&CancellationToken::new())),
            Err(DockerError::PullCancelled(_))
        ));
        finish.send(()).unwrap();
        within("the build", move || build.wait(&CancellationToken::new())).unwrap();
        assert_eq!(state(&pull_key), PullState::Cancelled);
    }

    #[test]
    fn a_panicking_pull_fails_its_waiters_and_frees_the_key() {
        let panicked = key("Docker", "panicked");
        let waiter = join_with(panicked.clone(), |_: &PullContext| -> Result<()> {
            panic!("runtime pull blew up")
        });
        assert!(matches!(
            within("a panicked pull's waiter", move || waiter
                .wait(&CancellationToken::new())),
            Err(DockerError::ImagePullFailed {
                reason: PullFailureReason::Other,
                ..
            })
        ));
        assert!(matches!(state(&panicked), PullState::Failed { .. }));

        let calls = Arc::new(AtomicUsize::new(0));
        let next = join_with(panicked.clone(), {
            let calls = calls.clone();
            move |_: &PullContext| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        assert!(within("the next pull", move || next
            .wait(&CancellationToken::new()))
        .is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a fresh flight ran");
        assert_eq!(state(&panicked), PullState::Done { digest: None });
    }

    #[test]
    fn each_stderr_fixture_reads_as_its_reason() {
        use PullFailureReason::*;
        for (fixture, text, reason) in [
            (
                "docker network",
                include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-network.txt"),
                Network,
            ),
            (
                "docker auth, Docker Hub",
                include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-auth-dockerhub.txt"),
                Auth,
            ),
            (
                "docker auth, ghcr.io",
                include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-auth-ghcr.txt"),
                Auth,
            ),
            (
                "disk space",
                include_str!("../../tests/fixtures/pull-stderr/source-quoted-disk-space.txt"),
                DiskSpace,
            ),
            (
                "docker other, tag not found",
                include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-other-not-found.txt"),
                Other,
            ),
            (
                // Synthetic: two real captures joined, so a failure carrying both phrase sets
                // reads as network, which is checked before auth.
                "synthetic: docker network, then auth ghcr.io",
                concat!(
                    include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-network.txt"),
                    include_str!("../../tests/fixtures/pull-stderr/docker-29.5.2-auth-ghcr.txt"),
                ),
                Network,
            ),
        ] {
            let stderr: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
            assert!(!stderr.is_empty(), "{fixture}");
            assert_eq!(
                PullFailureReason::classify(&stderr.join("\n")),
                reason,
                "{fixture}"
            );
        }
    }
}
