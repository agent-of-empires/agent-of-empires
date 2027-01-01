//! Per-session ownership of a structured-view runner.

use crate::time::Timestamp;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Registry generation and kernel birth identity of one runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RunnerIdentity {
    pub pid: u32,
    pub generation: u64,
    pub birth_fingerprint: Option<crate::process::ProcessBirthFingerprint>,
}

impl RunnerIdentity {
    pub fn unattested(pid: u32, generation: u64) -> Self {
        Self {
            pid,
            generation,
            birth_fingerprint: None,
        }
    }

    pub fn from_record(record: &crate::process::worker_registry::WorkerRecord) -> Self {
        Self {
            pid: record.pid,
            generation: record.generation,
            birth_fingerprint: record
                .runner_identity
                .as_ref()
                .map(crate::process::process_birth_fingerprint),
        }
    }

    pub fn owns_record(&self, record: &crate::process::worker_registry::WorkerRecord) -> bool {
        self.pid == record.pid
            && self.generation == record.generation
            && self.birth_fingerprint
                == record
                    .runner_identity
                    .as_ref()
                    .map(crate::process::process_birth_fingerprint)
    }
    pub fn disowns_record(&self, record: &crate::process::worker_registry::WorkerRecord) -> bool {
        !self.matches_record(record.pid, record.generation)
            || self
                .birth_fingerprint
                .zip(
                    record
                        .runner_identity
                        .as_ref()
                        .map(crate::process::process_birth_fingerprint),
                )
                .is_some_and(|(expected, current)| expected != current)
    }

    /// Legacy zero generations do not establish destructive authority.
    pub fn matches_record(&self, pid: u32, generation: u64) -> bool {
        self.pid == pid
            && (self.generation == 0 || generation == 0 || self.generation == generation)
    }
}

/// Frozen authority for native processes outside the runner's process group.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PrimeOwnership {
    #[default]
    Unresolved,
    NotPrime,
    Owned {
        runtime: Box<crate::process::prime::PrimeRuntime>,
    },
}

impl PrimeOwnership {
    pub(crate) fn from_record(record: &crate::process::worker_registry::WorkerRecord) -> Self {
        match &record.prime_runtime {
            Some(runtime) => Self::Owned {
                runtime: Box::new(runtime.clone()),
            },
            None if record.agent_key != "prime-agent" => Self::NotPrime,
            None => Self::Unresolved,
        }
    }

    pub(crate) fn ensure_stopped(&self) -> anyhow::Result<()> {
        match self {
            Self::NotPrime => Ok(()),
            Self::Owned { runtime } => runtime.verify_stopped(),
            Self::Unresolved => anyhow::bail!("Native runner ownership is unresolved"),
        }
    }

    pub(crate) fn retire(&self) -> anyhow::Result<()> {
        match self {
            Self::NotPrime => Ok(()),
            Self::Owned { runtime } => runtime.cleanup(),
            Self::Unresolved => anyhow::bail!("Native runner ownership is unresolved"),
        }
    }
}

/// Which code path is bringing a worker up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeKind {
    Attach,
    /// A spawn for a session with a stored ACP session id.
    Spawn,
    /// A spawn for a session that has no stored ACP session id yet.
    SpawnFirst,
}

impl ResumeKind {
    /// The spawn kind for a session: a first start until it has a stored ACP session id.
    pub fn spawn(has_stored_acp_session_id: bool) -> Self {
        if has_stored_acp_session_id {
            Self::Spawn
        } else {
            Self::SpawnFirst
        }
    }
}

/// When the current start was admitted, and whether it is a session's first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerStart {
    pub first_start: bool,
    pub started_at: Timestamp,
}

fn report_exit(
    status: std::io::Result<std::process::ExitStatus>,
    exited: &tokio::sync::watch::Sender<Option<String>>,
) {
    _ = exited.send(Some(match status {
        Ok(status) => status.to_string(),
        Err(error) => format!("wait failed: {error}"),
    }));
}

/// Authority token for one epoch of one session.
#[derive(Debug, Clone)]
pub struct Lease {
    session_id: String,
    epoch: u64,
    construction: Arc<Construction>,
}

#[derive(Debug, Clone)]
pub(crate) struct StopCompletion {
    pub(crate) reason: Option<String>,
    pub(crate) initiator: Option<String>,
    pub(crate) done: bool,
    pub(crate) terminal: StopTerminal,
}

/// Who publishes a stop's closing `Stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopTerminal {
    Publish,
    /// A restart carries the pending prompts to its replacement worker, which
    /// ends the turn. A later real stop takes this over.
    Handoff,
    /// Already published by whoever dropped the carried prompts.
    Published,
}

/// The conversation that the agent of a switch opened.
#[derive(Debug)]
pub struct SwitchConversation {
    pub id: String,
    /// Whether the transcript got a context reset for it.
    pub context_reset: bool,
}

/// How the agent of a switch started: the conversation it reported, or why it ended before that,
/// `None` when it was stopped or replaced.
pub type SwitchStart = Result<SwitchConversation, Option<crate::acp::acp_client::AcpError>>;

#[derive(Default)]
struct SwitchStartup {
    waiting: Option<tokio::sync::oneshot::Sender<SwitchStart>>,
    refused: bool,
}

#[repr(u8)]
enum ChildWait {
    Unowned,
    Pending,
    Reaped,
}

struct Construction {
    id: uuid::Uuid,
    cancellation: CancellationToken,
    retirement_authorized: std::sync::atomic::AtomicBool,
    constructor_finished: std::sync::atomic::AtomicBool,
    owned_child_wait: std::sync::atomic::AtomicU8,
    runner: Mutex<Option<RunnerIdentity>>,
    retired_proxy_runners: Mutex<[Option<RunnerIdentity>; 2]>,
    scopes: Mutex<Vec<crate::process::worker_registry::ScopeOwnership>>,
    admission: Mutex<Option<crate::acp::supervisor::LaunchAdmission>>,
    prime: Mutex<PrimeOwnership>,
    cancelled_before_birth: std::sync::atomic::AtomicBool,
    adapter_route: Mutex<Option<Arc<AdapterRetirementRoute>>>,
    adapter_delete_handled: std::sync::atomic::AtomicBool,
    stop_completion: Mutex<Option<StopCompletion>>,
    /// Prompts a restart hands to this launch's session.
    carried_prompts: Mutex<Option<crate::acp::acp_client::CarriedPrompts>>,
    retirement: crate::acp::supervisor::RetirementResources,
    exact_stop: Mutex<Option<ExactStop>>,
    previous_runner: Mutex<Option<RunnerIdentity>>,
    retire_previous: std::sync::atomic::AtomicBool,
    spawn_attestor:
        Mutex<Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<bool>>>>,
    /// Admission time, refreshed on installation so slow starts do not appear idle.
    idle_baseline_ms: std::sync::atomic::AtomicI64,
    /// Prompts admitted to this epoch; an idle stop observed before one is void.
    admissions: std::sync::atomic::AtomicU64,
    #[cfg(any(test, debug_assertions))]
    child_wait_completed: tokio::sync::watch::Sender<Option<bool>>,
    original_constructor_obligations: std::sync::atomic::AtomicUsize,
    original_constructor_notify: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    /// Admitted prompts whose publication has not settled yet.
    unsettled_admissions: std::sync::atomic::AtomicU64,
    /// A rate limit rejecting this launch belongs to its caller, which reads it from the error.
    defers_rate_limit_rejection: std::sync::atomic::AtomicBool,
    switched_from: Mutex<Option<crate::process::worker_registry::SwitchedFrom>>,
    /// Shared with the respawns of this launch, which can still report the conversation.
    switch_start: Arc<Mutex<SwitchStartup>>,
    retiring_for_switch: std::sync::atomic::AtomicBool,
}

impl Default for Construction {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            cancellation: CancellationToken::new(),
            retirement_authorized: std::sync::atomic::AtomicBool::new(true),
            runner: Mutex::default(),
            scopes: Mutex::default(),
            admission: Mutex::default(),
            prime: Mutex::default(),
            cancelled_before_birth: std::sync::atomic::AtomicBool::new(false),
            adapter_route: Mutex::default(),
            adapter_delete_handled: std::sync::atomic::AtomicBool::new(false),
            stop_completion: Mutex::default(),
            carried_prompts: Mutex::default(),
            retirement: crate::acp::supervisor::RetirementResources::default(),
            exact_stop: Mutex::default(),
            previous_runner: Mutex::default(),
            retire_previous: std::sync::atomic::AtomicBool::new(false),
            spawn_attestor: Mutex::default(),
            idle_baseline_ms: std::sync::atomic::AtomicI64::new(
                crate::time::Timestamp::now().as_millis(),
            ),
            admissions: std::sync::atomic::AtomicU64::new(0),
            unsettled_admissions: std::sync::atomic::AtomicU64::new(0),
            defers_rate_limit_rejection: std::sync::atomic::AtomicBool::new(false),
            switched_from: Mutex::default(),
            switch_start: Arc::default(),
            retiring_for_switch: std::sync::atomic::AtomicBool::new(false),
            constructor_finished: std::sync::atomic::AtomicBool::new(false),
            retired_proxy_runners: Mutex::default(),
            #[cfg(any(test, debug_assertions))]
            child_wait_completed: tokio::sync::watch::channel(None).0,
            original_constructor_obligations: std::sync::atomic::AtomicUsize::new(usize::MAX),
            original_constructor_notify: std::sync::OnceLock::new(),
            owned_child_wait: std::sync::atomic::AtomicU8::new(ChildWait::Unowned as u8),
        }
    }
}

struct ExactStop {
    runner: RunnerIdentity,
    grace: Duration,
    term_sent_at: Option<tokio::time::Instant>,
    driver_active: bool,
}

impl Construction {
    fn exact_stop(&self) -> std::sync::MutexGuard<'_, Option<ExactStop>> {
        self.exact_stop.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop_driver_active(&self) -> bool {
        self.exact_stop()
            .as_ref()
            .is_some_and(|stop| stop.driver_active)
    }
}

/// Losing a driver leaves the runner's TERM timing available to the reaper.
pub(crate) struct StopDriver(Arc<Construction>);

impl Drop for StopDriver {
    fn drop(&mut self) {
        if let Some(stop) = self.0.exact_stop().as_mut() {
            stop.driver_active = false;
        }
    }
}

impl std::fmt::Debug for Construction {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("Construction").finish_non_exhaustive()
    }
}

impl PartialEq for Lease {
    fn eq(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.epoch == other.epoch
            && self.producer_id() == other.producer_id()
    }
}

impl Eq for Lease {}
pub(crate) struct AdapterRetirementRoute {
    pub(crate) client: Arc<crate::acp::acp_client::AcpClient>,
    pub(crate) identity: RunnerIdentity,
    pub(crate) acp_id: String,
    pub(crate) adapter: String,
    pub(crate) gate: tokio::sync::Mutex<()>,
    pub(crate) retired: std::sync::atomic::AtomicBool,
}

/// Tracks actual original constructor work independently of Native authority and retirement.
pub(crate) struct OriginalConstructionObligation {
    construction: std::sync::Weak<Construction>,
    notify: Arc<tokio::sync::Notify>,
}

impl OriginalConstructionObligation {
    fn retain(construction: &Arc<Construction>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let notify = construction.original_constructor_notify.get()?.clone();
        let obligations = &construction.original_constructor_obligations;
        let mut active = obligations.load(Ordering::Acquire);
        loop {
            if active == 0 || active >= usize::MAX - 1 {
                return None;
            }
            match obligations.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => active = current,
            }
        }
        Some(Self {
            construction: Arc::downgrade(construction),
            notify,
        })
    }

    /// Fork only while this actual owner still holds its original obligation.
    pub(crate) fn fork(&self) -> Self {
        let construction = self
            .construction
            .upgrade()
            .expect("live constructor owner retains its original construction");
        Self::retain(&construction).expect("a live constructor obligation cannot be terminal")
    }
}

impl Drop for OriginalConstructionObligation {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        let Some(construction) = self.construction.upgrade() else {
            // No original observer remains. This is not evidence of completion.
            return;
        };
        let obligations = &construction.original_constructor_obligations;
        let mut active = obligations.load(Ordering::Acquire);
        let previous = loop {
            assert!(
                active > 0 && active < usize::MAX,
                "only an active constructor obligation can be released"
            );
            match obligations.compare_exchange_weak(
                active,
                active - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(previous) => break previous,
                Err(current) => active = current,
            }
        };
        if previous == 1 {
            self.notify.notify_waiters();
        }
    }
}

/// Holds an admission unsettled until its prompt's publication ends.
pub struct AdmissionGuard(Arc<Construction>);

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.0
            .unsettled_admissions
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl Lease {
    /// When this epoch was admitted or last became running, in ms since the Unix epoch.
    pub fn idle_baseline_ms(&self) -> i64 {
        self.construction
            .idle_baseline_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn admissions(&self) -> u64 {
        self.construction
            .admissions
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether an admitted prompt is still being published. Read after
    /// [`Self::admissions`]: an admission that count missed fails a stop
    /// observed with it, and one it saw is either settled or reported here.
    pub fn has_unsettled_admission(&self) -> bool {
        self.construction
            .unsettled_admissions
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_backdate_idle_baseline(&self, ms: i64) {
        self.construction
            .idle_baseline_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// The closing `Stopped` reason a stop asked for, published or not.
    #[cfg(any(test, debug_assertions))]
    pub fn test_stop_reason(&self) -> Option<String> {
        self.construction
            .stop_completion
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|debt| debt.reason.clone())
    }

    /// Whether the stop's closing `Stopped` is owed to the log, finished or not.
    #[cfg(any(test, debug_assertions))]
    pub fn test_stop_publishes(&self) -> Option<bool> {
        self.construction
            .stop_completion
            .lock()
            .unwrap()
            .as_ref()
            .map(|debt| debt.terminal == StopTerminal::Publish)
    }

    /// An attach observes the original runner until installation or an explicit stop.
    pub fn is_borrowed_attach(&self) -> bool {
        !self
            .construction
            .retirement_authorized
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn claim_runner_ownership(&self) {
        self.construction
            .retirement_authorized
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn drive_stop(&self, runner: RunnerIdentity, grace: Duration) -> StopDriver {
        *self.construction.exact_stop() = Some(ExactStop {
            runner,
            grace,
            term_sent_at: None,
            driver_active: true,
        });
        StopDriver(Arc::clone(&self.construction))
    }

    pub(crate) fn resume_stop_driver(&self) -> Option<StopDriver> {
        self.construction.exact_stop().as_mut()?.driver_active = true;
        Some(StopDriver(Arc::clone(&self.construction)))
    }

    pub(crate) fn stop_term_timing(
        &self,
        runner: RunnerIdentity,
    ) -> Option<(Duration, Option<tokio::time::Instant>)> {
        self.construction
            .exact_stop()
            .as_ref()
            .filter(|stop| stop.runner == runner)
            .map(|stop| (stop.grace, stop.term_sent_at))
    }

    pub(crate) fn note_stop_term_sent(&self, runner: RunnerIdentity) {
        if let Some(stop) = self
            .construction
            .exact_stop()
            .as_mut()
            .filter(|stop| stop.runner == runner)
        {
            stop.term_sent_at = Some(tokio::time::Instant::now());
        }
    }

    pub fn retirement(&self) -> &crate::acp::supervisor::RetirementResources {
        &self.construction.retirement
    }

    pub(crate) fn owe_stop_completion(&self, reason: Option<&str>) {
        self.owe_stop_completion_with(reason, StopTerminal::Publish);
    }

    pub(crate) fn owe_stop_completion_with(&self, reason: Option<&str>, terminal: StopTerminal) {
        self.owe_stop_completion_with_initiator(reason, None, terminal);
    }

    pub(crate) fn owe_stop_completion_with_initiator(
        &self,
        reason: Option<&str>,
        initiator: Option<&str>,
        terminal: StopTerminal,
    ) {
        let mut slot = self
            .construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match slot.as_mut() {
            None => {
                *slot = Some(StopCompletion {
                    reason: reason.map(str::to_owned),
                    initiator: initiator.map(str::to_owned),
                    done: false,
                    terminal,
                })
            }
            Some(debt) if debt.reason.is_none() && reason.is_some() => {
                debt.reason = reason.map(str::to_owned);
                debt.initiator = initiator.map(str::to_owned);
                debt.done = false;
                debt.terminal = terminal;
            }
            // A real stop replaces a handoff debt that never published.
            Some(debt)
                if reason.is_some()
                    && terminal == StopTerminal::Publish
                    && debt.terminal == StopTerminal::Handoff =>
            {
                debt.reason = reason.map(str::to_owned);
                debt.initiator = initiator.map(str::to_owned);
                debt.done = false;
                debt.terminal = StopTerminal::Publish;
            }
            // An inline publish settles a Publish debt; a Handoff debt never records it.
            Some(debt)
                if terminal == StopTerminal::Published
                    && debt.terminal == StopTerminal::Publish
                    && !debt.done =>
            {
                debt.terminal = StopTerminal::Published;
            }
            Some(_) => {}
        }
    }

    /// A claim whose write failed hands the Stopped back to the debt's retry.
    pub(crate) fn reopen_published_claim(&self) {
        let mut slot = self
            .construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(debt) = slot
            .as_mut()
            .filter(|debt| debt.terminal == StopTerminal::Published)
        {
            debt.terminal = StopTerminal::Publish;
            debt.done = false;
        }
    }

    pub fn carried_prompts(&self) -> Option<crate::acp::acp_client::CarriedPrompts> {
        self.construction
            .carried_prompts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_carried_prompts(&self, carried: crate::acp::acp_client::CarriedPrompts) {
        *self
            .construction
            .carried_prompts
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(carried);
    }

    pub(crate) fn pending_stop_completion(&self) -> Option<StopCompletion> {
        self.construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|debt| !debt.done)
            .cloned()
    }

    pub fn stop_completion_pending(&self) -> bool {
        self.construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|debt| !debt.done)
    }

    /// Marks the debt done only if it is still the one `handled` snapshots; a
    /// debt upgraded since stays pending for a retry.
    pub(crate) fn stop_completion_done_if(&self, handled: &StopCompletion) -> bool {
        let mut slot = self
            .construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match slot.as_mut() {
            Some(debt) if debt.terminal == handled.terminal && debt.reason == handled.reason => {
                debt.done = true;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn stop_completion_done(&self) {
        if let Some(debt) = self
            .construction
            .stop_completion
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            debt.done = true;
        }
    }

    pub(crate) fn previous_runner(&self) -> Option<RunnerIdentity> {
        *self
            .construction
            .previous_runner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Freeze the predecessor role, never a later registry observation.
    pub(crate) fn owe_previous_retirement(&self) {
        self.construction
            .retire_previous
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The original captured predecessor, only after its retirement debt is owed.
    pub fn retirement_previous_runner(&self) -> Option<RunnerIdentity> {
        self.construction
            .retire_previous
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| self.previous_runner())
            .flatten()
    }

    pub fn retirement_runners(&self) -> impl Iterator<Item = RunnerIdentity> {
        let current = self.spawned_runner().filter(|_| !self.is_borrowed_attach());
        let previous = self.retirement_previous_runner();
        [
            current,
            previous.filter(|previous| Some(*previous) != current),
        ]
        .into_iter()
        .flatten()
    }

    fn commit_owned_child_attestation(&self, candidate: RunnerIdentity) -> bool {
        if candidate.birth_fingerprint.is_none() {
            return false;
        }
        let mut runner = self
            .construction
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(current) = runner.as_mut() else {
            return false;
        };
        if current.pid != candidate.pid || current.generation != candidate.generation {
            return false;
        }
        match current.birth_fingerprint {
            None => {
                *current = candidate;
                true
            }
            Some(birth) => Some(birth) == candidate.birth_fingerprint,
        }
    }

    /// Keep an unattested child's PID reserved until its owner can sample birth.
    pub(crate) fn record_spawned_child(
        &self,
        mut child: tokio::process::Child,
        identity: RunnerIdentity,
        exited: tokio::sync::watch::Sender<Option<String>>,
    ) {
        {
            let mut runner = self
                .construction
                .runner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            assert!(runner.is_none(), "one physical child per construction");
            *runner = Some(identity);
            self.construction.owned_child_wait.store(
                ChildWait::Pending as u8,
                std::sync::atomic::Ordering::Release,
            );
        }
        #[cfg(any(test, debug_assertions))]
        let wait_completed = self.construction.child_wait_completed.clone();
        if identity.birth_fingerprint.is_some() {
            let construction = Arc::clone(&self.construction);
            tokio::spawn(async move {
                let outcome = child.wait().await;
                if outcome.is_ok() {
                    construction.owned_child_wait.store(
                        ChildWait::Reaped as u8,
                        std::sync::atomic::Ordering::Release,
                    );
                }
                #[cfg(any(test, debug_assertions))]
                {
                    _ = wait_completed.send_replace(Some(outcome.is_ok()));
                }
                report_exit(outcome, &exited);
            });
            return;
        }
        let (requests, mut receive) =
            tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<bool>>();
        *self
            .construction
            .spawn_attestor
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(requests);
        let owner = self.clone();
        tokio::spawn(async move {
            // No wait, try_wait or Child drop may precede a successful sample.
            while let Some(reply) = receive.recv().await {
                let attested = crate::process::process_birth_identity(identity.pid)
                    .ok()
                    .flatten()
                    .map(|birth| RunnerIdentity {
                        pid: identity.pid,
                        generation: identity.generation,
                        birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
                    })
                    .is_some_and(|candidate| owner.commit_owned_child_attestation(candidate));
                _ = reply.send(attested);
                if attested {
                    break;
                }
            }
            let outcome = child.wait().await;
            if outcome.is_ok() {
                owner.construction.owned_child_wait.store(
                    ChildWait::Reaped as u8,
                    std::sync::atomic::Ordering::Release,
                );
            }
            #[cfg(any(test, debug_assertions))]
            {
                _ = wait_completed.send_replace(Some(outcome.is_ok()));
            }
            report_exit(outcome, &exited);
        });
    }

    /// Retire the failed proxy birth without transferring a frozen Stop to the retry.
    pub(crate) fn release_torn_down_runner(&self) {
        {
            let mut runner = self
                .construction
                .runner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut retired = self
                .construction
                .retired_proxy_runners
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let entry = retired
                .iter_mut()
                .find(|entry| entry.is_none())
                .expect("a constructor may retry the updated proxy and then boot without it");
            *entry = Some(
                runner
                    .take()
                    .expect("a proxy retry requires a retired physical runner"),
            );
            self.construction.owned_child_wait.store(
                ChildWait::Unowned as u8,
                std::sync::atomic::Ordering::Release,
            );
        }
        *self
            .construction
            .spawn_attestor
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub async fn attest_runner(&self) -> bool {
        let Some(current) = self.spawned_runner() else {
            return true;
        };
        if current.birth_fingerprint.is_some() {
            return true;
        }
        let sender = self
            .construction
            .spawn_attestor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let Some(sender) = sender else {
            return false;
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        if sender.send(reply).is_err() {
            return false;
        }
        response.await.unwrap_or(false)
    }

    pub(crate) fn record_adapter_route(&self, route: AdapterRetirementRoute) {
        let mut slot = self
            .construction
            .adapter_route
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(Arc::new(route));
        }
    }

    pub(crate) fn adapter_route(&self) -> Option<Arc<AdapterRetirementRoute>> {
        self.construction
            .adapter_route
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn mark_switch_predecessor(&self) {
        self.construction
            .retiring_for_switch
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn retiring_for_switch(&self) -> bool {
        self.construction
            .retiring_for_switch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn producer_id(&self) -> uuid::Uuid {
        self.construction.id
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.construction.cancellation
    }

    /// A rate limit rejecting this launch publishes no park and wakes nothing: the caller owns
    /// the outcome. Only this lease's launch is affected, never a newer one of the session.
    pub fn defer_rate_limit_rejection(&self) {
        self.construction
            .defers_rate_limit_rejection
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn defers_rate_limit_rejection(&self) -> bool {
        self.construction
            .defers_rate_limit_rejection
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn note_switch(
        &self,
        from: crate::process::worker_registry::SwitchedFrom,
    ) -> tokio::sync::oneshot::Receiver<SwitchStart> {
        *self
            .construction
            .switched_from
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(from);
        let (sender, started) = tokio::sync::oneshot::channel();
        *self
            .construction
            .switch_start
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = SwitchStartup {
            waiting: Some(sender),
            refused: false,
        };
        started
    }

    pub(crate) fn note_switch_refusal(&self) {
        let mut startup = self
            .construction
            .switch_start
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if startup.waiting.is_some() {
            startup.refused = true;
        }
    }

    /// An attested load refusal was resolved while this switch was waiting.
    pub fn switch_refused(&self) -> bool {
        self.construction
            .switch_start
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .refused
    }

    /// Whether a switch still waits for this launch to start its agent.
    pub fn switch_awaits_start(&self) -> bool {
        self.construction
            .switch_start
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .waiting
            .is_some()
    }

    /// Answers the switch that waits for this launch, if one does. Only the first answer counts.
    pub(crate) fn answer_switch(&self, start: SwitchStart) {
        let waiting = self
            .construction
            .switch_start
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .waiting
            .take();
        if let Some(waiting) = waiting {
            _ = waiting.send(start);
        }
    }

    pub fn switched_from(&self) -> Option<crate::process::worker_registry::SwitchedFrom> {
        self.construction
            .switched_from
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_admission(&self, admission: Option<crate::acp::supervisor::LaunchAdmission>) {
        let mut captured = self
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if captured.is_none() {
            *captured = admission;
        }
    }

    pub fn admission(&self) -> Option<crate::acp::supervisor::LaunchAdmission> {
        self.construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn constructor_finished(&self) -> bool {
        self.construction
            .constructor_finished
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Arm one actual admitted original; aliases and captured-stop recreation never arm it.
    pub(crate) fn begin_original_constructor(
        &self,
        notify: Arc<tokio::sync::Notify>,
    ) -> OriginalConstructionObligation {
        use std::sync::atomic::Ordering;
        assert!(
            self.construction
                .original_constructor_notify
                .set(notify.clone())
                .is_ok(),
            "each original constructor is armed exactly once"
        );
        assert_eq!(
            self.construction
                .original_constructor_obligations
                .compare_exchange(usize::MAX, 1, Ordering::AcqRel, Ordering::Acquire,),
            Ok(usize::MAX),
            "completed original construction cannot be reopened"
        );
        OriginalConstructionObligation {
            construction: Arc::downgrade(&self.construction),
            notify,
        }
    }

    /// An SDK/deferred child can retain only an already active original.
    pub(crate) fn retain_original_constructor(&self) -> Option<OriginalConstructionObligation> {
        OriginalConstructionObligation::retain(&self.construction)
    }

    /// NeverStarted is deliberately not completed. This proves no physical or metadata fact.
    pub fn original_constructor_completed(&self) -> bool {
        self.construction
            .original_constructor_obligations
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_child_wait_completed(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        self.construction.child_wait_completed.subscribe()
    }

    pub fn native_scope(
        &self,
    ) -> anyhow::Result<Option<crate::acp::state::NativeObservationScope>> {
        let admission = self
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match admission.as_ref() {
            None => Ok(None),
            Some(admission) => admission
                .native_scope
                .clone()
                .map(Some)
                .ok_or_else(|| anyhow::anyhow!("native observation scope is unavailable")),
        }
    }

    pub(crate) fn bind_establishment_admission(
        &self,
        prepared: &crate::acp::supervisor::LaunchAdmission,
    ) -> bool {
        let mut admission = self
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(current) = admission.as_mut() else {
            return false;
        };
        let (Some(old), Some(new), Some(source), Some(destination)) = (
            current.establishment.as_ref(),
            prepared.establishment.as_ref(),
            current.native_scope.as_ref(),
            prepared.native_scope.as_ref(),
        ) else {
            return false;
        };
        if !old.same_attempt(new)
            || old.context != new.context
            || old.generation != new.generation
            || old.destination != new.destination
            || new.producer != Some(self.producer_id())
            || old
                .producer
                .is_some_and(|producer| producer != self.producer_id())
            || source.context != destination.context
            || source.choice != destination.choice
            || current.generation != prepared.generation
            || !Arc::ptr_eq(&current.store, &prepared.store)
        {
            return false;
        }
        current.establishment = prepared.establishment.clone();
        current.native_scope = prepared.native_scope.clone();
        true
    }

    fn replace_fresh_admission(
        &self,
        expected: &crate::acp::supervisor::LaunchAdmission,
        prepared: crate::acp::supervisor::LaunchAdmission,
    ) -> bool {
        use crate::acp::establishment::{EstablishmentOrigin, EstablishmentTarget};
        self.replace_applied_admission(expected, prepared, None, |attempt| {
            attempt.origin == EstablishmentOrigin::LiveFresh
                && attempt.target == EstablishmentTarget::New
        })
    }

    pub(crate) fn bind_crash_reload_admission(
        &self,
        expected: &crate::acp::supervisor::LaunchAdmission,
        prepared: crate::acp::supervisor::LaunchAdmission,
        terminal: Option<crate::acp::state::NativeEventOrigin>,
    ) -> bool {
        use crate::acp::establishment::{EstablishmentOrigin, EstablishmentTarget};
        self.replace_applied_admission(expected, prepared, terminal, |attempt| {
            attempt.origin == EstablishmentOrigin::Selection
                && attempt.preimage.same_selection(&attempt.destination)
                && matches!(&attempt.target, EstablishmentTarget::Load { session_id, import: false }
                    if attempt.preimage.acp_session_id.as_ref() == Some(session_id))
        })
    }

    fn replace_applied_admission(
        &self,
        expected: &crate::acp::supervisor::LaunchAdmission,
        prepared: crate::acp::supervisor::LaunchAdmission,
        terminal: Option<crate::acp::state::NativeEventOrigin>,
        accepts: impl FnOnce(&crate::acp::establishment::EstablishmentAttempt) -> bool,
    ) -> bool {
        use crate::acp::establishment::AuthorityPhase;
        let mut slot = self
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(current) = slot.as_ref() else {
            return false;
        };
        let (Some(new), Some(source), Some(expected_scope), Some(destination)) = (
            prepared.establishment.as_ref(),
            current.native_scope.as_ref(),
            expected.native_scope.as_ref(),
            prepared.native_scope.as_ref(),
        ) else {
            return false;
        };
        let Some(old_authority) = source
            .choice
            .as_ref()
            .and_then(|choice| choice.authority)
            .filter(|authority| authority.phase == AuthorityPhase::Applied)
        else {
            return false;
        };
        let same_namespace = match (&current.namespace, &prepared.namespace, &expected.namespace) {
            (None, None, None) => true,
            (Some(current), Some(prepared), Some(expected)) => {
                Arc::ptr_eq(current, prepared) && Arc::ptr_eq(current, expected)
            }
            _ => false,
        };
        let same_context = if current.generation == prepared.generation {
            new.context == source.context
        } else {
            terminal.is_some_and(|origin| {
                prepared.generation > current.generation
                    && origin.generation == prepared.generation
                    && origin.context == new.context
                    && origin.attempt_id == old_authority.id
                    && origin.owner.is_some()
                    && origin.owner == self.previous_runner()
            })
        };
        if self.cancellation().is_cancelled()
            || !same_namespace
            || !same_context
            || !Arc::ptr_eq(&current.store, &expected.store)
            || !Arc::ptr_eq(&current.store, &prepared.store)
            || current.generation != expected.generation
            || current.establishment != expected.establishment
            || source.context != expected_scope.context
            || source.choice != expected_scope.choice
            || new.id == old_authority.id
            || !accepts(new)
            || new.producer != Some(self.producer_id())
            || new.profile != current.store.storage().profile()
            || new.session_id != self.session_id()
            || current
                .establishment
                .as_ref()
                .is_some_and(|old| old.id != old_authority.id || old.created_at != new.created_at)
            || new.generation != prepared.generation
            || new.source_context != new.context
            || !source.choice.as_ref().is_some_and(|choice| {
                choice
                    .authority
                    .is_some_and(|authority| authority == old_authority)
                    && choice.as_ref() == &new.preimage
            })
            || destination.context != new.context
            || !destination.choice.as_ref().is_some_and(|choice| {
                choice.as_ref() == &new.destination
                    && choice.authority.is_some_and(|authority| {
                        authority.id == new.id && authority.phase == AuthorityPhase::Pending
                    })
            })
        {
            return false;
        }
        *slot = Some(prepared);
        true
    }

    pub(crate) fn resolve_establishment_scope(
        &self,
        source: &crate::acp::state::NativeObservationScope,
        destination: crate::acp::state::NativeObservationScope,
        generation: u64,
    ) -> bool {
        let mut admission = self
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(admission) = admission.as_mut() else {
            return false;
        };
        let Some(current) = admission.native_scope.as_ref() else {
            return false;
        };
        if current.context != source.context || current.choice != source.choice {
            return false;
        }
        admission.generation = generation;
        admission.native_scope = Some(destination);
        true
    }

    pub fn owned_child_wait_pending(&self) -> bool {
        self.construction
            .owned_child_wait
            .load(std::sync::atomic::Ordering::Acquire)
            == ChildWait::Pending as u8
    }

    pub(crate) fn owned_child_reaped(&self) -> bool {
        self.construction
            .owned_child_wait
            .load(std::sync::atomic::Ordering::Acquire)
            == ChildWait::Reaped as u8
    }

    pub(crate) fn has_retired_proxy_birth(&self) -> bool {
        self.construction
            .retired_proxy_runners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(Option::is_some)
    }

    pub fn captured_retired_proxy(&self, captured: RunnerIdentity) -> bool {
        self.construction
            .retired_proxy_runners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .flatten()
            .any(|retired| {
                captured.pid == retired.pid
                    && captured.generation == retired.generation
                    && captured
                        .birth_fingerprint
                        .is_none_or(|birth| retired.birth_fingerprint == Some(birth))
            })
    }

    pub fn record_scope(&self, scope: crate::process::worker_registry::ScopeOwnership) {
        let mut scopes = self
            .construction
            .scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }

    pub fn scopes(&self) -> Vec<crate::process::worker_registry::ScopeOwnership> {
        self.construction
            .scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn lock_birth(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<crate::process::worker_registry::ScopeOwnership>> {
        self.construction
            .scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Freeze adopted identity; metadata cannot upgrade an existing birth.
    pub fn record_runner(&self, identity: RunnerIdentity) -> bool {
        let mut runner = self
            .construction
            .runner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match *runner {
            None => {
                *runner = Some(identity);
                true
            }
            Some(current) => current == identity,
        }
    }

    pub fn spawned_runner(&self) -> Option<RunnerIdentity> {
        let _birth = self.lock_birth();
        *self
            .construction
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn record_prime(&self, ownership: PrimeOwnership) {
        let mut prime = self
            .construction
            .prime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.was_cancelled_before_birth() {
            *prime = ownership;
        }
    }

    pub fn prime(&self) -> PrimeOwnership {
        self.construction
            .prime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn constructed_ownership(&self) -> (Option<RunnerIdentity>, PrimeOwnership) {
        let _birth = self.lock_birth();
        let identity = *self
            .construction
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (identity, self.prime())
    }

    fn cancel_before_birth(&self) -> bool {
        self.cancellation().cancel();
        self.seal_unborn()
    }

    /// Keep a born construction untouched when a caller can only abandon an unborn one.
    fn seal_unborn(&self) -> bool {
        let _birth = self.lock_birth();
        if self
            .construction
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
        {
            return false;
        }
        self.cancellation().cancel();
        let mut prime = self
            .construction
            .prime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *prime = PrimeOwnership::NotPrime;
        self.construction
            .cancelled_before_birth
            .store(true, std::sync::atomic::Ordering::Release);
        true
    }

    pub fn was_cancelled_before_birth(&self) -> bool {
        self.construction
            .cancelled_before_birth
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Public lifecycle state, surfaced as `acp_worker_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerPhase {
    Absent,
    Resuming,
    Running,
    Stopping,
}

#[derive(Debug)]
enum Phase {
    Starting {
        kind: ResumeKind,
        /// Wall clock, so it survives a client reload. A daemon restart that
        /// re-adopts a starting worker admits again and resets it.
        started_at: Timestamp,
        cancel: Option<String>,
    },
    Running {
        identity: Option<RunnerIdentity>,
    },
    Respawning {
        started_at: Timestamp,
        cancel: Option<String>,
    },
    Stopping {
        /// Teardown attempts already made under this epoch.
        attempts: u32,
        /// When this teardown was claimed, so one whose driver went away
        /// (a dropped request future) can be reclaimed by the retry pass.
        since: Instant,
    },
    TeardownRetry {
        identity: Option<RunnerIdentity>,
        attempts: u32,
    },
    RetirementComplete,
}

#[derive(Debug)]
struct Entry {
    epoch: u64,
    phase: Phase,
    delete_adapter_state: bool,
    journal_ack_required: bool,
    construction: Arc<Construction>,
    /// An explicit stop, or a failed first launch, owes a scope sweep before
    /// the settle. Kept through retries, so a reclaimed teardown sweeps too.
    sweep_owed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitError {
    /// A worker is running or another task is mid-resume.
    AlreadyPresent,
    /// A previous runner has not been proven dead yet.
    TeardownPending,
    /// A stop was asked of a resume that then failed before it installed;
    /// the stop stands against this one admission (the reconciler's
    /// fallback), carrying its reason.
    Cancelled(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Stale,
    /// A stop arrived while the worker was coming up.
    Cancelled {
        reason: String,
    },
}

#[derive(Debug)]
pub enum StopDecision {
    NotOwned,
    /// The in-flight resume or respawn will tear down what it built.
    CancelRequested,
    /// The caller now owns teardown of the running worker.
    TearDown {
        lease: Lease,
        identity: Option<RunnerIdentity>,
    },
    AlreadyStopping,
}

/// Runtime process-group signalling and exit proof.
pub trait ProcessControl: Send + Sync + 'static {
    fn is_alive(&self, identity: RunnerIdentity) -> bool;
    /// Snapshots the runner's descendants before anything can reparent them.
    fn capture_stop(&self, _identity: RunnerIdentity) {}
    /// Whether TERM completed without a signalling error.
    fn terminate_group(&self, identity: RunnerIdentity) -> bool;
    fn kill_group(&self, identity: RunnerIdentity);
    fn forget(&self, identity: RunnerIdentity);
    /// Retire only captured scopes and prove them empty; failure retains the lease.
    fn release_scope(
        &self,
        session_id: &str,
        scopes: &[crate::process::worker_registry::ScopeOwnership],
    ) -> bool;
    fn scopes_stopped(
        &self,
        session_id: &str,
        scopes: &[crate::process::worker_registry::ScopeOwnership],
    ) -> bool;
}

#[derive(Default)]
pub struct SystemProcessControl {
    guards: std::sync::Mutex<HashMap<RunnerIdentity, Arc<crate::process::RunnerProcessGuard>>>,
    reported_liveness_errors: Mutex<HashSet<RunnerIdentity>>,
}

impl SystemProcessControl {
    fn with_guard<T>(
        &self,
        identity: RunnerIdentity,
        action: impl FnOnce(&crate::process::RunnerProcessGuard) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let guard = {
            let mut guards = self
                .guards
                .lock()
                .map_err(|_| anyhow::anyhow!("runner guard lock poisoned"))?;
            if let std::collections::hash_map::Entry::Vacant(entry) = guards.entry(identity) {
                entry.insert(Arc::new(crate::process::RunnerProcessGuard::capture(
                    identity.pid,
                    identity.birth_fingerprint,
                )?));
            }
            Arc::clone(&guards[&identity])
        };
        action(&guard)
    }
}

impl ProcessControl for SystemProcessControl {
    fn is_alive(&self, identity: RunnerIdentity) -> bool {
        if identity.pid == 0 {
            return false;
        }
        match self.with_guard(identity, |guard| guard.stop_executing()) {
            Ok(alive) => alive,
            Err(error) => {
                let first = self
                    .reported_liveness_errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(identity);
                if first {
                    tracing::warn!(
                        target: "acp.supervisor",
                        pid = identity.pid,
                        generation = identity.generation,
                        error = %format_args!("{error:#}"),
                        "runner liveness probe failed; treating as alive"
                    );
                }
                true
            }
        }
    }

    fn capture_stop(&self, identity: RunnerIdentity) {
        if identity.pid == 0 {
            return;
        }
        _ = self.with_guard(identity, |guard| {
            guard.capture_stop();
            Ok(())
        });
    }

    fn terminate_group(&self, identity: RunnerIdentity) -> bool {
        match self.with_guard(identity, |guard| guard.signal_stop(libc::SIGTERM)) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(pid = identity.pid, %error, "runner termination unproven");
                false
            }
        }
    }

    fn kill_group(&self, identity: RunnerIdentity) {
        if let Err(error) = self.with_guard(identity, |guard| guard.signal_stop(libc::SIGKILL)) {
            tracing::warn!(pid = identity.pid, %error, "runner termination unproven");
        }
    }

    fn forget(&self, identity: RunnerIdentity) {
        if let Ok(mut guards) = self.guards.lock() {
            guards.remove(&identity);
        }
        self.reported_liveness_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&identity);
    }

    fn release_scope(
        &self,
        session_id: &str,
        scopes: &[crate::process::worker_registry::ScopeOwnership],
    ) -> bool {
        scopes
            .iter()
            .all(|scope| crate::process::systemd::retire_scope(session_id, scope).is_ok())
    }

    fn scopes_stopped(
        &self,
        session_id: &str,
        scopes: &[crate::process::worker_registry::ScopeOwnership],
    ) -> bool {
        scopes
            .iter()
            .all(|scope| crate::process::systemd::scope_stopped(session_id, scope).unwrap_or(false))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    /// Process-group exit and registry cleanup were proven.
    Proven,
    /// Exit or registry ownership is unproven; retain the lease and retry.
    Unproven(Option<RunnerIdentity>),
}

/// Pending teardown a retry pass should drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryClaim {
    pub lease: Lease,
    /// `None` when the runner identity could not be read or recovered.
    pub identity: Option<RunnerIdentity>,
    pub attempts: u32,
}

#[derive(Default)]
struct SessionEpochs {
    slot: u64,
    runner: u64,
}

pub struct LifecycleTable {
    entries: HashMap<String, Entry>,
    /// Also the generation stamped on the next spawned runner, so it must
    /// stay unique across daemon restarts; the supervisor seeds it from
    /// the wall clock.
    next_epoch: u64,
    /// Keep the slot epoch even after detach. It is not the physical runner's generation.
    epochs: HashMap<String, SessionEpochs>,
    /// Stops asked of resumes that were abandoned before they installed,
    /// consumed by the next `admit` so the reconciler cannot spawn over
    /// the user's stop.
    stale_cancels: HashMap<String, String>,
}

impl LifecycleTable {
    pub fn new(seed_epoch: u64) -> Self {
        Self {
            entries: HashMap::new(),
            next_epoch: seed_epoch.max(1),
            epochs: HashMap::new(),
            stale_cancels: HashMap::new(),
        }
    }

    /// Next epoch.
    fn mint(&mut self, session_id: &str, stamped: bool) -> u64 {
        let epoch = self.next_epoch;
        self.next_epoch += 1;
        let epochs = self.epochs.entry(session_id.to_owned()).or_default();
        epochs.slot = epoch;
        if stamped {
            epochs.runner = epochs.runner.max(epoch);
        }
        epoch
    }

    fn lease(&self, session_id: &str, epoch: u64) -> Lease {
        Lease {
            session_id: session_id.to_string(),
            epoch,
            construction: Arc::clone(&self.entries[session_id].construction),
        }
    }

    pub(crate) fn is_starting_spawn(&self, lease: &Lease) -> bool {
        self.entries.get(lease.session_id()).is_some_and(|entry| {
            entry.epoch == lease.epoch()
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && match &entry.phase {
                    Phase::Starting { kind, .. } => *kind != ResumeKind::Attach,
                    _ => false,
                }
        })
    }
    /// Marks a launch as a switch of `row`, which is saved only once the agent runs: when the
    /// receiver gets its conversation.
    pub fn note_switch(
        &mut self,
        lease: &Lease,
        row: &crate::session::Instance,
    ) -> tokio::sync::oneshot::Receiver<SwitchStart> {
        lease.note_switch(crate::process::worker_registry::SwitchedFrom::of(row))
    }

    pub fn current_lease(&self, session_id: &str) -> Option<Lease> {
        self.entries
            .get(session_id)
            .map(|entry| self.lease(session_id, entry.epoch))
    }

    /// Caller has committed the exact native Fresh CAS outside this table.
    /// No new lease, producer, actor, store, or projection is introduced here.
    pub(crate) fn replace_live_fresh_admission(
        &self,
        lease: &Lease,
        owner: RunnerIdentity,
        expected: &crate::acp::supervisor::LaunchAdmission,
        prepared: crate::acp::supervisor::LaunchAdmission,
    ) -> bool {
        let Some(entry) = self.entries.get(lease.session_id()) else {
            return false;
        };
        if entry.epoch != lease.epoch()
            || !Arc::ptr_eq(&entry.construction, &lease.construction)
            || !matches!(entry.phase, Phase::Running { identity: Some(current) } if current == owner)
            || owner.birth_fingerprint.is_none()
            || !lease.constructor_finished()
            || lease.cancellation().is_cancelled()
            || lease.stop_completion_pending()
            || entry.journal_ack_required
            || lease.retirement().binding_checkpoint().is_some()
            || lease.retirement().has_deferred()
            || lease.retirement().deferred_is_claimed()
        {
            return false;
        }
        lease.replace_fresh_admission(expected, prepared)
    }
    pub fn owned_leases(&self) -> Vec<Lease> {
        self.entries
            .keys()
            .filter_map(|id| self.current_lease(id))
            .collect()
    }
    fn current(&mut self, lease: &Lease) -> Option<&mut Entry> {
        self.entries.get_mut(&lease.session_id).filter(|entry| {
            entry.epoch == lease.epoch && Arc::ptr_eq(&entry.construction, &lease.construction)
        })
    }

    /// Record a generation observed on disk so marker authority tracks
    /// runners this daemon did not spawn.
    pub fn note_generation(&mut self, session_id: &str, generation: u64) {
        let epochs = self.epochs.entry(session_id.to_owned()).or_default();
        epochs.runner = epochs.runner.max(generation);
    }

    pub fn forget_stale_cancel(&mut self, session_id: &str) {
        self.stale_cancels.remove(session_id);
    }

    pub fn forget(&mut self, session_id: &str) -> bool {
        if self.entries.contains_key(session_id) {
            return false;
        }
        self.epochs.remove(session_id);
        self.stale_cancels.remove(session_id);
        true
    }

    pub fn last_generation(&self, session_id: &str) -> u64 {
        self.epochs
            .get(session_id)
            .map_or(0, |epochs| epochs.runner)
    }

    pub(crate) fn slot_epoch(&self, session_id: &str) -> u64 {
        self.epochs.get(session_id).map_or(0, |epochs| epochs.slot)
    }

    /// Reserve the session for a spawn or attach.
    pub fn admit(&mut self, session_id: &str, kind: ResumeKind) -> Result<Lease, AdmitError> {
        match self.entries.get(session_id).map(|e| &e.phase) {
            None => {}
            Some(
                Phase::Stopping { .. } | Phase::TeardownRetry { .. } | Phase::RetirementComplete,
            ) => return Err(AdmitError::TeardownPending),
            Some(_) => return Err(AdmitError::AlreadyPresent),
        }
        if let Some(reason) = self.stale_cancels.remove(session_id) {
            return Err(AdmitError::Cancelled(reason));
        }
        let epoch = self.mint(session_id, kind != ResumeKind::Attach);
        self.entries.insert(
            session_id.to_string(),
            Entry {
                epoch,
                phase: Phase::Starting {
                    kind,
                    started_at: Timestamp::now(),
                    cancel: None,
                },
                delete_adapter_state: false,
                journal_ack_required: false,
                construction: Arc::new(Construction {
                    retirement_authorized: std::sync::atomic::AtomicBool::new(
                        kind != ResumeKind::Attach,
                    ),
                    ..Construction::default()
                }),
                sweep_owed: false,
            },
        );
        Ok(self.lease(session_id, epoch))
    }

    /// Install only the construction's canonical identity.
    pub fn install(
        &mut self,
        lease: &Lease,
        identity: Option<RunnerIdentity>,
    ) -> Result<(), InstallError> {
        let Some(entry) = self.current(lease) else {
            return Err(InstallError::Stale);
        };
        let cancel = match &mut entry.phase {
            Phase::Starting { cancel, .. } | Phase::Respawning { cancel, .. } => cancel.take(),
            _ => return Err(InstallError::Stale),
        };
        if let Some(reason) = cancel {
            entry.phase = Phase::Stopping {
                attempts: 0,
                since: Instant::now(),
            };
            entry.sweep_owed = true;
            return Err(InstallError::Cancelled { reason });
        }
        if identity.is_some_and(|identity| !lease.record_runner(identity)) {
            if lease.is_borrowed_attach() {
                return Err(InstallError::Stale);
            }
            entry.phase = Phase::Stopping {
                attempts: 0,
                since: Instant::now(),
            };
            entry.sweep_owed = true;
            lease.owe_stop_completion(None);
            return Err(InstallError::Stale);
        }
        lease.claim_runner_ownership();
        entry.phase = Phase::Running { identity };
        lease.construction.idle_baseline_ms.store(
            crate::time::Timestamp::now().as_millis(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(identity) = identity {
            self.note_generation(&lease.session_id, identity.generation);
        }
        Ok(())
    }

    /// Give up a starting or respawning epoch that built nothing.
    pub fn abandon(&mut self, lease: &Lease) -> bool {
        let Some(entry) = self.current(lease) else {
            return false;
        };
        let cancel = match &entry.phase {
            Phase::Starting { cancel, .. } | Phase::Respawning { cancel, .. } => cancel.clone(),
            _ => return false,
        };
        if matches!(
            entry.phase,
            Phase::Starting { kind, .. } if kind != ResumeKind::Attach
        ) && !lease.cancel_before_birth()
        {
            return false;
        }
        if lease.stop_completion_pending() {
            // A cancelled constructor owes the same terminal events as an installed worker.
            // Keep its lease until the existing retry pass finishes them.
            if lease.spawned_runner().is_none() {
                lease.cancel_before_birth();
            }
            let identity = lease.retirement_runners().next();
            entry.sweep_owed = true;
            entry.phase = Phase::TeardownRetry {
                identity,
                attempts: 0,
            };
            if let Some(reason) = cancel {
                self.stale_cancels.insert(lease.session_id.clone(), reason);
            }
            return true;
        }
        if lease.was_cancelled_before_birth() {
            if let Some(projection) = lease.retirement().establishment_projection() {
                projection.seal_retirement();
                if projection.retirement_checkpoint_pending() {
                    if !entry.journal_ack_required {
                        lease.retirement().delegate_binding_checkpoint(true);
                    }
                    entry.journal_ack_required = true;
                }
            }
        }
        if entry.journal_ack_required && lease.was_cancelled_before_birth() {
            entry.phase = Phase::RetirementComplete;
            return true;
        }
        self.entries.remove(&lease.session_id);
        if let Some(reason) = cancel {
            self.stale_cancels.insert(lease.session_id.clone(), reason);
        }
        true
    }

    /// Drop a running worker whose runner is left alive on disk (a
    /// rate-limit park, a burned budget).
    pub fn release_running(&mut self, lease: &Lease) -> bool {
        let Some(entry) = self.current(lease) else {
            return false;
        };
        if matches!(entry.phase, Phase::Running { .. }) {
            self.entries.remove(&lease.session_id);
            return true;
        }
        false
    }

    /// A committed stop may outlive a borrowed observation. Displace only another
    /// uninstalled observer, never a construction or an installed replacement.
    pub(crate) fn prepare_captured_stop(
        &mut self,
        session_id: &str,
        captured: Option<&Lease>,
    ) -> bool {
        let current = self.current_lease(session_id);
        if current.as_ref() == captured {
            return true;
        }
        if let Some(observer) = current {
            if !self.pending_attach(&observer) || !observer.is_borrowed_attach() {
                return false;
            }
            observer.cancellation().cancel();
            if !self.abandon(&observer) {
                return false;
            }
        }
        if let Some(captured) = captured {
            self.entries.insert(
                session_id.into(),
                Entry {
                    epoch: captured.epoch(),
                    phase: Phase::Running {
                        identity: captured.spawned_runner(),
                    },
                    delete_adapter_state: false,
                    journal_ack_required: false,
                    construction: Arc::clone(&captured.construction),
                    sweep_owed: true,
                },
            );
        }
        true
    }

    /// Ask for the session's worker to stop.
    pub fn begin_stop(
        &mut self,
        session_id: &str,
        reason: &str,
        delete_adapter_state: bool,
    ) -> StopDecision {
        self.begin_stop_with(
            session_id,
            reason,
            delete_adapter_state,
            StopTerminal::Publish,
        )
    }

    pub(crate) fn begin_stop_with(
        &mut self,
        session_id: &str,
        reason: &str,
        delete_adapter_state: bool,
        terminal: StopTerminal,
    ) -> StopDecision {
        self.begin_stop_with_initiator(session_id, reason, None, delete_adapter_state, terminal)
    }

    /// The installed reservation has dropped after completing its deferred work.
    /// This records constructor completion only, not native retirement authority.
    /// Incomplete registration cannot reach Running; any deferred work there is
    /// a complete installation/post-install obligation checked below.
    pub(crate) fn finish_installed_construction(&mut self, lease: &Lease) -> bool {
        let Some(entry) = self.current(lease) else {
            return false;
        };
        if !matches!(
            entry.phase,
            Phase::Running { identity: Some(identity) }
                if lease.spawned_runner() == Some(identity)
        ) || lease.retirement().has_deferred()
            || lease.retirement().deferred_is_claimed()
        {
            return false;
        }
        entry
            .construction
            .constructor_finished
            .store(true, std::sync::atomic::Ordering::Release);
        true
    }

    pub(crate) fn finish_preserved_construction(&mut self, lease: &Lease) -> bool {
        let Some(entry) = self.current(lease) else {
            return false;
        };
        if !matches!(
            entry.phase,
            Phase::Starting { .. } | Phase::Respawning { .. }
        ) || lease.is_borrowed_attach()
            || lease.spawned_runner().is_none()
        {
            return false;
        }
        entry
            .construction
            .constructor_finished
            .store(true, std::sync::atomic::Ordering::Release);
        if lease.cancellation().is_cancelled() {
            entry.sweep_owed = true;
            entry.phase = Phase::TeardownRetry {
                identity: lease.spawned_runner(),
                attempts: 0,
            };
        }
        true
    }

    pub(crate) fn begin_stop_with_initiator(
        &mut self,
        session_id: &str,
        reason: &str,
        initiator: Option<&str>,
        delete_adapter_state: bool,
        terminal: StopTerminal,
    ) -> StopDecision {
        let Some(lease) = self.current_lease(session_id) else {
            return StopDecision::NotOwned;
        };
        let entry = self
            .current(&lease)
            .expect("lease was read from this table");
        entry.delete_adapter_state |= delete_adapter_state;
        if matches!(entry.phase, Phase::RetirementComplete) {
            return StopDecision::NotOwned;
        }
        // Before the teardown ends the agent, which would then look like its own failure.
        lease.answer_switch(Err(None));
        // Freeze retirement authority before waking an attaching observer.
        lease.claim_runner_ownership();
        lease.owe_stop_completion_with_initiator(Some(reason), initiator, terminal);
        lease.owe_previous_retirement();
        lease.retirement().cancel_deferred_driver();
        match &mut entry.phase {
            Phase::Starting { cancel, .. } | Phase::Respawning { cancel, .. } => {
                cancel.get_or_insert_with(|| reason.to_string());
                lease.cancellation().cancel();
                if lease.constructor_finished() || lease.retirement().has_deferred() {
                    let identity = lease.spawned_runner().or_else(|| lease.previous_runner());
                    entry.phase = Phase::Stopping {
                        attempts: 0,
                        since: Instant::now(),
                    };
                    entry.sweep_owed = true;
                    StopDecision::TearDown { lease, identity }
                } else {
                    StopDecision::CancelRequested
                }
            }
            Phase::Running { identity } => {
                let identity = *identity;
                entry.phase = Phase::Stopping {
                    attempts: 0,
                    since: Instant::now(),
                };
                entry.sweep_owed = true;
                StopDecision::TearDown { lease, identity }
            }
            Phase::TeardownRetry { identity, attempts } => {
                let identity = *identity;
                let attempts = *attempts;
                entry.phase = Phase::Stopping {
                    attempts,
                    since: Instant::now(),
                };
                entry.sweep_owed = true;
                StopDecision::TearDown { lease, identity }
            }
            Phase::Stopping { .. } => {
                entry.sweep_owed = true;
                StopDecision::AlreadyStopping
            }
            Phase::RetirementComplete => unreachable!("handled above"),
        }
    }

    /// Cancel an admitted constructor before the caller waits for its request
    /// guards. Keep the phase and retirement ownership intact until the caller
    /// captures and commits the stop.
    pub fn request_stop(
        &mut self,
        session_id: &str,
        reason: &str,
        initiator: Option<&str>,
        terminal: StopTerminal,
    ) -> bool {
        let Some(lease) = self.current_lease(session_id) else {
            return false;
        };
        let Some(entry) = self.current(&lease) else {
            return false;
        };
        lease.retirement().cancel_deferred_driver();
        if lease.retirement().has_deferred() || lease.retirement().deferred_is_claimed() {
            lease.cancellation().cancel();
        }
        let cancel = match &mut entry.phase {
            Phase::Starting { cancel, .. } | Phase::Respawning { cancel, .. } => cancel,
            _ => return false,
        };
        lease.answer_switch(Err(None));
        cancel.get_or_insert_with(|| reason.to_owned());
        lease.claim_runner_ownership();
        lease.owe_stop_completion_with_initiator(Some(reason), initiator, terminal);
        lease.owe_previous_retirement();
        lease.cancellation().cancel();
        true
    }

    pub(crate) fn require_retirement_ack(&mut self, lease: &Lease) -> bool {
        if let Some(entry) = self.entries.get_mut(lease.session_id()) {
            if entry.epoch != lease.epoch()
                || !Arc::ptr_eq(&entry.construction, &lease.construction)
            {
                return false;
            }
            entry.journal_ack_required = true;
            return true;
        }
        if lease.was_cancelled_before_birth() {
            let (identity, prime) = lease.constructed_ownership();
            if identity.is_some() || prime != PrimeOwnership::NotPrime {
                return false;
            }
            self.entries.insert(
                lease.session_id().into(),
                Entry {
                    epoch: lease.epoch(),
                    phase: Phase::RetirementComplete,
                    delete_adapter_state: true,
                    journal_ack_required: true,
                    construction: Arc::clone(&lease.construction),
                    sweep_owed: false,
                },
            );
        }
        true
    }

    pub fn retirement_ack_required(&self, lease: &Lease) -> bool {
        self.entries.get(lease.session_id()).is_some_and(|entry| {
            entry.epoch == lease.epoch()
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && entry.journal_ack_required
        })
    }

    /// The caller has durably acknowledged this exact completed construction.
    pub fn acknowledge_retirement(&mut self, lease: &Lease) -> bool {
        if lease.retirement().shutdown_pending() {
            return false;
        }
        match self.entries.get(lease.session_id()) {
            None => return true,
            Some(entry)
                if entry.epoch == lease.epoch()
                    && Arc::ptr_eq(&entry.construction, &lease.construction)
                    && matches!(entry.phase, Phase::RetirementComplete) => {}
            Some(_) => return false,
        }
        if lease
            .retirement()
            .establishment_projection()
            .is_some_and(|projection| projection.retirement_checkpoint_pending())
        {
            return false;
        }
        self.entries.remove(lease.session_id());
        true
    }

    /// Take ownership of a disk-only runner so its teardown is tracked.
    pub fn adopt_for_stop(&mut self, session_id: &str) -> Option<Lease> {
        if self.entries.contains_key(session_id) {
            return None;
        }
        let epoch = self.mint(session_id, false);
        self.entries.insert(
            session_id.to_string(),
            Entry {
                epoch,
                delete_adapter_state: false,
                journal_ack_required: false,
                construction: Arc::new(Construction::default()),
                phase: Phase::Stopping {
                    attempts: 0,
                    since: Instant::now(),
                },
                sweep_owed: true,
            },
        );
        Some(self.lease(session_id, epoch))
    }

    /// Finish a teardown the lease holder drove.
    pub fn settle(&mut self, lease: &Lease, settlement: Settlement) {
        let Some(entry) = self.current(lease) else {
            return;
        };
        let attempts = match entry.phase {
            Phase::Stopping { attempts, .. } | Phase::TeardownRetry { attempts, .. } => attempts,
            _ => return,
        };
        match settlement {
            Settlement::Proven => {
                if lease.stop_completion_pending()
                    || lease.retirement().shutdown_pending()
                    || (entry.delete_adapter_state
                        && !entry
                            .construction
                            .adapter_delete_handled
                            .load(std::sync::atomic::Ordering::SeqCst))
                {
                    entry.phase = Phase::TeardownRetry {
                        identity: lease.spawned_runner(),
                        attempts: attempts + 1,
                    };
                    return;
                }
                entry
                    .construction
                    .adapter_route
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                lease.retirement().clear();
                if entry.journal_ack_required {
                    entry.phase = Phase::RetirementComplete;
                } else {
                    self.entries.remove(&lease.session_id);
                }
            }
            Settlement::Unproven(identity) => {
                entry.phase = Phase::TeardownRetry {
                    identity,
                    attempts: attempts + 1,
                };
            }
        }
    }

    /// Make the current stopping epoch sweep its scope before the settle.
    pub fn owe_sweep(&mut self, lease: &Lease) {
        if let Some(entry) = self.current(lease) {
            if matches!(entry.phase, Phase::Stopping { .. }) {
                entry.sweep_owed = true;
            }
        }
    }

    /// Retain scope debt until physical proof completes.
    pub fn sweep_owed(&mut self, lease: &Lease) -> Option<bool> {
        self.current(lease).map(|entry| entry.sweep_owed)
    }

    /// Move a running worker into its respawn epoch.
    pub fn begin_respawn(
        &mut self,
        lease: &Lease,
    ) -> Result<(Lease, Option<RunnerIdentity>), InstallError> {
        let session_id = lease.session_id.clone();
        let Some(entry) = self.current(lease) else {
            return Err(InstallError::Stale);
        };
        let Phase::Running { identity } = entry.phase else {
            return Err(InstallError::Stale);
        };
        let previous = identity;
        let admission = lease.admission();
        let scopes = lease.scopes();
        let prime = lease.prime();
        let switched_from = lease.switched_from();
        let switch_start = Arc::clone(&lease.construction.switch_start);
        let epoch = self.mint(&session_id, true);
        let entry = self
            .entries
            .get_mut(&session_id)
            .expect("entry checked above");
        entry.epoch = epoch;
        entry.phase = Phase::Respawning {
            started_at: Timestamp::now(),
            cancel: None,
        };
        entry.journal_ack_required = false;
        entry.construction = Arc::new(Construction {
            switch_start,
            ..Construction::default()
        });
        *entry
            .construction
            .previous_runner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = previous;
        *entry
            .construction
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = admission;
        *entry
            .construction
            .scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = scopes;
        *entry
            .construction
            .prime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = prime;
        *entry
            .construction
            .switched_from
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = switched_from;
        Ok((self.lease(&session_id, epoch), identity))
    }

    /// Restore the exact installed lease after a refused respawn that never
    /// crossed the birth gate. The caller retags the same worker under its lock.
    pub(crate) fn rollback_unborn_respawn(&mut self, lease: &Lease, original: &Lease) -> bool {
        if lease.session_id != original.session_id {
            return false;
        }
        let Some(entry) = self.current(lease) else {
            return false;
        };
        if !matches!(entry.phase, Phase::Respawning { cancel: None, .. })
            || lease.stop_completion_pending()
            || !lease.seal_unborn()
        {
            return false;
        }
        entry.epoch = original.epoch;
        entry.construction = Arc::clone(&original.construction);
        entry.phase = Phase::Running {
            identity: lease.previous_runner(),
        };
        true
    }

    /// Discard a refused respawn after its predecessor was already retired.
    pub(crate) fn abandon_unborn_respawn(&mut self, lease: &Lease) -> bool {
        self.current(lease)
            .is_some_and(|entry| matches!(entry.phase, Phase::Respawning { cancel: None, .. }))
            && !lease.stop_completion_pending()
            && lease.seal_unborn()
            && self.abandon(lease)
    }

    /// Turn a starting or respawning epoch that did build a runner into a
    /// teardown owned by the lease holder, who must then `settle`.
    pub fn convert_to_stopping(&mut self, lease: &Lease) -> bool {
        let Some(entry) = self.current(lease) else {
            return false;
        };
        if !matches!(
            entry.phase,
            Phase::Starting { .. } | Phase::Respawning { .. }
        ) {
            return false;
        }
        // Only a pending stop owes the sweep: a failed respawn alone keeps
        // its previous runner, which the session's scope glob also matches.
        entry.sweep_owed = matches!(
            &entry.phase,
            Phase::Starting {
                cancel: Some(_),
                ..
            } | Phase::Respawning {
                cancel: Some(_),
                ..
            }
        );
        entry.phase = Phase::Stopping {
            attempts: 0,
            since: Instant::now(),
        };
        true
    }

    /// The stop reason recorded against an in-flight resume or respawn.
    pub fn cancel_requested(&self, lease: &Lease) -> Option<String> {
        let entry = self.entries.get(&lease.session_id)?;
        if entry.epoch != lease.epoch || !Arc::ptr_eq(&entry.construction, &lease.construction) {
            return None;
        }
        match &entry.phase {
            Phase::Starting { cancel, .. } | Phase::Respawning { cancel, .. } => cancel.clone(),
            _ => None,
        }
    }

    /// Permanent retirement applies only to the matching runner lease.
    pub fn delete_adapter_state_requested(&self, lease: &Lease) -> bool {
        self.entries.get(&lease.session_id).is_some_and(|entry| {
            entry.epoch == lease.epoch
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && entry.delete_adapter_state
        })
    }

    pub(crate) fn adapter_delete_pending(&self, lease: &Lease) -> bool {
        self.delete_adapter_state_requested(lease)
            && !lease
                .construction
                .adapter_delete_handled
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn adapter_delete_handled(&mut self, lease: &Lease) {
        if let Some(entry) = self.current(lease) {
            entry
                .construction
                .adapter_delete_handled
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Claim a parked teardown for another attempt, or one still marked
    /// `Stopping` after `orphaned_after`: its driver was dropped (a request
    /// future cancelled mid-teardown) and would otherwise never settle.
    pub fn claim_retry(
        &mut self,
        session_id: &str,
        orphaned_after: Duration,
    ) -> Option<RetryClaim> {
        let entry = self.entries.get_mut(session_id)?;
        if entry.construction.stop_driver_active() {
            return None;
        }
        let (identity, attempts) = match entry.phase {
            Phase::TeardownRetry { identity, attempts } => (identity, attempts),
            Phase::Stopping { attempts, since } if since.elapsed() >= orphaned_after => {
                (None, attempts)
            }
            _ => return None,
        };
        entry.phase = Phase::Stopping {
            attempts,
            since: Instant::now(),
        };
        let epoch = entry.epoch;
        Some(RetryClaim {
            lease: self.lease(session_id, epoch),
            identity,
            attempts: attempts + 1,
        })
    }

    /// Sessions the retry pass should look at: parked teardowns, and any
    /// teardown still claimed but older than `orphaned_after`.
    pub fn retry_ids_after(&self, orphaned_after: Duration) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                let ready = match e.phase {
                    Phase::TeardownRetry { .. } => true,
                    Phase::Stopping { since, .. } => since.elapsed() >= orphaned_after,
                    _ => false,
                };
                ready && !e.construction.stop_driver_active()
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Backdate a claimed teardown, for tests of the orphan reclaim.
    #[cfg(test)]
    pub fn age_stopping(&mut self, session_id: &str, by: Duration) {
        if let Some(entry) = self.entries.get_mut(session_id) {
            if let Phase::Stopping { since, .. } = &mut entry.phase {
                *since = since.checked_sub(by).unwrap_or(*since);
            }
        }
    }

    /// The running epoch and identity, for a reaper that must revalidate
    /// before removing.
    pub fn running(&self, session_id: &str) -> Option<(Lease, Option<RunnerIdentity>)> {
        let entry = self.entries.get(session_id)?;
        match entry.phase {
            Phase::Running { identity } => Some((self.lease(session_id, entry.epoch), identity)),
            _ => None,
        }
    }

    /// Count a prompt against the running epoch and restart its idle clock,
    /// since the prompt is not stored yet. Under the table lock so an idle
    /// stop's check cannot interleave with it. Hold the guard until the
    /// publication settles.
    pub(crate) fn note_admission(&self, session_id: &str) -> Option<AdmissionGuard> {
        let (lease, _) = self.running(session_id)?;
        let construction = &lease.construction;
        construction.idle_baseline_ms.fetch_max(
            crate::time::Timestamp::now().as_millis(),
            std::sync::atomic::Ordering::Relaxed,
        );
        construction
            .unsettled_admissions
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        construction
            .admissions
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Some(AdmissionGuard(Arc::clone(construction)))
    }

    pub fn phase(&self, session_id: &str) -> WorkerPhase {
        match self.entries.get(session_id).map(|e| &e.phase) {
            None | Some(Phase::RetirementComplete) => WorkerPhase::Absent,
            Some(Phase::Starting { .. } | Phase::Respawning { .. }) => WorkerPhase::Resuming,
            Some(Phase::Running { .. }) => WorkerPhase::Running,
            Some(Phase::Stopping { .. } | Phase::TeardownRetry { .. }) => WorkerPhase::Stopping,
        }
    }

    /// Unlike `phase`, this distinguishes an empty slot from one awaiting retirement ACK.
    pub(crate) fn can_reuse_or_admit(&self, session_id: &str) -> bool {
        matches!(
            self.entries.get(session_id).map(|entry| &entry.phase),
            None | Some(Phase::Running { .. })
        )
    }

    /// The start of a worker that is coming up, `None` in every other phase.
    pub fn start(&self, session_id: &str) -> Option<WorkerStart> {
        match self.entries.get(session_id).map(|e| &e.phase) {
            Some(Phase::Starting {
                kind, started_at, ..
            }) => Some(WorkerStart {
                first_start: *kind == ResumeKind::SpawnFirst,
                started_at: *started_at,
            }),
            Some(Phase::Respawning { started_at, .. }) => Some(WorkerStart {
                first_start: false,
                started_at: *started_at,
            }),
            _ => None,
        }
    }

    pub fn snapshot(&self) -> HashMap<String, (WorkerPhase, Option<WorkerStart>)> {
        self.entries
            .keys()
            .map(|id| (id.clone(), (self.phase(id), self.start(id))))
            .collect()
    }

    /// Whether a worker is up or coming up.
    pub fn is_running(&self, session_id: &str) -> bool {
        matches!(
            self.phase(session_id),
            WorkerPhase::Resuming | WorkerPhase::Running
        )
    }

    pub fn is_owned(&self, session_id: &str) -> bool {
        self.entries
            .get(session_id)
            .is_some_and(|entry| !matches!(entry.phase, Phase::RetirementComplete))
    }

    /// Whether `lease` still owns a live entry, so its debts have a retry owner.
    pub fn is_live(&self, lease: &Lease) -> bool {
        self.entries.get(lease.session_id()).is_some_and(|entry| {
            entry.epoch == lease.epoch()
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && !matches!(entry.phase, Phase::RetirementComplete)
        })
    }

    pub fn construction_is_pending(&self, lease: &Lease) -> bool {
        self.entries.get(lease.session_id()).is_some_and(|entry| {
            entry.epoch == lease.epoch()
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && matches!(
                    entry.phase,
                    Phase::Starting { .. } | Phase::Respawning { .. }
                )
        })
    }

    pub fn pending_attach(&self, lease: &Lease) -> bool {
        self.entries.get(lease.session_id()).is_some_and(|entry| {
            entry.epoch == lease.epoch()
                && Arc::ptr_eq(&entry.construction, &lease.construction)
                && matches!(
                    entry.phase,
                    Phase::Starting {
                        kind: ResumeKind::Attach,
                        ..
                    }
                )
        })
    }

    pub(crate) fn begin_connection_retirement(&mut self, lease: &Lease) -> StopDecision {
        let Some(entry) = self.current(lease) else {
            return StopDecision::NotOwned;
        };
        let identity = match entry.phase {
            Phase::Running { identity } => identity,
            Phase::Starting { .. } | Phase::Respawning { .. }
                if !lease.is_borrowed_attach()
                    && (lease.retirement().has_deferred()
                        || lease.retirement().deferred_is_claimed()) =>
            {
                lease.cancellation().cancel();
                lease.spawned_runner()
            }
            _ => return StopDecision::AlreadyStopping,
        };
        lease.retirement().cancel_deferred_driver();
        lease.owe_stop_completion(None);
        entry.sweep_owed = true;
        entry.phase = Phase::Stopping {
            attempts: 0,
            since: Instant::now(),
        };
        StopDecision::TearDown {
            lease: lease.clone(),
            identity,
        }
    }

    /// Worker slots this daemon holds: everything but an attach in
    /// flight, whose runner the registry already counts.
    pub fn occupied_slots(&self) -> usize {
        self.entries
            .values()
            .filter(|e| {
                !matches!(
                    e.phase,
                    Phase::Starting {
                        kind: ResumeKind::Attach,
                        ..
                    } | Phase::RetirementComplete
                )
            })
            .count()
    }

    /// Whether a live registry record for this session should count toward
    /// capacity on top of `occupied_slots`.
    pub fn counts_registry_record(&self, session_id: &str) -> bool {
        match self.entries.get(session_id).map(|e| &e.phase) {
            None | Some(Phase::RetirementComplete) => true,
            Some(Phase::Starting {
                kind: ResumeKind::Attach,
                ..
            }) => true,
            Some(_) => false,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Scripted process control for lifecycle tests.
#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::{ProcessControl, RunnerIdentity, WorkerPhase};
    use std::collections::HashSet;
    use std::sync::Mutex;

    type PhaseProbe = Box<dyn Fn(&str) -> WorkerPhase + Send + Sync>;
    type ForgetProbe = Box<dyn FnOnce(RunnerIdentity) + Send + Sync>;

    #[derive(Default)]
    pub struct FakeProcessControl {
        alive: Mutex<HashSet<u32>>,
        /// Pids that ignore SIGTERM and SIGKILL.
        immortal: Mutex<HashSet<u32>>,
        failed_term: Mutex<HashSet<u32>>,
        signals: Mutex<Vec<(u32, &'static str, tokio::time::Instant)>>,
        terminated: tokio::sync::Notify,
        /// Each scope release, with the session's phase at that moment.
        releases: Mutex<Vec<(String, Option<WorkerPhase>)>>,
        failed_scopes: Mutex<HashSet<String>>,
        scope_units: Mutex<Vec<String>>,
        phase_probe: Mutex<Option<PhaseProbe>>,
        forget_probe: Mutex<Option<ForgetProbe>>,
    }

    impl FakeProcessControl {
        pub fn alive(&self, pid: u32) -> &Self {
            self.alive.lock().unwrap().insert(pid);
            self
        }

        pub fn immortal(&self, pid: u32) -> &Self {
            self.alive(pid);
            self.immortal.lock().unwrap().insert(pid);
            self
        }

        #[cfg(test)]
        pub(crate) fn fail_next_term(&self, pid: u32) {
            self.failed_term.lock().unwrap().insert(pid);
        }

        /// Let an immortal process finally exit.
        pub fn exit(&self, pid: u32) {
            self.alive.lock().unwrap().remove(&pid);
        }

        pub fn signals(&self) -> Vec<(u32, &'static str)> {
            self.signals
                .lock()
                .unwrap()
                .iter()
                .map(|&(pid, signal, _)| (pid, signal))
                .collect()
        }

        #[cfg(test)]
        pub(crate) fn signal_times(&self) -> Vec<tokio::time::Instant> {
            self.signals
                .lock()
                .unwrap()
                .iter()
                .map(|&(_, _, time)| time)
                .collect()
        }

        /// Resolves once a group was sent SIGTERM since the last call.
        pub async fn terminated(&self) {
            self.terminated.notified().await;
        }

        /// Record the lifecycle phase each release observes.
        #[cfg(test)]
        pub fn probe_phase(&self, probe: impl Fn(&str) -> WorkerPhase + Send + Sync + 'static) {
            *self.phase_probe.lock().unwrap() = Some(Box::new(probe));
        }

        #[cfg(test)]
        pub fn probe_forget(&self, probe: impl FnOnce(RunnerIdentity) + Send + Sync + 'static) {
            *self.forget_probe.lock().unwrap() = Some(Box::new(probe));
        }

        #[cfg(test)]
        pub fn releases(&self) -> Vec<(String, Option<WorkerPhase>)> {
            self.releases.lock().unwrap().clone()
        }

        pub fn fail_scope(&self, unit: &str) {
            self.failed_scopes.lock().unwrap().insert(unit.to_owned());
        }

        pub fn exit_scope(&self, unit: &str) {
            self.failed_scopes.lock().unwrap().remove(unit);
        }
        #[cfg(test)]
        pub fn scope_units(&self) -> Vec<String> {
            self.scope_units.lock().unwrap().clone()
        }
    }

    impl ProcessControl for FakeProcessControl {
        fn is_alive(&self, identity: RunnerIdentity) -> bool {
            self.alive.lock().unwrap().contains(&identity.pid)
        }

        fn terminate_group(&self, identity: RunnerIdentity) -> bool {
            let pid = identity.pid;
            self.signals
                .lock()
                .unwrap()
                .push((pid, "TERM", tokio::time::Instant::now()));
            let sent = !self.failed_term.lock().unwrap().remove(&pid);
            if sent && !self.immortal.lock().unwrap().contains(&pid) {
                self.alive.lock().unwrap().remove(&pid);
            }
            self.terminated.notify_one();
            sent
        }

        fn kill_group(&self, identity: RunnerIdentity) {
            let pid = identity.pid;
            self.signals
                .lock()
                .unwrap()
                .push((pid, "KILL", tokio::time::Instant::now()));
            if !self.immortal.lock().unwrap().contains(&pid) {
                self.alive.lock().unwrap().remove(&pid);
            }
        }

        fn forget(&self, identity: RunnerIdentity) {
            let probe = self.forget_probe.lock().unwrap().take();
            if let Some(probe) = probe {
                probe(identity);
            }
        }

        fn release_scope(
            &self,
            session_id: &str,
            scopes: &[crate::process::worker_registry::ScopeOwnership],
        ) -> bool {
            let phase = self
                .phase_probe
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p(session_id));
            self.releases
                .lock()
                .unwrap()
                .push((session_id.to_string(), phase));
            scopes.iter().all(|scope| match scope {
                crate::process::worker_registry::ScopeOwnership::Unscoped => true,
                crate::process::worker_registry::ScopeOwnership::Unresolved => false,
                crate::process::worker_registry::ScopeOwnership::Owned { unit } => {
                    self.scope_units.lock().unwrap().push(unit.clone());
                    !self.failed_scopes.lock().unwrap().contains(unit)
                }
            })
        }

        fn scopes_stopped(
            &self,
            _session_id: &str,
            scopes: &[crate::process::worker_registry::ScopeOwnership],
        ) -> bool {
            scopes.iter().all(|scope| match scope {
                crate::process::worker_registry::ScopeOwnership::Unscoped => true,
                crate::process::worker_registry::ScopeOwnership::Unresolved => false,
                crate::process::worker_registry::ScopeOwnership::Owned { unit } => {
                    !self.failed_scopes.lock().unwrap().contains(unit)
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "s-1";

    #[test]
    fn an_inline_publish_settles_a_pending_publish_debt() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Published);
        assert_eq!(
            lease.pending_stop_completion().map(|debt| debt.terminal),
            Some(StopTerminal::Published)
        );
    }

    #[test]
    fn a_debt_upgraded_after_the_snapshot_stays_pending() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Handoff);
        let snapshot = lease.pending_stop_completion().unwrap();
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
        assert!(!lease.stop_completion_done_if(&snapshot));
        assert_eq!(
            lease.pending_stop_completion().map(|debt| debt.terminal),
            Some(StopTerminal::Publish)
        );
        let current = lease.pending_stop_completion().unwrap();
        assert!(lease.stop_completion_done_if(&current));
        assert!(lease.pending_stop_completion().is_none());
    }

    #[test]
    fn late_permanent_stop_debt_blocks_proven_settlement_until_classified() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::SpawnFirst).unwrap();
        table.install(&lease, None).unwrap();
        table.begin_stop(ID, "stop", false);
        table.begin_stop(ID, "purge", true);
        lease.stop_completion_done();
        table.settle(&lease, Settlement::Proven);
        assert!(
            table.is_owned(ID),
            "physical proof cannot erase unhandled adapter deletion"
        );
        let retry = table.claim_retry(ID, Duration::ZERO).unwrap();
        assert!(table.adapter_delete_pending(&retry.lease));
        table.adapter_delete_handled(&retry.lease);
        table.settle(&retry.lease, Settlement::Proven);
        assert!(!table.is_owned(ID));
    }

    #[test]
    fn a_real_stop_replaces_an_unpublished_handoff_debt() {
        // (stops in order, whether the closing Stopped is published, its reason)
        let cases: [(&[(&str, StopTerminal)], bool, &str); 3] = [
            (
                &[("user_stopped", StopTerminal::Handoff)],
                false,
                "user_stopped",
            ),
            (
                &[
                    ("user_stopped", StopTerminal::Handoff),
                    ("idle_auto_stop", StopTerminal::Publish),
                ],
                true,
                "idle_auto_stop",
            ),
            (
                &[
                    ("idle_auto_stop", StopTerminal::Publish),
                    ("user_stopped", StopTerminal::Handoff),
                ],
                true,
                "idle_auto_stop",
            ),
        ];
        for (stops, publishes, reason) in cases {
            let mut table = LifecycleTable::new(1);
            let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
            for (reason, terminal) in stops {
                lease.owe_stop_completion_with(Some(reason), *terminal);
            }
            let debt = lease.pending_stop_completion().unwrap();
            assert_eq!(debt.reason.as_deref(), Some(reason), "{stops:?}");
            assert_eq!(
                debt.terminal == StopTerminal::Publish,
                publishes,
                "{stops:?}"
            );
        }
    }

    fn identity(pid: u32, generation: u64) -> RunnerIdentity {
        RunnerIdentity::unattested(pid, generation)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unproven_runner_liveness_probe_logs_once_per_identity() {
        let logs = crate::session::test_support::LogCapture::start();
        let assert_count = |expected| {
            let output = logs.contents();
            assert_eq!(
                output.matches("runner liveness probe failed").count(),
                expected,
                "{output}"
            );
        };
        let control = SystemProcessControl::default();
        let runner = identity(std::process::id(), 1);
        // A live but unattested process makes the real guard fail before signalling.
        for _ in 0..3 {
            assert!(control.is_alive(runner));
        }
        assert_count(1);
        let output = logs.contents();
        assert!(
            output.contains("acp.supervisor: runner liveness probe failed"),
            "{output}"
        );
        assert!(
            output.contains("runner birth identity is unattested"),
            "{output}"
        );

        let replacement = identity(runner.pid, 2);
        assert!(control.is_alive(replacement));
        assert!(control.is_alive(replacement));
        assert_count(2);
        control.forget(runner);
        assert!(control.is_alive(runner));
        assert_count(3);
    }

    /// A runner shell with a `setsid` child running `setup` then blocking. Kills the child
    /// on drop only while its birth identity still matches.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct Escapee {
        runner: std::process::Child,
        child: u32,
        birth: crate::process::ProcessBirthIdentity,
        id: RunnerIdentity,
    }

    /// Cleans up a half-started `Escapee` when setup panics before `Self` exists.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct SetupGuard {
        runner: Option<std::process::Child>,
        child: Option<u32>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Drop for SetupGuard {
        fn drop(&mut self) {
            if let Some(runner) = &mut self.runner {
                _ = runner.kill();
                _ = runner.wait();
            }
            if let Some(child) = self.child {
                unsafe { libc::kill(child as i32, libc::SIGKILL) };
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Escapee {
        fn spawn(setup: &str) -> Self {
            use std::io::{BufRead, BufReader};
            use std::os::unix::process::CommandExt;
            use std::process::{Command, Stdio};
            let mut guard = SetupGuard {
                runner: None,
                child: None,
            };
            let runner = Command::new("sh")
                .arg("-c")
                .arg(r#"perl -MPOSIX -e "$1" & echo $!; read _"#)
                .arg("sh")
                .arg(format!(
                    r#"$|=1; POSIX::setsid(); {setup} print "ready\n"; sleep 600"#
                ))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let runner = guard.runner.insert(runner);
            let stdout = runner.stdout.take().unwrap();
            let (sender, lines) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
            // The shell prints the child's pid and the child prints `ready`, in either order.
            let deadline = Instant::now() + Duration::from_secs(10);
            let (mut child, mut ready) = (None, false);
            while child.is_none() || !ready {
                let line = lines
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("runner output ended or timed out before ready");
                match line.trim() {
                    "ready" => ready = true,
                    pid => {
                        let pid = pid.parse::<u32>().unwrap();
                        guard.child = Some(pid);
                        child = Some(pid);
                    }
                }
            }
            let child = child.unwrap();
            let birth = crate::process::process_birth_identity(child)
                .unwrap()
                .expect("running child");
            let runner = guard.runner.take().unwrap();
            guard.child = None;
            let runner_birth = crate::process::runner_birth_identity(runner.id())
                .unwrap()
                .expect("running runner");
            let id = RunnerIdentity {
                birth_fingerprint: Some(crate::process::process_birth_fingerprint(&runner_birth)),
                ..identity(runner.id(), 1)
            };
            Self {
                runner,
                child,
                birth,
                id,
            }
        }

        fn child_up(&self) -> bool {
            crate::process::process_executing(self.child).unwrap()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Drop for Escapee {
        fn drop(&mut self) {
            _ = self.runner.kill();
            _ = self.runner.wait();
            if crate::process::process_birth_is_live(self.child, &self.birth).unwrap_or(false) {
                unsafe { libc::kill(self.child as i32, libc::SIGKILL) };
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn supervisor_stop_takes_a_setsid_child_down_with_its_runner() {
        let mut escapee = Escapee::spawn("");
        let control = SystemProcessControl::default();
        control.terminate_group(escapee.id);
        wait_until("runner exit", || {
            escapee.runner.try_wait().unwrap().is_some()
        });
        wait_until("the stop to settle", || !control.is_alive(escapee.id));
        control.kill_group(escapee.id);
        assert!(!escapee.child_up(), "the setsid child survived the stop");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_setsid_child_that_ignores_term_keeps_the_runner_alive_until_kill() {
        let mut escapee = Escapee::spawn(r#"$SIG{TERM}="IGNORE";"#);
        let control = SystemProcessControl::default();
        control.terminate_group(escapee.id);
        wait_until("runner exit", || {
            escapee.runner.try_wait().unwrap().is_some()
        });
        assert!(control.is_alive(escapee.id));
        assert!(escapee.child_up());
        control.kill_group(escapee.id);
        wait_until("the KILL to land", || !control.is_alive(escapee.id));
        assert!(!escapee.child_up());
    }

    /// The #7978 stall: `terminate_group` used to wait on a stalled `ps` start, miss its
    /// capture budget and leave the `setsid` child alive. Re-exec with a `ps` on `PATH` that
    /// records its start and blocks past the budget; the child must still be captured and
    /// die with the stop, and `ps` must not run.
    #[cfg(target_os = "macos")]
    #[test]
    fn terminate_group_captures_the_setsid_child_while_ps_stalls() {
        const CHILD: &str = "_AOE_TERMINATE_GROUP_PS_STALL";
        if std::env::var_os(CHILD).is_none() {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("ps-started");
            let shim = dir.path().join("ps");
            std::fs::write(
                &shim,
                format!("#!/bin/sh\n: > '{}'\n/bin/sleep 5\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!(
                "{}:{}",
                dir.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let module = module_path!().split_once("::").unwrap().1;
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{module}::terminate_group_captures_the_setsid_child_while_ps_stalls"),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("AOE_TEST_PS_MARKER", &marker)
                .env("PATH", path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let marker = std::path::PathBuf::from(std::env::var_os("AOE_TEST_PS_MARKER").unwrap());
        let mut escapee = Escapee::spawn(r#"$SIG{TERM}="IGNORE";"#);
        let control = SystemProcessControl::default();
        control.terminate_group(escapee.id);
        wait_until("runner exit", || {
            escapee.runner.try_wait().unwrap().is_some()
        });
        assert!(escapee.child_up());
        control.kill_group(escapee.id);
        wait_until("the stopped child to exit", || !escapee.child_up());
        assert!(!marker.exists(), "terminate_group started ps");
    }

    /// A runner whose agent child starts a `setsid` child, then the agent dies as when an
    /// agent CLI exits on `session/close`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_descendant_captured_before_its_parent_exits_still_dies_with_the_stop() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut runner = Command::new("sh")
            .arg("-c")
            .arg(r#"sh -c "$1" sh & echo "agent $!"; wait"#)
            .arg("sh")
            .arg(r#"perl -MPOSIX -e 'POSIX::setsid(); sleep 600' & echo "esc $!"; wait"#)
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let stdout = runner.stdout.take().unwrap();
        let runner_pid = runner.id();
        let mut guard = SetupGuard {
            runner: Some(runner),
            child: None,
        };
        let mut pids = std::collections::HashMap::new();
        let mut lines = BufReader::new(stdout).lines();
        while pids.len() < 2 {
            let line = lines.next().unwrap().unwrap();
            let (name, pid) = line.split_once(' ').unwrap();
            pids.insert(name.to_string(), pid.parse::<u32>().unwrap());
            guard.child = pids.get("esc").copied();
        }
        let (agent, esc) = (pids["agent"], pids["esc"]);
        wait_until("the child to leave the runner group", || {
            (unsafe { libc::getpgid(esc as i32) }) == esc as i32
        });
        let birth = crate::process::runner_birth_identity(runner_pid)
            .unwrap()
            .unwrap();
        let id = RunnerIdentity {
            birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
            ..identity(runner_pid, 1)
        };
        let control = SystemProcessControl::default();
        control.capture_stop(id);
        unsafe { libc::kill(agent as i32, libc::SIGKILL) };
        wait_until("the agent to exit", || {
            !crate::process::process_executing(agent).unwrap()
        });
        control.terminate_group(id);
        control.kill_group(id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::process::process_executing(esc).unwrap() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let survived = crate::process::process_executing(esc).unwrap();
        assert!(!survived, "the setsid child survived the stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_recorded_child_publishes_its_exit_status() {
        for deferred in [false, true] {
            let mut table = LifecycleTable::new(1);
            let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
            let mut child = tokio::process::Command::new("/bin/sh")
                .args(["-c", "read _; exit 3"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            let stdin = child.stdin.take();
            let birth_fingerprint = (!deferred).then(|| {
                let birth = crate::process::process_birth_identity(pid)
                    .unwrap()
                    .expect("running child");
                crate::process::process_birth_fingerprint(&birth)
            });
            let (exited, mut status) = tokio::sync::watch::channel(None);
            lease.record_spawned_child(
                child,
                RunnerIdentity {
                    birth_fingerprint,
                    ..identity(pid, lease.epoch())
                },
                exited,
            );
            if deferred {
                assert!(lease.attest_runner().await);
            }
            drop(stdin);
            let status =
                tokio::time::timeout(Duration::from_secs(10), status.wait_for(Option::is_some))
                    .await
                    .unwrap_or_else(|_| panic!("deferred={deferred}: no exit status"))
                    .expect("status published before the sender drops")
                    .clone()
                    .unwrap();
            assert!(status.contains('3'), "deferred={deferred}: {status}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn system_control_keeps_a_leaderless_group_alive() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut leader = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = leader.id();
        let control = SystemProcessControl::default();
        let mut member = None;
        let observed = (|| -> anyhow::Result<(RunnerIdentity, bool)> {
            member = Some(
                Command::new("sleep")
                    .arg("120")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(pid as i32)
                    .spawn()?,
            );
            let birth = crate::process::process_birth_identity(pid)?
                .ok_or_else(|| anyhow::anyhow!("group leader has no birth identity"))?;
            let identity = RunnerIdentity {
                pid,
                generation: 1,
                birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
            };
            control.with_guard(identity, |_| Ok(()))?;
            leader.kill()?;
            leader.wait()?;
            Ok((identity, control.is_alive(identity)))
        })();
        if let Some(mut member) = member {
            _ = member.kill();
            member.wait().unwrap();
        }
        _ = leader.kill();
        leader.wait().unwrap();
        let (identity, observed) = observed.unwrap();
        assert!(
            observed,
            "a surviving group member must prevent teardown settlement"
        );
        assert!(
            !control.is_alive(identity),
            "a reaped group must permit settlement"
        );
    }

    #[test]
    fn forgetting_cannot_release_active_or_unproven_runner_ownership() {
        let mut table = LifecycleTable::new(1);
        let initial = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert!(!table.forget(ID));
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn).unwrap_err(),
            AdmitError::AlreadyPresent
        );
        table
            .install(&initial, Some(identity(11, initial.epoch())))
            .unwrap();
        assert!(!table.forget(ID));
        let (replacement, _) = table.begin_respawn(&initial).unwrap();
        assert!(!table.forget(ID));
        assert!(matches!(
            table.begin_stop(ID, "user_stopped", false),
            StopDecision::CancelRequested
        ));
        let runner = identity(12, replacement.epoch());
        assert!(matches!(
            table.install(&replacement, Some(runner)),
            Err(InstallError::Cancelled { .. })
        ));
        assert!(!table.forget(ID));
        table.settle(&replacement, Settlement::Unproven(Some(runner)));
        assert!(!table.forget(ID));
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn).unwrap_err(),
            AdmitError::TeardownPending
        );
        let retry = table.claim_retry(ID, Duration::ZERO).unwrap();
        assert!(!table.forget(ID));
        retry.lease.stop_completion_done();
        table.settle(&retry.lease, Settlement::Proven);
        assert!(table.forget(ID));
        let next = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert!(next.epoch() > replacement.epoch());
        assert!(matches!(
            table.install(&replacement, Some(runner)),
            Err(InstallError::Stale)
        ));
    }

    #[test]
    fn identity_matches_record_with_legacy_generation() {
        let cases = [
            (identity(7, 5), 7, 5, true),
            (identity(7, 5), 7, 6, false),
            (identity(7, 5), 8, 5, false),
            (identity(7, 0), 7, 9, true),
            (identity(7, 5), 7, 0, true),
        ];
        for (id, pid, generation, expected) in cases {
            assert_eq!(id.matches_record(pid, generation), expected, "{id:?}");
        }
    }

    #[test]
    fn admit_install_and_stop_walk_one_epoch() {
        let mut table = LifecycleTable::new(100);
        let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert_eq!(lease.epoch(), 100);
        assert_eq!(table.phase(ID), WorkerPhase::Resuming);
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::AlreadyPresent)
        );

        table.install(&lease, Some(identity(42, 100))).unwrap();
        assert_eq!(table.phase(ID), WorkerPhase::Running);
        assert!(table.is_running(ID));

        let StopDecision::TearDown {
            lease: stop,
            identity: id,
        } = table.begin_stop(ID, "user_stopped", false)
        else {
            panic!("running worker must hand teardown to the stopper");
        };
        assert_eq!(stop, lease);
        assert_eq!(id, Some(identity(42, 100)));
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);
        assert!(!table.is_running(ID));
        assert!(table.is_owned(ID));
        assert!(matches!(
            table.begin_stop(ID, "again", false),
            StopDecision::AlreadyStopping
        ));
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::TeardownPending)
        );

        stop.stop_completion_done();
        table.settle(&stop, Settlement::Proven);
        assert_eq!(table.phase(ID), WorkerPhase::Absent);
        assert_eq!(table.last_generation(ID), 100);
    }

    #[test]
    fn stop_during_start_cancels_and_install_hands_back_teardown() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::Attach).unwrap();
        assert!(matches!(
            table.begin_stop(ID, "archived", false),
            StopDecision::CancelRequested
        ));
        assert_eq!(table.cancel_requested(&lease).as_deref(), Some("archived"));
        assert!(matches!(
            table.begin_stop(ID, "later", false),
            StopDecision::CancelRequested
        ));
        assert_eq!(
            table.cancel_requested(&lease).as_deref(),
            Some("archived"),
            "the first stop reason wins"
        );

        assert_eq!(
            table.install(&lease, Some(identity(9, 1))),
            Err(InstallError::Cancelled {
                reason: "archived".into()
            })
        );
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);
        table.settle(&lease, Settlement::Unproven(Some(identity(9, 1))));
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);

        let grace = Duration::from_secs(15);
        let claim = table.claim_retry(ID, grace).unwrap();
        assert_eq!(claim.attempts, 2);
        assert_eq!(claim.identity, Some(identity(9, 1)));
        assert!(
            table.claim_retry(ID, grace).is_none(),
            "a claimed retry is Stopping until it goes stale"
        );
        let driver = claim.lease.drive_stop(identity(9, 1), grace);
        table.age_stopping(ID, grace);
        assert!(table.retry_ids_after(grace).is_empty());
        assert!(table.claim_retry(ID, grace).is_none());
        drop(driver);
        assert_eq!(table.retry_ids_after(grace), [ID]);
        let orphan = table.claim_retry(ID, grace).unwrap();
        assert_eq!(
            orphan.identity, None,
            "a stale claim is reclaimed without an identity"
        );
        table.settle(&orphan.lease, Settlement::Unproven(Some(identity(9, 1))));
        let again = table.claim_retry(ID, grace).unwrap();
        assert_eq!(again.attempts, 3, "attempts accumulate per settled retry");
        again.lease.stop_completion_done();
        table.settle(&again.lease, Settlement::Proven);
        assert!(!table.is_owned(ID));
    }

    #[test]
    fn stale_leases_are_refused_everywhere() {
        let mut table = LifecycleTable::new(1);
        let old = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert!(table.abandon(&old));
        let new = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert_ne!(old.epoch(), new.epoch());

        assert_eq!(table.install(&old, None), Err(InstallError::Stale));
        assert!(!table.abandon(&old));
        assert!(!table.release_running(&old));
        assert!(table.begin_respawn(&old).is_err());
        assert!(!table.convert_to_stopping(&old));
        table.settle(&old, Settlement::Proven);
        assert_eq!(table.phase(ID), WorkerPhase::Resuming);

        table.install(&new, None).unwrap();
        assert_eq!(table.running(ID).map(|(l, _)| l), Some(new.clone()));
        assert!(table.release_running(&new));
        assert!(!table.is_owned(ID));
    }

    #[test]
    fn a_refused_respawn_cannot_rollback_a_birth_or_pending_stop() {
        for born in [false, true] {
            let mut table = LifecycleTable::new(10);
            let original = table.admit(ID, ResumeKind::Spawn).unwrap();
            table.install(&original, Some(identity(1, 10))).unwrap();
            let (respawn, _) = table.begin_respawn(&original).unwrap();
            if born {
                assert!(respawn.record_runner(identity(2, 11)));
            } else {
                assert!(matches!(
                    table.begin_stop(ID, "user_stopped", false),
                    StopDecision::CancelRequested
                ));
            }

            assert!(!table.rollback_unborn_respawn(&respawn, &original));
            assert_eq!(table.current_lease(ID), Some(respawn.clone()));
            if born {
                assert_eq!(respawn.spawned_runner(), Some(identity(2, 11)));
                assert!(!respawn.cancellation().is_cancelled());
            } else {
                assert_eq!(
                    table.cancel_requested(&respawn).as_deref(),
                    Some("user_stopped")
                );
                assert_eq!(respawn.retirement_previous_runner(), Some(identity(1, 10)));
            }
        }
    }

    #[test]
    fn respawn_mints_a_new_epoch_and_honors_a_cancel() {
        let mut table = LifecycleTable::new(10);
        let first = table.admit(ID, ResumeKind::Spawn).unwrap();
        table.install(&first, Some(identity(1, 10))).unwrap();

        let row = crate::session::Instance::new("switched", "/tmp");
        let mut started = table.note_switch(&first, &row);
        let (respawn, previous) = table.begin_respawn(&first).unwrap();
        // Its switch may still be unsaved.
        assert!(respawn.switched_from().is_some());
        assert_eq!(respawn.switched_from(), first.switched_from());
        respawn.answer_switch(Ok(SwitchConversation {
            id: "acp-1".into(),
            context_reset: false,
        }));
        assert!(matches!(started.try_recv(), Ok(Ok(opened)) if opened.id == "acp-1"));
        assert_eq!(respawn.epoch(), 11);
        assert_eq!(previous, Some(identity(1, 10)));
        assert_eq!(table.phase(ID), WorkerPhase::Resuming);
        assert_eq!(table.install(&first, None), Err(InstallError::Stale));
        assert!(table.begin_respawn(&first).is_err());

        assert!(matches!(
            table.begin_stop(ID, "user_stopped", false),
            StopDecision::CancelRequested
        ));
        assert_eq!(
            table.install(&respawn, Some(identity(2, 11))),
            Err(InstallError::Cancelled {
                reason: "user_stopped".into()
            })
        );
        respawn.stop_completion_done();
        table.settle(&respawn, Settlement::Proven);
        assert_eq!(table.phase(ID), WorkerPhase::Absent);
        assert_eq!(table.last_generation(ID), 11);
    }

    #[test]
    fn a_failed_start_that_built_a_runner_converts_to_a_teardown() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert!(table.convert_to_stopping(&lease));
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);
        assert!(
            !table.abandon(&lease),
            "a teardown in progress is not abandoned"
        );
        table.settle(&lease, Settlement::Proven);
        assert!(!table.is_owned(ID));
    }

    #[test]
    fn adopt_for_stop_tracks_a_disk_only_runner() {
        let mut table = LifecycleTable::new(1);
        let runner = identity(3, 0);
        let lease = table.adopt_for_stop(ID).unwrap();
        assert!(lease.record_runner(runner));
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);
        assert!(table.adopt_for_stop(ID).is_none());
        table.settle(&lease, Settlement::Unproven(Some(runner)));
        assert_eq!(table.phase(ID), WorkerPhase::Stopping);
        assert_eq!(
            table.retry_ids_after(Duration::from_secs(15)),
            vec![ID.to_string()]
        );
        assert!(table.is_owned(ID));
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::TeardownPending)
        );
        let StopDecision::TearDown {
            lease: stop,
            identity: captured,
        } = table.begin_stop(ID, "explicit_stop", false)
        else {
            panic!("available retirement custody must be claimable");
        };
        assert_eq!(stop, lease);
        assert_eq!(captured, Some(runner));
        assert!(table.current_lease(ID) == Some(lease.clone()));
        assert!(matches!(
            table.begin_stop(ID, "explicit_stop", false),
            StopDecision::AlreadyStopping
        ));
        assert!(table.claim_retry(ID, Duration::from_secs(15)).is_none());
        table.settle(&stop, Settlement::Proven);
        assert!(
            table.is_owned(ID),
            "physical proof cannot discard unacknowledged stop completion"
        );
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::TeardownPending)
        );
        let retry = table
            .claim_retry(ID, Duration::from_secs(15))
            .expect("completion debt retains claimable original custody");
        assert_eq!(retry.lease, lease);
        assert_eq!(retry.identity, Some(runner));
        retry.lease.stop_completion_done();
        table.settle(&retry.lease, Settlement::Proven);
        assert_eq!(table.phase(ID), WorkerPhase::Absent);
        let successor = table.admit(ID, ResumeKind::Spawn).unwrap();
        table.install(&successor, Some(identity(4, 1))).unwrap();
        table.settle(&lease, Settlement::Proven);
        assert!(table.current_lease(ID) == Some(successor));
        assert_eq!(table.phase(ID), WorkerPhase::Running);
    }

    #[test]
    fn capacity_counts_everything_but_an_attach_in_flight() {
        let mut table = LifecycleTable::new(1);
        let spawn = table.admit("a", ResumeKind::Spawn).unwrap();
        let attach = table.admit("b", ResumeKind::Attach).unwrap();
        let running = table.admit("c", ResumeKind::Spawn).unwrap();
        table.install(&running, None).unwrap();
        let stopping = table.adopt_for_stop("d").unwrap();
        assert_eq!(table.occupied_slots(), 3);
        assert!(table.counts_registry_record("b"));
        assert!(!table.counts_registry_record("a"));
        assert!(!table.counts_registry_record("c"));
        assert!(table.counts_registry_record("unknown"));

        table.install(&attach, Some(identity(5, 0))).unwrap();
        assert_eq!(table.occupied_slots(), 4);
        table.settle(&stopping, Settlement::Proven);
        assert!(table.abandon(&spawn));
        assert_eq!(table.occupied_slots(), 2);

        let snap = table.snapshot();
        assert_eq!(snap.get("b"), Some(&(WorkerPhase::Running, None)));
        assert_eq!(snap.get("c"), Some(&(WorkerPhase::Running, None)));
        assert_eq!(snap.len(), 2);
    }

    #[test]
    fn a_stop_asked_of_an_abandoned_resume_refuses_the_next_admit_once() {
        let mut table = LifecycleTable::new(1);
        let lease = table.admit(ID, ResumeKind::Attach).unwrap();
        assert!(matches!(
            table.begin_stop(ID, "user_stopped", false),
            StopDecision::CancelRequested
        ));
        assert!(table.abandon(&lease), "the attach failed before install");
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::TeardownPending)
        );
        let claim = table
            .claim_retry(ID, Duration::ZERO)
            .expect("cancelled construction retains completion debt");
        claim.lease.stop_completion_done();
        table.settle(&claim.lease, Settlement::Proven);
        assert_eq!(
            table.admit(ID, ResumeKind::Spawn),
            Err(AdmitError::Cancelled("user_stopped".into())),
            "the fallback spawn is refused with the stop's reason"
        );
        assert!(
            table.admit(ID, ResumeKind::Spawn).is_ok(),
            "the stop is honored once; a later resume proceeds"
        );
    }

    #[test]
    fn an_attach_epoch_is_not_a_generation() {
        let mut table = LifecycleTable::new(100);
        let lease = table.admit(ID, ResumeKind::Attach).unwrap();
        assert_eq!(table.last_generation(ID), 0, "nothing stamped yet");
        table.install(&lease, Some(identity(1, 5))).unwrap();
        assert_eq!(table.last_generation(ID), 5, "the runner's own generation");
        assert!(table.release_running(&lease));
        let stop = table.adopt_for_stop(ID).unwrap();
        assert_eq!(
            table.last_generation(ID),
            5,
            "an adopted stop stamps nothing"
        );
        table.settle(&stop, Settlement::Proven);
        let spawn = table.admit(ID, ResumeKind::Spawn).unwrap();
        assert_eq!(
            table.last_generation(ID),
            spawn.epoch(),
            "a spawn stamps its epoch"
        );
    }
}
