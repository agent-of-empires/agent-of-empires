//! One image pull per Container runtime and image in this process. Every caller waits on the
//! running pull as a waiter, so a second caller never starts a second runtime process.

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullFailureReason {
    Timeout,
    Network,
    DiskSpace,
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
pub(crate) struct PullKey {
    pub runtime: &'static str,
    pub image: String,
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
pub(crate) struct PullContext<'a> {
    pub kill: &'a CancellationToken,
    pub(crate) progress: &'a Mutex<Progress>,
    pub(crate) installed: &'a Mutex<Option<String>>,
}

impl PullContext<'_> {
    pub(crate) fn report(&self, update: LayerUpdate) {
        lock(self.progress).apply(update);
    }

    /// The digest a successful pull installed, for its `Done`.
    pub(crate) fn installed(&self, digest: Option<String>) {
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A caller's place in a running pull.
pub(crate) struct Waiter {
    flight: Arc<Flight>,
    image: String,
    /// Still counted in the flight's waiters.
    joined: bool,
}

/// Joins `key`'s running pull, or starts `pull` on its own thread when none is running.
pub(crate) fn join_with<F>(key: PullKey, pull: F) -> Waiter
where
    F: FnOnce(&PullContext) -> Result<()> + Send + 'static,
{
    let mut flights = lock(&FLIGHTS);
    if let Some(Entry::Running(flight)) = flights.get(&key) {
        let mut state = lock(&flight.state);
        // Under the flight's lock, so a pull its last waiter is killing can't gain a waiter.
        if !flight.kill.is_cancelled() {
            state.waiters += 1;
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
                    detail: "the pull panicked".into(),
                    reason: PullFailureReason::Other,
                })
            });
        let duration_ms = started.elapsed().as_millis();
        match &outcome {
            Ok(()) => {
                tracing::info!(target: "containers.image", image = %key.image, runtime = key.runtime, ok = true, duration_ms, "image pull finished")
            }
            Err(error) => {
                tracing::warn!(target: "containers.image", image = %key.image, runtime = key.runtime, ok = false, duration_ms, %error, "image pull finished")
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
    pub(crate) fn wait(mut self, cancel: &CancellationToken) -> Result<()> {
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
                    return Err(DockerError::Cancelled(format!("pull of {}", self.image)));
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

    pub(crate) fn flight_id(&self) -> u64 {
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
#[cfg(test)]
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

/// [`cancel`] found another pull running than the one it was asked to cancel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Replaced;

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
#[cfg(test)]
pub(crate) fn until_killed(kill: &CancellationToken) -> Result<()> {
    until_killed_within(kill, Duration::from_secs(10))
}

#[cfg(test)]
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
#[cfg(test)]
pub(crate) fn waiters_for_test(key: &PullKey) -> usize {
    match lock(&FLIGHTS).get(key) {
        Some(Entry::Running(flight)) => lock(&flight.state).waiters,
        _ => 0,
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
            let _ = done.send(wait());
        });
        result
            .recv_timeout(DEADLINE)
            .unwrap_or_else(|_| panic!("{what} did not finish within {DEADLINE:?}"))
    }

    fn key(runtime: &'static str, image: &str) -> PullKey {
        PullKey {
            runtime,
            image: image.to_string(),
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
    fn until_killed_gives_up_at_its_limit() {
        let killed = CancellationToken::new();
        killed.cancel();
        assert!(within("a killed wait", move || until_killed_within(
            &killed, DEADLINE
        ))
        .is_ok());
        let limit = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let never = CancellationToken::new();
        let outcome = within("an unkilled wait", move || {
            until_killed_within(&never, limit)
        });
        assert!(
            matches!(
                outcome,
                Err(DockerError::ImagePullFailed {
                    reason: PullFailureReason::Timeout,
                    ..
                })
            ),
            "{outcome:?}"
        );
        assert!(started.elapsed() >= limit);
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
    fn a_waiter_keeps_a_socket_error_variant_for_session_creation() {
        for (name, error) in [
            (
                "daemon",
                (|| DockerError::DaemonNotRunning) as fn() -> DockerError,
            ),
            ("permission", || DockerError::PermissionDenied),
        ] {
            let waiter = join_with(key("Docker", name), move |_: &PullContext| Err(error()));
            let got = within("a socket-error pull", move || {
                waiter.wait(&CancellationToken::new())
            });
            match (name, got) {
                ("daemon", Err(DockerError::DaemonNotRunning))
                | ("permission", Err(DockerError::PermissionDenied)) => {}
                (name, got) => panic!("{name}: {got:?}"),
            }
        }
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

    #[test]
    fn an_explicit_cancel_ends_the_pull_for_every_waiter_as_cancelled() {
        let cancelled = key("Docker", "explicit-cancel");
        let (started_tx, started) = mpsc::channel();
        let first = join_with(cancelled.clone(), move |pull: &PullContext| {
            started_tx.send(()).unwrap();
            until_killed(pull.kill)?;
            Err(DockerError::Cancelled("pull".into()))
        });
        let second = join_with(cancelled.clone(), |_: &PullContext| Ok(()));
        let own_cancel = join_with(cancelled.clone(), |_: &PullContext| Ok(()));
        started.recv_timeout(DEADLINE).expect("the pull starts");
        let waiting: Vec<_> = [first, second]
            .into_iter()
            .map(|waiter| {
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || tx.send(waiter.wait(&CancellationToken::new())));
                rx
            })
            .collect();

        let after = within("a cancel", {
            let cancelled = cancelled.clone();
            move || cancel(&cancelled, None, DEADLINE).unwrap().0
        });
        assert_eq!(after, PullState::Cancelled);
        for result in waiting {
            assert!(
                matches!(
                    result.recv_timeout(DEADLINE).expect("the waiter returns"),
                    Err(DockerError::PullCancelled(image)) if image == "explicit-cancel"
                ),
                "a waiter that didn't cancel learns the pull was cancelled"
            );
        }
        let cancelled_too = CancellationToken::new();
        cancelled_too.cancel();
        assert!(
            matches!(
                own_cancel.wait(&cancelled_too),
                Err(DockerError::Cancelled(_))
            ),
            "a waiter that cancelled as well gets its own cancel"
        );
        assert_eq!(
            cancel(&cancelled, None, DEADLINE).unwrap().0,
            PullState::Cancelled,
            "a repeat answers the same"
        );
        assert_eq!(
            cancel(&key("Docker", "never-pulled"), None, DEADLINE).unwrap(),
            (PullState::Idle, None)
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
            while !pull.kill.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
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
    fn a_killed_pull_is_not_joinable_and_cancel_answers_for_it_not_a_retry() {
        let retried = key("Docker", "cancel-then-retry");
        let (killed_tx, killed) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let first = join_with(retried.clone(), move |pull: &PullContext| {
            until_killed(pull.kill)?;
            killed_tx.send(()).unwrap();
            let _ = release.recv();
            Err(DockerError::Cancelled("pull".into()))
        });
        let first_id = first.flight_id();
        assert_eq!(running_flight_id(&retried), Some(first_id));
        let (answer_tx, answer) = mpsc::channel();
        std::thread::spawn({
            let retried = retried.clone();
            move || answer_tx.send(cancel(&retried, None, DEADLINE).unwrap())
        });
        killed
            .recv_timeout(DEADLINE)
            .expect("the cancel kills the pull");
        assert!(matches!(state(&retried), PullState::Running(_)));
        assert_eq!(
            running_flight_id(&retried),
            None,
            "a killed pull can't be joined, so it has no id to match"
        );

        let (retry_release_tx, retry_release) = mpsc::channel::<()>();
        let retry = join_with(retried.clone(), move |_: &PullContext| {
            let _ = retry_release.recv();
            Ok(())
        });
        assert_ne!(retry.flight_id(), first_id);
        release_tx.send(()).unwrap();
        assert_eq!(
            answer.recv_timeout(DEADLINE).expect("the cancel returns"),
            (PullState::Cancelled, Some(first_id)),
            "Cancel answers for the pull it cancelled, not the retry"
        );
        assert!(matches!(state(&retried), PullState::Running(_)));
        retry_release_tx.send(()).unwrap();
        within("the released retry", move || {
            retry.wait(&CancellationToken::new())
        })
        .unwrap();
        drop(first);
    }

    #[test]
    fn a_waiter_dropped_without_waiting_leaves_the_last_cancel_to_kill() {
        let dropped = key("Docker", "dropped");
        let (token_tx, token_rx) = mpsc::channel();
        let first = join_with(dropped.clone(), move |pull: &PullContext| {
            let kill = pull.kill;
            token_tx.send(kill.clone()).unwrap();
            until_killed(kill)?;
            Err(DockerError::Cancelled("pull".into()))
        });
        let kill = token_rx.recv_timeout(DEADLINE).expect("the pull starts");
        drop(join_with(dropped.clone(), |_: &PullContext| Ok(())));
        let cancelled = CancellationToken::new();
        cancelled.cancel();

        assert!(matches!(
            within("the last waiter's cancel", move || first.wait(&cancelled)),
            Err(DockerError::Cancelled(_))
        ));
        assert!(
            kill.is_cancelled(),
            "the dropped waiter doesn't keep the pull alive"
        );
        assert_eq!(
            state(&dropped),
            PullState::Idle,
            "a pull its last waiter left isn't cancelled for anyone"
        );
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
