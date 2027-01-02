//! Request-scoped preparation liveness. A lookup never creates or renews work.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use aoe_daemon_client::preparation::{PreparationProgress, PREPARATION_KEY_HEADER};
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::{future::Either, FutureExt};

use super::auth::{
    AuthenticatedBrowserSession, AuthenticatedDeviceClient, AuthenticatedTokenHash, CallerAddress,
};
use super::principal::Principal;
use super::state::AppState;

const MAX_PREPARATIONS: usize = 1024;

type Instances = Arc<tokio::sync::RwLock<Vec<crate::session::Instance>>>;

struct LaunchIdentity {
    profile: String,
    id: String,
    generation: u64,
    sandboxed: bool,
    store: Option<(
        crate::session::Storage,
        crate::session::StorageBindingIdentity,
    )>,
}

impl LaunchIdentity {
    fn new(
        profile: &str,
        id: &str,
        generation: u64,
        sandboxed: bool,
        storage: Option<&crate::session::Storage>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            profile: profile.to_owned(),
            id: id.to_owned(),
            generation,
            sandboxed,
            store: storage
                .map(|store| {
                    store.verify_bound_profile()?;
                    Ok::<_, anyhow::Error>((store.clone(), store.bound_storage_identity()?))
                })
                .transpose()?,
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.profile == other.profile
            && self.id == other.id
            && self.generation == other.generation
            && self.sandboxed == other.sandboxed
            && self.store.as_ref().map(|(_, identity)| identity)
                == other.store.as_ref().map(|(_, identity)| identity)
    }

    fn storage_is_bound(&self) -> bool {
        self.store
            .as_ref()
            .is_none_or(|(store, _)| store.verify_bound_profile().is_ok())
    }

    fn row_matches(&self, row: &crate::session::Instance) -> bool {
        row.source_profile == self.profile
            && row.id == self.id
            && row.is_sandboxed() == self.sandboxed
            && self.storage_is_bound()
    }

    fn owns(&self, row: &crate::session::Instance, now: crate::time::Timestamp) -> bool {
        self.row_matches(row)
            && row.lifecycle_reservation_is_owned(
                crate::session::LifecycleOperation::Launch,
                self.generation,
            )
            // Host progress holds no lease and can outlive the ordinary TTL.
            && (!self.sandboxed || row.has_fresh_launch_reservation(now))
    }
}

struct LaunchHandoff {
    successor: Option<LaunchIdentity>,
}

struct LaunchBinding {
    launch: LaunchIdentity,
    // Only the explicit restart release may open this handoff. Its successor
    // is recorded by the acquiring transaction before canonical publication.
    handoff: Option<LaunchHandoff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Caller {
    Socket(u32),
    Browser([u8; 32], Option<[u8; 32]>),
    Token([u8; 32], Option<[u8; 32]>),
    Open(IpAddr, Option<[u8; 32]>),
}

fn caller(request: &Request, no_auth: bool) -> Option<Caller> {
    let extensions = request.extensions();
    let device = extensions.get::<AuthenticatedDeviceClient>().map(|v| v.0);
    match extensions.get::<Principal>()? {
        Principal::LocalPeer { uid } => Some(Caller::Socket(*uid)),
        Principal::Device => extensions
            .get::<AuthenticatedBrowserSession>()
            .map(|session| Caller::Browser(super::push::sha256_token(&session.0), device)),
        Principal::TokenHolder if no_auth => extensions
            .get::<CallerAddress>()
            .map(|address| Caller::Open(address.0, device)),
        Principal::TokenHolder => extensions
            .get::<AuthenticatedTokenHash>()
            .map(|token| Caller::Token(token.0, device)),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    caller: Caller,
    profile: String,
    key: String,
}

/// Propagated to blocking launch stores. Losing an exact lifecycle generation
/// revokes this owner even when an unlimited hook has not returned yet.
#[derive(Clone, Default)]
pub(crate) struct PreparationOwner(Arc<Owner>);

#[derive(Default)]
struct Owner {
    revoked: AtomicBool,
    delegated: AtomicBool,
    queued: AtomicUsize,
    binding: Mutex<Option<LaunchBinding>>,
    children: Mutex<Vec<Weak<Owner>>>,
}

impl PreparationOwner {
    pub(crate) fn bind_launch(
        &self,
        profile: &str,
        id: &str,
        generation: u64,
        sandboxed: bool,
        storage: Option<&crate::session::Storage>,
    ) {
        let Ok(launch) = LaunchIdentity::new(profile, id, generation, sandboxed, storage) else {
            self.revoke();
            return;
        };
        let mut binding = self
            .0
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(binding) = binding.as_ref() {
            if let Some(handoff) = binding.handoff.as_ref() {
                if !binding.launch.storage_is_bound()
                    || !handoff
                        .successor
                        .as_ref()
                        .is_some_and(|successor| successor.matches(&launch))
                {
                    self.revoke();
                }
            }
        }
        *binding = Some(LaunchBinding {
            launch,
            handoff: None,
        });
    }

    /// Called inside the exact first Launch's deliberate release transaction.
    pub(crate) fn begin_launch_handoff(&self, row: &crate::session::Instance) {
        let mut binding = self
            .0
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(binding) = binding.as_mut() {
            if binding.launch.owns(row, crate::time::Timestamp::now()) {
                binding.handoff = Some(LaunchHandoff { successor: None });
            } else {
                self.revoke();
            }
        }
    }

    /// Called inside the second acquisition, before its row is published.
    pub(crate) fn stage_launch_handoff(
        &self,
        profile: &str,
        row: &crate::session::Instance,
        storage: Option<&crate::session::Storage>,
    ) {
        let mut binding = self
            .0
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(binding) = binding.as_mut().filter(|binding| binding.handoff.is_some()) else {
            return;
        };
        if row.id == binding.launch.id
            && row.is_sandboxed() == binding.launch.sandboxed
            && Some(row.lifecycle_generation) == binding.launch.generation.checked_add(1)
            && row.lifecycle_reservation_is_owned(
                crate::session::LifecycleOperation::Launch,
                row.lifecycle_generation,
            )
        {
            match LaunchIdentity::new(
                profile,
                &row.id,
                row.lifecycle_generation,
                row.is_sandboxed(),
                storage,
            ) {
                Ok(successor)
                    if binding.launch.storage_is_bound()
                        && (profile != binding.launch.profile
                            || binding.launch.store.as_ref().map(|(_, identity)| identity)
                                == successor.store.as_ref().map(|(_, identity)| identity)) =>
                {
                    binding.handoff = Some(LaunchHandoff {
                        successor: Some(successor),
                    });
                }
                Ok(_) | Err(_) => self.revoke(),
            }
        } else {
            self.revoke();
        }
    }

    // Synchronous collection: no ownership-tree mutex guard crosses an await.
    fn collect_owners(&self, owners: &mut Vec<Self>) {
        owners.push(self.clone());
        let children = self
            .0
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for child in children.iter().filter_map(Weak::upgrade) {
            Self(child).collect_owners(owners);
        }
    }

    fn prove(&self, rows: &[crate::session::Instance], now: crate::time::Timestamp) {
        let binding = self
            .0
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(binding) = binding.as_ref() {
            if !rows.iter().any(|row| {
                binding.launch.owns(row, now)
                    || binding.handoff.as_ref().is_some_and(|handoff| {
                        (row.lifecycle_generation == binding.launch.generation
                            && row.lifecycle_reservation.is_none()
                            && binding.launch.row_matches(row))
                            || handoff.successor.as_ref().is_some_and(|launch| {
                                binding.launch.storage_is_bound() && launch.owns(row, now)
                            })
                    })
            }) {
                self.revoke();
            }
        }
    }

    pub(crate) fn revoke(&self) {
        self.0.revoked.store(true, Ordering::SeqCst);
    }

    fn is_live(&self) -> bool {
        if self.0.revoked.load(Ordering::SeqCst) {
            return false;
        }
        if !self.0.delegated.load(Ordering::SeqCst) || self.0.queued.load(Ordering::SeqCst) != 0 {
            return true;
        }
        self.0
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .any(|child| Self(child).is_live())
    }

    fn branch(&self) -> Self {
        let child = Self::default();
        let mut children = self
            .0
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        children.retain(|child| child.strong_count() != 0);
        children.push(Arc::downgrade(&child.0));
        self.0.delegated.store(true, Ordering::SeqCst);
        child
    }
}

tokio::task_local! {
    static ASYNC_OWNER: PreparationOwner;
}

thread_local! {
    static BLOCKING_OWNER: RefCell<Option<PreparationOwner>> = const { RefCell::new(None) };
}

pub(crate) fn current() -> Option<PreparationOwner> {
    ASYNC_OWNER
        .try_with(Clone::clone)
        .ok()
        .or_else(|| BLOCKING_OWNER.with(|owner| owner.borrow().clone()))
}

struct BlockingScope(Option<PreparationOwner>);

impl Drop for BlockingScope {
    fn drop(&mut self) {
        BLOCKING_OWNER.with(|owner| *owner.borrow_mut() = self.0.take());
    }
}

/// Like Tokio's helper, but preserves preparation ownership across the thread
/// boundary and restores the previous context on return or panic.
pub(crate) fn spawn_blocking<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let owner = current();
    tokio::task::spawn_blocking(move || {
        let _scope = BlockingScope(BLOCKING_OWNER.with(|slot| slot.replace(owner)));
        work()
    })
}

/// Capture context before another task is scheduled; task locals are not
/// inherited by Tokio or RuntimeWork spawns.
pub(crate) fn scope_current<F: Future>(work: F) -> impl Future<Output = F::Output> {
    // Select synchronously so the future is stored only once. An async wrapper
    // retains its captured work alongside the nested await state, multiplying
    // large launch futures through RuntimeWork and task supervision.
    match current() {
        Some(owner) => Either::Left(ASYNC_OWNER.scope(owner, work)),
        None => Either::Right(work),
    }
}

pub(crate) fn spawn<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(scope_current(work))
}

struct EndOwner(PreparationOwner);

impl Drop for EndOwner {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

/// Queued items count before they enter the concurrency window. A stopped
/// active item's unlimited hook must not silence work still waiting for a slot.
pub(crate) struct QueuedPreparations {
    owner: Option<PreparationOwner>,
    remaining: usize,
}

pub(crate) fn batch(size: usize) -> QueuedPreparations {
    let owner = current();
    if let Some(owner) = &owner {
        owner.0.queued.fetch_add(size, Ordering::SeqCst);
        if size != 0 {
            owner.0.delegated.store(true, Ordering::SeqCst);
        }
    }
    QueuedPreparations {
        owner,
        remaining: size,
    }
}

impl QueuedPreparations {
    pub(crate) fn branch<F: Future>(&mut self, work: F) -> impl Future<Output = F::Output> {
        let owner = self.owner.as_ref().map(|parent| {
            // Publish the child before consuming its queued ownership.
            let child = parent.branch();
            parent.0.queued.fetch_sub(1, Ordering::SeqCst);
            child
        });
        self.remaining -= 1;
        match owner {
            Some(owner) => {
                let end = EndOwner(owner.clone());
                Either::Left(ASYNC_OWNER.scope(
                    owner,
                    work.map(move |output| {
                        drop(end);
                        output
                    }),
                ))
            }
            None => Either::Right(work),
        }
    }
}

impl Drop for QueuedPreparations {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.0.queued.fetch_sub(self.remaining, Ordering::SeqCst);
        }
    }
}

struct Lease {
    owner: PreparationOwner,
    epoch: String,
    profile: String,
    operation: String,
    revision: AtomicU64,
    #[cfg(test)]
    revision_changed: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
pub(crate) struct HeartbeatObserver {
    lease: Arc<Lease>,
    revision: u64,
    changed: std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>,
}

#[cfg(test)]
impl HeartbeatObserver {
    pub(crate) async fn wait(mut self) {
        loop {
            self.changed.as_mut().await;
            let mut changed = Box::pin(self.lease.revision_changed.clone().notified_owned());
            let _ = changed.as_mut().enable();
            if self.lease.revision.load(Ordering::SeqCst) != self.revision {
                return;
            }
            self.changed = changed;
        }
    }
}

impl Lease {
    fn heartbeat(&self, rows: &[crate::session::Instance]) {
        let mut owners = Vec::new();
        self.owner.collect_owners(&mut owners);
        for owner in owners {
            owner.prove(rows, crate::time::Timestamp::now());
        }
        if self.owner.is_live() {
            // Caller holds the canonical read guard through linearization.
            self.revision.fetch_add(1, Ordering::SeqCst);
            #[cfg(test)]
            self.revision_changed.notify_waiters();
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Preparations(Arc<Mutex<HashMap<Key, Weak<Lease>>>>);

struct Registration {
    registry: Preparations,
    key: Key,
    lease: Arc<Lease>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.lease.owner.revoke();
        let mut entries = self
            .registry
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries
            .get(&self.key)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), Arc::as_ptr(&self.lease)))
        {
            entries.remove(&self.key);
        }
    }
}

#[cfg(test)]
static TEST_HEARTBEATS: std::sync::LazyLock<Mutex<HashMap<String, Weak<Lease>>>> =
    std::sync::LazyLock::new(Mutex::default);

// Real router fixtures use unique progress keys. Keep only weak observations:
// this index must not retain a request or renew its preparation.
#[cfg(test)]
pub(crate) fn test_observe_heartbeat(key: &str) -> HeartbeatObserver {
    let lease = TEST_HEARTBEATS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(key)
        .and_then(Weak::upgrade)
        .expect("the keyed preparation must be active before observing its heartbeat");
    let mut changed = Box::pin(lease.revision_changed.clone().notified_owned());
    let _ = changed.as_mut().enable();
    let revision = lease.revision.load(Ordering::SeqCst);
    HeartbeatObserver {
        lease,
        revision,
        changed,
    }
}

impl Preparations {
    fn register(&self, key: Key, epoch: &str, operation: &str) -> Result<Registration, StatusCode> {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries
            .get(&key)
            .and_then(Weak::upgrade)
            .is_some_and(|lease| lease.owner.is_live())
        {
            return Err(StatusCode::CONFLICT);
        }
        entries.remove(&key);
        if entries.len() >= MAX_PREPARATIONS {
            entries.retain(|_, entry| entry.upgrade().is_some_and(|lease| lease.owner.is_live()));
            if entries.len() >= MAX_PREPARATIONS {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        let lease = Arc::new(Lease {
            owner: PreparationOwner::default(),
            epoch: epoch.to_owned(),
            profile: key.profile.clone(),
            operation: operation.to_owned(),
            revision: AtomicU64::new(1),
            #[cfg(test)]
            revision_changed: Arc::new(tokio::sync::Notify::new()),
        });
        entries.insert(key.clone(), Arc::downgrade(&lease));
        #[cfg(test)]
        {
            let mut observed = TEST_HEARTBEATS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            observed.retain(|_, lease| lease.strong_count() != 0);
            observed.insert(key.key.clone(), Arc::downgrade(&lease));
        }
        Ok(Registration {
            registry: self.clone(),
            key,
            lease,
        })
    }

    fn lookup(&self, key: &Key) -> Option<Arc<Lease>> {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lease = entries.get(key)?.upgrade();
        let Some(lease) = lease.filter(|lease| lease.owner.is_live()) else {
            entries.remove(key);
            return None;
        };
        Some(lease)
    }

    fn snapshot_owned(&self, key: &Key, lease: &Arc<Lease>) -> Option<PreparationProgress> {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !std::ptr::eq(entries.get(key)?.as_ptr(), Arc::as_ptr(lease)) {
            return None;
        }
        if !lease.owner.is_live() {
            entries.remove(key);
            return None;
        }
        Some(PreparationProgress {
            epoch: lease.epoch.clone(),
            profile: lease.profile.clone(),
            operation: lease.operation.clone(),
            revision: lease.revision.load(Ordering::SeqCst),
        })
    }

    async fn snapshot_proven(
        &self,
        key: &Key,
        instances: &Instances,
    ) -> Option<PreparationProgress> {
        let lease = self.lookup(key)?;
        let rows = instances.read().await;
        let mut owners = Vec::new();
        lease.owner.collect_owners(&mut owners);
        for owner in owners {
            owner.prove(&rows, crate::time::Timestamp::now());
        }
        let snapshot = self.snapshot_owned(key, &lease);
        drop(rows);
        snapshot
    }

    #[cfg(test)]
    fn snapshot(&self, key: &Key) -> Option<PreparationProgress> {
        self.snapshot_owned(key, &self.lookup(key)?)
    }
}

async fn observe<F: Future>(
    registration: Registration,
    period: Duration,
    instances: Instances,
    work: F,
) -> F::Output {
    let owner = registration.lease.owner.clone();
    ASYNC_OWNER
        .scope(owner, async move {
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tokio::pin!(work);
            loop {
                tokio::select! {
                    biased;
                    result = &mut work => return result,
                    _ = ticks.tick() => {
                        // Continue polling work while waiting for rows: the
                        // handler itself may currently own their write guard.
                        tokio::select! {
                            biased;
                            result = &mut work => return result,
                            rows = instances.read() => {
                                registration.lease.heartbeat(&rows);
                                drop(rows);
                            }
                        }
                    }
                }
            }
        })
        .await
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn preparation_route(request: &Request) -> bool {
    request.method() == Method::POST
        && request
            .extensions()
            .get::<axum::extract::MatchedPath>()
            .is_some_and(|path| {
                matches!(
                    path.as_str(),
                    "/api/sessions"
                        | "/api/sessions/{id}/ensure"
                        | "/api/sessions/{id}/start"
                        | "/api/sessions/{id}/restart"
                        | "/api/sessions/restart-all"
                        | "/api/sessions/{id}/recreate-container"
                        | "/api/sessions/{id}/terminal"
                        | "/api/sessions/{id}/container-terminal"
                        | "/api/sessions/{id}/tools/ensure"
                        | "/api/sessions/{id}/projects"
                        | "/api/sessions/{id}/acp/spawn"
                        | "/api/sessions/{id}/acp/restart"
                        | "/api/sessions/{id}/acp/disable"
                        | "/api/sessions/{id}/acp/switch-agent"
                        | "/api/sessions/{id}/acp/switch-provider"
                        | "/api/acp/quickstart"
                        | "/api/sessions/import/launch"
                        | "/api/sandbox/login"
                        | "/api/suggestions/start"
                        | "/api/suggestions/start-batch"
                )
            })
}

/// Runs *inside* mutation_scope's detached worker and after auth, CityHall and
/// epoch admission, before body extraction or any long handler-side wait.
pub(super) async fn middleware(
    state: State<Arc<AppState>>,
    registry: Extension<Preparations>,
    request: Request,
    next: Next,
) -> Response {
    middleware_with_period(
        state,
        registry,
        request,
        next,
        aoe_daemon_client::deadlines::SANDBOX_PREPARATION_WINDOW / 6,
    )
    .await
}

async fn middleware_with_period(
    State(state): State<Arc<AppState>>,
    Extension(registry): Extension<Preparations>,
    request: Request,
    next: Next,
    period: Duration,
) -> Response {
    // Handlers retain read-only admission: Ensure can observe an existing
    // agent without launching one, so progress tracking must not reject it.
    if state.read_only
        || !preparation_route(&request)
        || !request.headers().contains_key(PREPARATION_KEY_HEADER)
    {
        return next.run(request).await;
    }
    let mut keys = request.headers().get_all(PREPARATION_KEY_HEADER).iter();
    let key = keys
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| valid_key(value));
    let Some(key) = key.filter(|_| keys.next().is_none()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(caller) = caller(&request, state.auth_mode == "none") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let key = Key {
        caller,
        profile: state.served_profile().to_string(),
        key: key.to_owned(),
    };
    let registration = match registry.register(key, state.runtime.epoch(), request.uri().path()) {
        Ok(registration) => registration,
        Err(status) => return status.into_response(),
    };
    observe(
        registration,
        period,
        state.instances.clone(),
        next.run(request),
    )
    .await
}

pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(registry): Extension<Preparations>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    let selected = caller(&request, state.auth_mode == "none")
        .zip(valid_key(&key).then_some(key))
        .map(|(caller, key)| Key {
            caller,
            profile: state.served_profile().to_string(),
            key,
        });
    let snapshot = if let Some(key) = selected {
        registry.snapshot_proven(&key, &state.instances).await
    } else {
        None
    };
    let mut response = match snapshot {
        Some(progress) => Json(progress).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    };
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key {
            caller: Caller::Token([1; 32], None),
            profile: "default".into(),
            key: uuid::Uuid::new_v4().to_string(),
        }
    }

    #[test]
    fn preparation_keys_accept_browser_fallbacks_but_bound_untrusted_input() {
        assert!(valid_key("lan-1234_random-key"));
        assert!(valid_key(&uuid::Uuid::new_v4().to_string()));
        assert!(valid_key(&"x".repeat(128)));
        for invalid in [
            "".to_owned(),
            "x".repeat(129),
            "a/b".into(),
            "a?b".into(),
            "a b".into(),
        ] {
            assert!(!valid_key(&invalid));
        }
    }

    #[test]
    fn preparation_lookup_is_scoped_and_never_renews() {
        let registry = Preparations::default();
        let key = key();
        let owner = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        let first = registry.snapshot(&key).unwrap();
        let mut other = key.clone();
        other.caller = Caller::Token([2; 32], None);
        assert!(registry.snapshot(&other).is_none());
        other = key.clone();
        other.profile = "other".into();
        assert!(registry.snapshot(&other).is_none());
        assert_eq!(registry.snapshot(&key).unwrap().revision, first.revision);
        assert_eq!(first.epoch, "epoch");
        assert_eq!(first.profile, "default");
        assert_eq!(first.operation, "/api/sessions");
        drop(owner);
        assert!(registry.snapshot(&key).is_none());
    }

    #[test]
    fn preparation_browser_identity_is_not_the_shared_token() {
        let request = |session: &str, device| {
            let mut request = Request::new(axum::body::Body::empty());
            request.extensions_mut().insert(Principal::Device);
            request
                .extensions_mut()
                .insert(AuthenticatedTokenHash([1; 32]));
            request
                .extensions_mut()
                .insert(AuthenticatedBrowserSession(session.into()));
            request
                .extensions_mut()
                .insert(AuthenticatedDeviceClient(device));
            request
        };
        let alice = caller(&request("alice", [1; 32]), false).unwrap();
        assert_ne!(alice, caller(&request("bob", [1; 32]), false).unwrap());
        assert_ne!(alice, caller(&request("alice", [2; 32]), false).unwrap());
        let mut unauthenticated = Request::new(axum::body::Body::empty());
        unauthenticated
            .extensions_mut()
            .insert(AuthenticatedDeviceClient([1; 32]));
        assert!(caller(&unauthenticated, false).is_none());
    }

    #[test]
    fn preparation_duplicate_cannot_replace_and_old_drop_cannot_remove_successor() {
        let registry = Preparations::default();
        let key = key();
        let first = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        assert!(matches!(
            registry.register(key.clone(), "epoch", "/api/other"),
            Err(StatusCode::CONFLICT)
        ));
        first.lease.owner.revoke();
        assert!(registry.snapshot(&key).is_none());
        let second = registry
            .register(key.clone(), "epoch", "/api/next")
            .unwrap();
        drop(first);
        assert_eq!(registry.snapshot(&key).unwrap().operation, "/api/next");
        drop(second);
        assert!(registry.snapshot(&key).is_none());
    }

    #[test]
    fn preparation_capacity_recovers_after_owner_completion() {
        let registry = Preparations::default();
        let mut owners: Vec<_> = (0..MAX_PREPARATIONS)
            .map(|_| registry.register(key(), "epoch", "/api/sessions").unwrap())
            .collect();
        assert!(matches!(
            registry.register(key(), "epoch", "/api/sessions"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
        owners.pop();
        assert!(registry.register(key(), "epoch", "/api/sessions").is_ok());
    }

    fn launch_row() -> (crate::session::Instance, u64) {
        let mut row = crate::session::Instance::new("Preparing", "/tmp/preparation-fixture");
        row.source_profile = "default".into();
        let generation = row
            .try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Launch,
                crate::time::Duration::seconds(60),
                crate::time::Timestamp::now(),
            )
            .unwrap();
        (row, generation)
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_canonical_supersession_fences_heartbeat_and_lookup() {
        let registry = Preparations::default();
        let key = key();
        let (row, generation) = launch_row();
        let instances: Instances = Arc::new(tokio::sync::RwLock::new(vec![row.clone()]));
        let registration = registry
            .register(key.clone(), "epoch", "/api/sessions/id/start")
            .unwrap();
        registration.lease.owner.bind_launch(
            &row.source_profile,
            &row.id,
            generation,
            row.is_sandboxed(),
            None,
        );
        let mut lookup_key = key.clone();
        lookup_key.key.push_str("-lookup");
        let lookup = registry
            .register(lookup_key.clone(), "epoch", "/api/sessions/id/start")
            .unwrap();
        lookup.lease.owner.bind_launch(
            &row.source_profile,
            &row.id,
            generation,
            row.is_sandboxed(),
            None,
        );
        let lease = registration.lease.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(observe(
            registration,
            Duration::from_millis(10),
            instances.clone(),
            async {
                _ = entered.send(());
                finished.await.unwrap();
            },
        ));
        started.await.unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        let revision = registry
            .snapshot_proven(&key, &instances)
            .await
            .unwrap()
            .revision;
        assert!(revision > 1);
        {
            let mut rows = instances.write().await;
            rows[0].lifecycle_generation += 1;
            let reservation = rows[0].lifecycle_reservation.as_mut().unwrap();
            reservation.generation += 1;
            reservation.op = crate::session::LifecycleOperation::Stop;
        }
        // Lookup proves the generation immediately, without a renewal timer.
        assert!(registry
            .snapshot_proven(&lookup_key, &instances)
            .await
            .is_none());
        tokio::time::advance(Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(lease.revision.load(Ordering::SeqCst), revision);
        assert!(registry.snapshot(&key).is_none());
        assert!(!worker.is_finished(), "the stopped hook still runs");
        finish.send(()).unwrap();
        worker.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn preparation_structured_restart_handoff_keeps_keyed_progress_and_stop_fences() {
        use crate::server::api::sessions::launch_hook_gate::{arm, Stage};
        use crate::session::{Instance, LifecycleOperation, Status, Storage};
        use tower::ServiceExt;

        const PERIOD: Duration = Duration::from_millis(10);
        async fn short_preparation(
            state: State<Arc<AppState>>,
            registry: Extension<Preparations>,
            request: Request,
            next: Next,
        ) -> Response {
            middleware_with_period(state, registry, request, next, PERIOD).await
        }
        async fn progress(app: &axum::Router, key: &str) -> PreparationProgress {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/preparations/{key}"))
                        .header("authorization", "Bearer preparation-test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "GET during AfterTeardown or second Launch"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        async fn advancing_progress(app: &axum::Router, key: &str) {
            tokio::time::pause();
            let before = progress(app, key).await;
            tokio::time::advance(PERIOD * 2).await;
            tokio::task::yield_now().await;
            let after = progress(app, key).await;
            tokio::time::resume();
            assert_eq!(after.epoch, before.epoch);
            assert_eq!(after.profile, before.profile);
            assert_eq!(after.operation, before.operation);
            assert!(
                after.revision > before.revision,
                "scheduled observer heartbeat must advance"
            );
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let (pin, _) = crate::session::test_support::fake_sandbox_pin(runtime.path(), "c1", 0, "");
        for stop_in_gap in [false, true] {
            let mut row = Instance::new("preparation restart", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.status = Status::Running;
            // No provider login or container work is needed to exercise native
            // reservation admission and the real pre-hook handoff.
            row.tool = "custom".into();
            row.command = "sh".into();
            row.acp_session_id = Some("original-conversation".into());
            row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": "preparation-restart", "container_id": "c1"
            })).unwrap());
            row.sandbox_pin = Some(pin.clone());
            crate::server::test_support::select_retained_for_test(&mut row);
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                vec![row.clone()],
                vec!["localhost".into()],
                Vec::new(),
                Some("preparation-test-token".into()),
                |state| state.auth_mode = "token",
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let registry = Preparations::default();
            let app = axum::Router::new()
                .route("/api/preparations/{key}", axum::routing::get(get))
                .route(
                    "/api/sessions/{id}/restart",
                    axum::routing::post(crate::server::api::restart_session),
                )
                .route(
                    "/api/sessions/{id}/stop",
                    axum::routing::post(crate::server::api::stop_session),
                )
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    short_preparation,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    super::super::runtime::mutation_scope,
                ))
                .layer(Extension(registry.clone()))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    super::super::runtime::epoch_gate,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    super::super::access::cityhall_gate,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    super::super::auth::auth_middleware,
                ))
                .with_state(state.clone());
            let key = uuid::Uuid::new_v4().to_string();
            let (entered, release) = arm(&row.id, Stage::AfterTeardown);
            let restarting = tokio::spawn(
                app.clone().oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/api/sessions/{}/restart", row.id))
                        .header("authorization", "Bearer preparation-test-token")
                        .header(PREPARATION_KEY_HEADER, &key)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                ),
            );
            tokio::time::timeout(Duration::from_secs(10), entered)
                .await
                .unwrap()
                .unwrap();
            let (selected, lease) = {
                let entries = registry.0.lock().unwrap();
                let (selected, lease) = entries
                    .iter()
                    .find(|(selected, _)| selected.key == key)
                    .unwrap();
                (selected.clone(), lease.upgrade().unwrap())
            };
            let storage = Storage::open_unwatched("default").unwrap();
            let released = storage.load().unwrap().remove(0);
            assert!(released.lifecycle_reservation.is_none());
            assert!(released.lifecycle_generation > row.lifecycle_generation);
            advancing_progress(&app, &key).await;
            let (release, pending) = if stop_in_gap {
                let mut pending = released.clone();
                pending
                    .try_acquire_lifecycle_reservation(
                        LifecycleOperation::Launch,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        crate::time::Timestamp::now(),
                    )
                    .unwrap();
                (release, pending)
            } else {
                let (entered, hooks) = arm(&row.id, Stage::BeforeHooks);
                release.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(10), entered)
                    .await
                    .unwrap()
                    .unwrap();
                let next = storage.load().unwrap().remove(0);
                assert_eq!(next.lifecycle_generation, released.lifecycle_generation + 1);
                assert!(next.lifecycle_reservation_is_owned(
                    LifecycleOperation::Launch,
                    next.lifecycle_generation
                ));
                advancing_progress(&app, &key).await;
                (hooks, next)
            };
            // This independently held owner has never been observed. It models
            // the pending second bind when Stop commits before the next tick.
            let delayed_key = format!("{key}-delayed");
            let mut delayed_selection = selected;
            delayed_selection.key.clone_from(&delayed_key);
            let delayed_registration = registry
                .register(
                    delayed_selection,
                    state.runtime.epoch(),
                    &format!("/api/sessions/{}/restart", row.id),
                )
                .unwrap();
            let delayed = &delayed_registration.lease.owner;
            let mut first = released.clone();
            first.lifecycle_reservation = Some(crate::session::LifecycleReservation {
                op: LifecycleOperation::Launch,
                generation: first.lifecycle_generation,
                at: crate::time::Timestamp::now(),
                owner: None,
            });
            delayed.bind_launch(
                &first.source_profile,
                &first.id,
                first.lifecycle_generation,
                first.is_sandboxed(),
                None,
            );
            delayed.begin_launch_handoff(&first);
            delayed.stage_launch_handoff(&pending.source_profile, &pending, None);
            assert!(delayed.is_live(), "the unobserved pending bind starts live");
            if stop_in_gap {
                // A second process can commit Stop while this request still owns
                // in-process exclusion during the deliberate released-generation gap.
                tokio::time::timeout(
                    Duration::from_secs(10),
                    crate::server::api::sessions::stop_structured_with_commit(
                        &state,
                        "default".into(),
                        &row.id,
                        crate::server::api::sessions::StructuredStopTarget::Session {
                            turn: None,
                            highest_seq: None,
                        },
                        None,
                    ),
                )
                .await
                .expect("native Stop must not wait for the restarting request")
                .unwrap_or_else(|response| panic!("Stop failed: {}", response.status()));
            } else {
                let stop = app.clone().oneshot(launch_request(
                    Method::POST,
                    &format!("/api/sessions/{}/stop", row.id),
                    None,
                    "",
                ));
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(10), stop)
                        .await
                        .unwrap()
                        .unwrap()
                        .status(),
                    StatusCode::OK
                );
            }
            let stopped = storage.load().unwrap().remove(0);
            assert!(stopped.lifecycle_generation > released.lifecycle_generation);
            // No prove, lookup or heartbeat on delayed preceded this stale bind.
            delayed.bind_launch(
                &pending.source_profile,
                &pending.id,
                pending.lifecycle_generation,
                pending.is_sandboxed(),
                None,
            );
            let delayed_response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/preparations/{delayed_key}"))
                        .header("authorization", "Bearer preparation-test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                delayed_response.status(),
                StatusCode::NOT_FOUND,
                "first observation after a delayed bind must still fence Stop"
            );
            assert!(!delayed.is_live());
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/preparations/{key}"))
                        .header("authorization", "Bearer preparation-test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "Stop fences either exact generation"
            );
            let revision = lease.revision.load(Ordering::SeqCst);
            tokio::time::pause();
            tokio::time::advance(PERIOD * 2).await;
            tokio::task::yield_now().await;
            tokio::time::resume();
            assert_eq!(lease.revision.load(Ordering::SeqCst), revision);
            release.send(()).unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), restarting)
                    .await
                    .expect("fenced restart must settle")
                    .unwrap()
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT,
            );
            assert_eq!(
                storage.load().unwrap()[0].lifecycle_generation,
                stopped.lifecycle_generation
            );
        }
    }

    #[test]
    fn preparation_launch_handoff_requires_explicit_release_and_exact_staged_successor() {
        use crate::session::{Instance, LifecycleOperation};

        let (row, generation) = launch_row();
        for moved in [false, true] {
            let owner = PreparationOwner::default();
            owner.bind_launch(
                &row.source_profile,
                &row.id,
                generation,
                row.is_sandboxed(),
                None,
            );
            owner.begin_launch_handoff(&row);
            let mut released = row.clone();
            released.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
            owner.prove(
                std::slice::from_ref(&released),
                crate::time::Timestamp::now(),
            );
            assert!(owner.is_live());
            let mut next = released.clone();
            next.try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
            if moved {
                next.source_profile = "destination".into();
            }
            // Only our acquiring transaction may identify the successor. A
            // coincidentally adjacent Launch must not count as owned progress.
            let stranger = PreparationOwner::default();
            stranger.bind_launch(
                &row.source_profile,
                &row.id,
                generation,
                row.is_sandboxed(),
                None,
            );
            stranger.begin_launch_handoff(&row);
            stranger.prove(std::slice::from_ref(&next), crate::time::Timestamp::now());
            assert!(!stranger.is_live());
            owner.stage_launch_handoff(&next.source_profile, &next, None);
            owner.prove(
                std::slice::from_ref(&released),
                crate::time::Timestamp::now(),
            );
            assert!(owner.is_live(), "old canonical row before adoption");
            owner.prove(std::slice::from_ref(&next), crate::time::Timestamp::now());
            assert!(owner.is_live(), "new canonical row before second bind");
            owner.bind_launch(
                &next.source_profile,
                &next.id,
                next.lifecycle_generation,
                next.is_sandboxed(),
                None,
            );
            owner.prove(std::slice::from_ref(&next), crate::time::Timestamp::now());
            assert!(owner.is_live());

            // Stop's generation remains a fence even after its reservation is
            // released and even if the request later tries to bind again.
            next.release_lifecycle_reservation_if_owned(
                LifecycleOperation::Launch,
                next.lifecycle_generation,
            );
            next.try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
            next.release_lifecycle_reservation_if_owned(
                LifecycleOperation::Stop,
                next.lifecycle_generation,
            );
            // Bind the stale Launch snapshot before the first post-Stop proof.
            // Its generation, not prior observation of Stop, must fence it.
            owner.bind_launch(
                &next.source_profile,
                &next.id,
                next.lifecycle_generation - 1,
                next.is_sandboxed(),
                None,
            );
            owner.prove(std::slice::from_ref(&next), crate::time::Timestamp::now());
            assert!(!owner.is_live());
        }
    }

    #[test]
    fn preparation_host_progress_outlives_ttl_without_renewal_or_commit_authority() {
        use crate::session::{Instance, LifecycleOperation, Status};
        let (row, generation) = launch_row();
        let at = row.lifecycle_reservation.as_ref().unwrap().at;
        let after_ttl = at + crate::time::Duration::minutes(11);
        let owner = PreparationOwner::default();
        owner.bind_launch(&row.source_profile, &row.id, generation, false, None);
        owner.prove(std::slice::from_ref(&row), after_ttl);
        assert!(owner.is_live());
        assert!(!row.has_fresh_launch_reservation(after_ttl));
        assert_eq!(row.lifecycle_reservation.as_ref().unwrap().at, at);
        let mut next = row.clone();
        next.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            after_ttl,
        )
        .unwrap();
        assert!(!next.finish_lifecycle_status(
            LifecycleOperation::Launch,
            generation,
            Status::Running
        ));
        owner.prove(std::slice::from_ref(&next), after_ttl);
        assert!(!owner.is_live());

        for initially_sandboxed in [false, true] {
            let mut original = row.clone();
            original.sandbox_info = initially_sandboxed.then(|| {
                serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "test-image", "container_name": "preparation-mode"
                }))
                .unwrap()
            });
            let mode_owner = PreparationOwner::default();
            mode_owner.bind_launch(
                &original.source_profile,
                &original.id,
                generation,
                initially_sandboxed,
                None,
            );
            mode_owner.prove(std::slice::from_ref(&original), after_ttl);
            assert!(
                mode_owner.is_live(),
                "sandbox retains its fresh 30-minute window"
            );
            let mut changed = original.clone();
            changed.sandbox_info =
                if initially_sandboxed {
                    None
                } else {
                    Some(serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": "preparation-mode"
            })).unwrap())
                };
            mode_owner.prove(std::slice::from_ref(&changed), after_ttl);
            assert!(
                !mode_owner.is_live(),
                "changing launch mode cannot borrow the other's proof"
            );
        }
        let mut sandbox = row.clone();
        sandbox.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": "preparation-expiry"
            }))
            .unwrap(),
        );
        let expired = PreparationOwner::default();
        expired.bind_launch(&sandbox.source_profile, &sandbox.id, generation, true, None);
        expired.prove(&[sandbox], at + crate::time::Duration::minutes(30));
        assert!(
            !expired.is_live(),
            "sandbox still requires a fresh owned renewal"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn preparation_bound_host_store_replacement_irrevocably_revokes_progress() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let (row, generation) = launch_row();
        let owner = PreparationOwner::default();
        owner.bind_launch(
            &row.source_profile,
            &row.id,
            generation,
            false,
            Some(&storage),
        );
        owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
        assert!(owner.is_live());
        let path = crate::session::get_profile_dir_path("default").unwrap();
        let retired = path.with_file_name("preparation-retired");
        std::fs::rename(&path, &retired).unwrap();
        let replacement = crate::session::Storage::new_unwatched("default").unwrap();
        owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
        assert!(!owner.is_live());
        owner.bind_launch(
            &row.source_profile,
            &row.id,
            generation,
            false,
            Some(&replacement),
        );
        owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
        assert!(
            !owner.is_live(),
            "a later bind cannot undo observed root revocation"
        );
    }

    #[cfg(unix)]
    fn launch_router(state: Arc<AppState>, registry: Preparations) -> axum::Router {
        async fn short_preparation(
            state: State<Arc<AppState>>,
            registry: Extension<Preparations>,
            request: Request,
            next: Next,
        ) -> Response {
            middleware_with_period(state, registry, request, next, Duration::from_millis(10)).await
        }
        axum::Router::new()
            .route("/api/preparations/{key}", axum::routing::get(get))
            .route(
                "/api/sessions/{id}/restart",
                axum::routing::post(crate::server::api::restart_session),
            )
            .route(
                "/api/sessions/{id}/recreate-container",
                axum::routing::post(crate::server::api::recreate_container),
            )
            .route(
                "/api/sessions/{id}/stop",
                axum::routing::post(crate::server::api::stop_session),
            )
            .route(
                "/api/sessions/{id}/acp/stop-worker",
                axum::routing::post(crate::server::api::stop_acp_worker),
            )
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                short_preparation,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::runtime::mutation_scope,
            ))
            .layer(Extension(registry))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::runtime::epoch_gate,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::access::cityhall_gate,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::auth::auth_middleware,
            ))
            .with_state(state)
    }

    #[cfg(unix)]
    fn launch_request(method: Method, path: &str, key: Option<&str>, body: &str) -> Request {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer preparation-test-token");
        if !body.is_empty() {
            request = request.header("content-type", "application/json");
        }
        if let Some(key) = key {
            request = request.header(PREPARATION_KEY_HEADER, key);
        }
        request
            .body(axum::body::Body::from(body.to_owned()))
            .unwrap()
    }

    #[cfg(unix)]
    async fn preparation_gate(
        listener: &tokio::net::TcpListener,
    ) -> tokio::io::BufReader<tokio::net::TcpStream> {
        use tokio::io::AsyncBufReadExt;
        tokio::time::timeout(Duration::from_secs(10), async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio::io::BufReader::new(stream);
            let mut ready = String::new();
            stream.read_line(&mut ready).await.unwrap();
            assert_eq!(ready, "ready\n");
            stream
        })
        .await
        .expect("real preparation must enter its engine/hook gate")
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn preparation_host_repo_hook_stop_fences_progress_before_hook_release() {
        use crate::session::{Instance, LifecycleOperation, Status, Storage};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tower::ServiceExt;

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let command = format!("bash -c 'exec 3<>/dev/tcp/127.0.0.1/{}; printf \"ready\\n\" >&3; IFS= read -r -t 20 reply <&3 || exit 1; [ \"$reply\" = release ] || exit 1; printf \"released\\n\" >&3'", listener.local_addr().unwrap().port());
        let repo_dir = project.path().join(".agent-of-empires");
        std::fs::create_dir(&repo_dir).unwrap();
        std::fs::write(
            repo_dir.join("config.toml"),
            format!("[hooks]\non_launch = [{}]\n", toml::Value::String(command)),
        )
        .unwrap();
        let hooks = crate::session::config::repo_config::load_repo_config(project.path())
            .unwrap()
            .unwrap()
            .hooks()
            .unwrap();
        crate::session::config::repo_config::trust_repo(
            project.path(),
            Some(&crate::session::config::repo_config::compute_hooks_hash(
                &hooks,
            )),
            None,
        )
        .unwrap();
        let mut row = Instance::new("host preparation hook", project.path().to_str().unwrap());
        row.ever_confirmed_present = true;
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.status = Status::Running;
        row.tool = "custom".into();
        row.command = "sh".into();
        row.acp_session_id = Some("original-conversation".into());
        crate::server::test_support::select_retained_for_test(&mut row);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![row.clone()],
            vec!["localhost".into()],
            Vec::new(),
            Some("preparation-test-token".into()),
            |state| state.auth_mode = "token",
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let registry = Preparations::default();
        let app = launch_router(state.clone(), registry.clone());
        let key = uuid::Uuid::new_v4().to_string();
        let restarting = tokio::spawn(app.clone().oneshot(launch_request(
            Method::POST,
            &format!("/api/sessions/{}/restart", row.id),
            Some(&key),
            "",
        )));
        let mut hook = preparation_gate(&listener).await;
        let storage = Storage::open_unwatched("default").unwrap();
        let reserved = storage.load().unwrap().remove(0);
        let timestamp = reserved.lifecycle_reservation.as_ref().unwrap().at;
        let response = app
            .clone()
            .oneshot(launch_request(
                Method::GET,
                &format!("/api/preparations/{key}"),
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let lease = registry
            .0
            .lock()
            .unwrap()
            .values()
            .find_map(Weak::upgrade)
            .unwrap();
        let owners = &mut Vec::new();
        lease.owner.collect_owners(owners);
        for owner in owners {
            owner.prove(
                std::slice::from_ref(&reserved),
                timestamp + crate::time::Duration::minutes(11),
            );
        }
        assert!(
            lease.owner.is_live(),
            "the actual host Launch binds without imposing a progress TTL"
        );
        assert_eq!(
            storage.load().unwrap()[0]
                .lifecycle_reservation
                .as_ref()
                .unwrap()
                .at,
            timestamp
        );
        let registration = {
            let rows = state.instances.read().await;
            state
                .runtime
                .launch_cancellations
                .register(&storage, &reserved, &rows)
                .unwrap()
        };
        assert!(!registration.token().is_cancelled());
        // Unlike image preparation, the Repo hook runs outside the title and
        // lifecycle locks, so conditional Stop can reach its authoritative checks.
        let stop_path = format!("/api/sessions/{}/stop", row.id);
        for body in ["{\"if_turn_seq\":999}", "{\"if_highest_seq\":999}"] {
            let refused = app
                .clone()
                .oneshot(launch_request(Method::POST, &stop_path, None, body));
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), refused)
                    .await
                    .unwrap()
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            assert!(
                !registration.token().is_cancelled(),
                "refused conditional Stop has no preparation effect: {body}"
            );
            assert_eq!(
                storage.load().unwrap()[0].lifecycle_generation,
                reserved.lifecycle_generation
            );
        }
        let stopped = app
            .clone()
            .oneshot(launch_request(Method::POST, &stop_path, None, ""));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), stopped)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(
            !restarting.is_finished(),
            "Stop must not kill or bound the user hook"
        );
        let stopped = storage.load().unwrap().remove(0);
        assert!(stopped.lifecycle_generation > reserved.lifecycle_generation);
        // A later canonical observation belongs to Stop, not to the blocked
        // launch's older runtime snapshot. Its error path must not adopt over it.
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|current| current.id == row.id)
            .unwrap()
            .ever_confirmed_present = true;
        assert_eq!(
            app.clone()
                .oneshot(launch_request(
                    Method::GET,
                    &format!("/api/preparations/{key}"),
                    None,
                    ""
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let revision = lease.revision.load(Ordering::SeqCst);
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(30)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        assert_eq!(lease.revision.load(Ordering::SeqCst), revision);
        hook.get_mut().write_all(b"release\n").await.unwrap();
        let mut acknowledgement = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            hook.read_line(&mut acknowledgement),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            acknowledgement, "released\n",
            "the original Repo hook must survive Stop and consume its release"
        );
        drop(hook);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), restarting)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert!(state.instances.read().await.iter().find(|current| current.id == row.id).unwrap().ever_confirmed_present,
            "a failed old Launch must not publish runtime fields using the reconciled successor generation");
        let retained = storage.load().unwrap().remove(0);
        assert_eq!(retained.lifecycle_generation, stopped.lifecycle_generation);
        assert_eq!(retained.status, Status::Stopped);
        assert!(!retained.lifecycle_reservation_is_owned(
            LifecycleOperation::Launch,
            reserved.lifecycle_generation
        ));
    }

    #[cfg(all(unix, debug_assertions))]
    #[tokio::test]
    #[serial_test::serial]
    async fn preparation_standard_restart_and_recreate_stop_cold_build_without_releasing_it() {
        use crate::containers::{image_pull, ContainerRuntime};
        use crate::session::{Instance, Status, Storage};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        use tower::ServiceExt;

        async fn response_details(response: Response) -> String {
            let status = response.status();
            let body = tokio::time::timeout(
                Duration::from_secs(5),
                axum::body::to_bytes(response.into_body(), 64 * 1024),
            )
            .await;
            match body {
                Ok(Ok(body)) => format!("HTTP {status}: {}", String::from_utf8_lossy(&body)),
                result => format!("HTTP {status}: unreadable response body: {result:?}"),
            }
        }

        for (route, shared) in [
            ("restart", false),
            ("recreate-container", false),
            ("restart", true),
            ("recreate-container", true),
        ] {
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let runtime_dir = tempfile::tempdir().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let script = format!(
                r#"#!/bin/bash
cd "${{0%/*}}"
printf '%s\n' "$*" >> calls
case "$*" in
    'container inspect '*)
        target="${{!#}}"
        if [ -e second-container ] && [ "$target" = "$(cat second-container)" ]; then
            echo 'Error: No such container' >&2; exit 1
        fi
        [ ! -e removed ] || {{ echo 'Error: No such container' >&2; exit 1; }}
        case "$*" in
            *State.Running*) echo false ;;
            *.Id*) echo old ;;
            *agent-tool*) echo previous-agent ;;
            *) echo '[{{"Id":"old","State":{{"Running":false}},"Mounts":[]}}]' ;;
        esac ;;
    'image inspect --format'*) echo sha256:0123456789abcdef ;;
    'image inspect aoe-sandbox:'*) [ -e built ] || {{ echo 'Error: No such image' >&2; exit 1; }} ;;
    'image inspect '*) echo '[{{"Config":{{}}}}]' ;;
    build*)
        cat >/dev/null
        exec 3<>/dev/tcp/127.0.0.1/{port}
        printf 'ready\n%s\n' "$3" >&3
        if ! IFS= read -r -t 20 reply <&3; then
            : > gate-expired
            printf 'timeout\n' >&3
            exit 1
        fi
        [ "$reply" = release ] || exit 1
        : > built
        printf 'released\n' >&3 ;;
    'rm '*) : > removed ;;
    run*) printf '%s\n' "$*" >> created; exit 1 ;;
esac
"#,
                port = listener.local_addr().unwrap().port()
            );
            let docker = runtime_dir.path().join("docker");
            crate::session::test_support::write_script(
                &docker,
                &format!(
                    "exec bash -c {} \"$0\" \"$@\"",
                    crate::session::environment::shell_escape_script_word(&script)
                ),
            );
            let _path = crate::session::test_support::path_prepended(runtime_dir.path());
            let _routing = crate::session::test_support::EnvGuard::unset(&[
                "DOCKER_HOST",
                "DOCKER_CONTEXT",
                "DOCKER_TLS_VERIFY",
                "DOCKER_CERT_PATH",
            ]);
            crate::session::test_support::install_agent_plugin(
                "acme.preparation", "id = \"acme.preparation\"\nname = \"Preparation\"\nversion = \"0.1.0\"\napi_version = 76\n[[agent_integrations]]\ntool = \"helper\"\ncommand = \"helper\"\n[[agent_integrations.sandbox_layers]]\nrun = [[\"true\"]]\n",
            );
            let mut row = Instance::new("cold preparation", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.status = Status::Running;
            row.tool = "helper".into();
            row.command = "helper".into();
            row.acp_session_id = Some("original-conversation".into());
            row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": format!("aoe-sandbox-{}", row.id)
            })).unwrap());
            crate::session::test_support::admit_sandbox_store(&row);
            crate::server::test_support::select_retained_for_test(&mut row);
            let other = shared.then(|| {
                let mut other = row.clone();
                other.id =
                    Instance::new("other cold preparation", project.path().to_str().unwrap()).id;
                other.title = "other cold preparation".into();
                other.acp_session_id = Some(format!("other-conversation-{}", other.id));
                other.sandbox_info.as_mut().unwrap().container_name =
                    format!("aoe-sandbox-{}", other.id);
                std::fs::write(
                    runtime_dir.path().join("second-container"),
                    &other.sandbox_info.as_ref().unwrap().container_name,
                )
                .unwrap();
                crate::session::test_support::admit_sandbox_store(&other);
                crate::server::test_support::select_retained_for_test(&mut other);
                other
            });
            let mut initial = vec![row.clone()];
            initial.extend(other.iter().cloned());
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                initial.clone(),
            );
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                initial,
                vec!["localhost".into()],
                Vec::new(),
                Some("preparation-test-token".into()),
                |state| state.auth_mode = "token",
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let app = launch_router(state.clone(), Preparations::default());
            let key = uuid::Uuid::new_v4().to_string();
            // Half the routes deliberately have no progress header: cancellation
            // belongs to the daemon Launch, not to the opt-in GET protocol.
            let progress_key = (!shared).then_some(key.as_str());
            let mut restarting = tokio::spawn(app.clone().oneshot(launch_request(
                Method::POST,
                &format!("/api/sessions/{}/{route}", row.id),
                progress_key,
                "",
            )));
            let arrival = async {
                let (stream, _) = listener.accept().await?;
                let mut stream = tokio::io::BufReader::new(stream);
                let mut ready = String::new();
                stream.read_line(&mut ready).await?;
                if ready != "ready\n" {
                    return Err(std::io::Error::other(format!(
                        "unexpected engine readiness: {ready:?}"
                    )));
                }
                let mut tag = String::new();
                stream.read_line(&mut tag).await?;
                Ok((stream, tag.trim().to_owned()))
            };
            let mut completed = false;
            let arrived = tokio::select! {
                result = &mut restarting => {
                    completed = true;
                    let details = match result {
                        Ok(Ok(response)) => response_details(response).await,
                        result => format!("request task failed: {result:?}"),
                    };
                    Err(format!("request completed before entering the cold build: {details}"))
                }
                result = tokio::time::timeout(Duration::from_secs(10), arrival) => {
                    match result {
                        Ok(Ok(arrived)) => Ok(arrived),
                        result => Err(format!("cold-build gate arrival failed: {result:?}")),
                    }
                }
            };
            let (mut engine, tag) = match arrived {
                Ok(arrived) => arrived,
                Err(mut details) => {
                    // Read only failure fields before cleanup Stop replaces them,
                    // never the full row, headers or configuration.
                    let cached_failure = tokio::time::timeout(Duration::from_secs(5), async {
                        let rows = state.instances.read().await;
                        rows.iter()
                            .find(|current| current.id == row.id)
                            .map(|current| {
                                (
                                    current.status,
                                    current.lifecycle_generation,
                                    current.last_error.clone(),
                                    current.sandbox_image_error,
                                )
                            })
                    })
                    .await;
                    details.push_str(&format!("\ncanonical failure (status, generation, error, image error): {cached_failure:?}"));
                    // The middleware owns a detached mutation: aborting only the
                    // request task would leave its real engine work behind.
                    let stop = tokio::time::timeout(
                        Duration::from_secs(5),
                        app.clone().oneshot(launch_request(
                            Method::POST,
                            &format!("/api/sessions/{}/stop", row.id),
                            None,
                            "",
                        )),
                    )
                    .await;
                    let stop = stop.map(|result| result.map(|response| response.status()));
                    details.push_str(&format!("\ncleanup Stop: {stop:?}"));
                    if !completed {
                        match tokio::time::timeout(Duration::from_secs(5), &mut restarting).await {
                            Ok(Ok(Ok(response))) => details.push_str(&format!(
                                "\nrequest after cleanup: {}",
                                response_details(response).await
                            )),
                            Ok(result) => {
                                details.push_str(&format!("\nrequest after cleanup: {result:?}"))
                            }
                            Err(error) => {
                                details.push_str(&format!("\nrequest cleanup timed out: {error}"));
                                restarting.abort();
                                _ = restarting.await;
                            }
                        }
                    }
                    let drained =
                        tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
                            .await;
                    let calls = std::fs::read_to_string(runtime_dir.path().join("calls"));
                    panic!("{route}, shared={shared}: {details}\nruntime work drained: {drained:?}\nruntime calls: {calls:?}");
                }
            };
            assert!(
                tag.starts_with("aoe-sandbox:"),
                "must reach the actual cold layer build"
            );
            let storage = Storage::open_unwatched("default").unwrap();
            let reserved = storage.load().unwrap().remove(0);
            let registration = {
                let rows = state.instances.read().await;
                state
                    .runtime
                    .launch_cancellations
                    .register(&storage, &reserved, &rows)
                    .unwrap()
            };
            assert!(!registration.token().is_cancelled());
            let stop_path = format!("/api/sessions/{}/stop", row.id);
            let mut unauthenticated = launch_request(Method::POST, &stop_path, None, "");
            unauthenticated.headers_mut().remove("authorization");
            assert_eq!(
                app.clone().oneshot(unauthenticated).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                app.clone()
                    .oneshot(launch_request(Method::POST, &stop_path, None, "{invalid"))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
            let worker_only = app.clone().oneshot(launch_request(
                Method::POST,
                &format!("/api/sessions/{}/acp/stop-worker", row.id),
                None,
                "{\"timeout_secs\":0,\"worker_only\":true}",
            ));
            let absent = tokio::time::timeout(Duration::from_secs(10), worker_only)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(absent.status(), StatusCode::OK);
            let absent = axum::body::to_bytes(absent.into_body(), 4096)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&absent).unwrap()["outcome"],
                "absent"
            );
            assert!(
                !registration.token().is_cancelled(),
                "worker_only must not cancel a Session's pending preparation"
            );
            let build_key = image_pull::PullKey {
                operation: image_pull::Operation::Build,
                ..ContainerRuntime::docker().pull_key(&tag)
            };
            let other_restarting = other.as_ref().map(|other| {
                tokio::spawn(app.clone().oneshot(launch_request(
                    Method::POST,
                    &format!("/api/sessions/{}/{route}", other.id),
                    None,
                    "",
                )))
            });
            let other_registration = if let Some(other) = &other {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    image_pull::wait_for_waiters_for_test(&build_key, 2),
                )
                .await
                .expect("both actual Session launches must subscribe before Stop");
                assert_eq!(image_pull::waiters_for_test(&build_key), 2);
                let rows = state.instances.read().await;
                let owned = rows.iter().find(|current| current.id == other.id).unwrap();
                let registration = state
                    .runtime
                    .launch_cancellations
                    .register(&storage, owned, &rows)
                    .unwrap();
                assert!(!registration.token().is_cancelled());
                Some(registration)
            } else {
                None
            };
            if shared {
                state.rename_served_profile("test", "renamed-served-profile");
            }
            assert!(
                !runtime_dir.path().join("gate-expired").exists(),
                "fixture deadline must not release preparation during refusal controls"
            );
            assert!(engine.buffer().is_empty());
            assert!(
                matches!(engine.get_ref().try_read(&mut [0u8; 1]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "engine must still be causally blocked immediately before Stop"
            );
            let before_stop = std::fs::read_to_string(runtime_dir.path().join("calls")).unwrap();
            assert!(!runtime_dir.path().join("created").exists());
            if route == "restart" {
                assert!(
                    !runtime_dir.path().join("removed").exists(),
                    "old container stays until its replacement image is ready: {before_stop}"
                );
            }
            let stop = app.clone().oneshot(launch_request(
                Method::POST,
                &format!("/api/sessions/{}/stop", row.id),
                None,
                "",
            ));
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), stop)
                    .await
                    .expect("Stop must interrupt preparation before the engine gate releases")
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
            assert!(registration.token().is_cancelled());
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), restarting)
                    .await
                    .expect("standard preparation must settle while its build stays gated")
                    .unwrap()
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            assert!(
                !runtime_dir.path().join("gate-expired").exists(),
                "Stop must not settle because the fixture gate timed out"
            );
            assert!(
                !runtime_dir.path().join("created").exists(),
                "cancelled generation cannot create or commit"
            );
            let stopped = storage.load().unwrap().remove(0);
            assert_eq!(stopped.status, Status::Stopped);
            assert!(stopped.lifecycle_generation > reserved.lifecycle_generation);
            if let Some(other_restarting) = other_restarting {
                assert_eq!(
                    image_pull::waiters_for_test(&build_key),
                    1,
                    "only the stopped Session leaves the actual shared build"
                );
                assert!(!other_registration.as_ref().unwrap().token().is_cancelled());
                assert!(!other_restarting.is_finished());
                assert!(
                    matches!(engine.get_ref().try_read(&mut [0u8; 1]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                    "one cancelled launch must not kill another Session's build waiter"
                );
                engine.get_mut().write_all(b"release\n").await.unwrap();
                let mut acknowledgement = String::new();
                tokio::time::timeout(
                    Duration::from_secs(10),
                    engine.read_line(&mut acknowledgement),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(acknowledgement, "released\n");
                // The second real launch must get past successful image preparation
                // and reach the fixture's intentionally failing container create.
                let response = tokio::time::timeout(Duration::from_secs(10), other_restarting)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert!(!other_registration.as_ref().unwrap().token().is_cancelled());
                assert!(runtime_dir.path().join("built").exists());
                let creates = std::fs::read_to_string(runtime_dir.path().join("created")).unwrap();
                assert!(creates.contains(&other.as_ref().unwrap().id));
                assert!(
                    !creates.contains(&row.id),
                    "only the surviving Session may reach create"
                );
            } else {
                let mut tail = Vec::new();
                tokio::time::timeout(Duration::from_secs(10), engine.read_to_end(&mut tail))
                    .await
                    .expect("last waiter departure must reap the gated engine process")
                    .unwrap();
                assert!(!runtime_dir.path().join("built").exists());
            }
            assert!(
                !runtime_dir.path().join("gate-expired").exists(),
                "natural fixture expiry is never cancellation evidence"
            );
            let calls = std::fs::read_to_string(runtime_dir.path().join("calls")).unwrap();
            assert_eq!(
                calls
                    .lines()
                    .filter(|line| line.starts_with("build "))
                    .count(),
                1,
                "{calls}"
            );
            assert_eq!(
                storage.load().unwrap()[0].lifecycle_generation,
                stopped.lifecycle_generation
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn preparation_read_only_stop_has_no_advisory_cancellation_effect() {
        use tower::ServiceExt;
        let _home = crate::session::test_support::isolate_app_dir();
        let (mut row, _) = launch_row();
        row.runtime = crate::session::View::Structured;
        row.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": "read-only-preparation"
            }))
            .unwrap(),
        );
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![row.clone()],
            vec!["localhost".into()],
            Vec::new(),
            Some("preparation-test-token".into()),
            |state| {
                state.auth_mode = "token";
                state.read_only = true;
            },
        );
        let storage = crate::session::Storage::open_unwatched("default").unwrap();
        let registration = state
            .runtime
            .launch_cancellations
            .register(&storage, &row, std::slice::from_ref(&row))
            .unwrap();
        let response = launch_router(state, Preparations::default())
            .oneshot(launch_request(
                Method::POST,
                &format!("/api/sessions/{}/stop", row.id),
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!registration.token().is_cancelled());
        assert_eq!(
            storage.load().unwrap()[0].lifecycle_generation,
            row.lifecycle_generation
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn preparation_staged_handoff_rejects_mode_and_same_profile_store_rebinding() {
        use crate::session::{Instance, LifecycleOperation, Storage};
        use std::os::unix::fs::symlink;
        for sandboxed in [false, true] {
            for change in [
                "mode",
                "root",
                "sessions-target",
                "cross-profile",
                "cross-profile-root",
                "cross-profile-sessions-target",
                "cross-profile-staged-root",
                "cross-profile-staged-sessions-target",
            ] {
                let _home = crate::session::test_support::isolate_app_dir();
                let root = crate::session::get_profile_dir_path("default").unwrap();
                if change.ends_with("sessions-target") {
                    std::fs::create_dir_all(&root).unwrap();
                    for target in ["sessions-a.json", "sessions-b.json"] {
                        std::fs::write(root.join(target), "[]").unwrap();
                    }
                    symlink("sessions-a.json", root.join("sessions.json")).unwrap();
                }
                let original = Storage::new_unwatched("default").unwrap();
                let (mut row, generation) = launch_row();
                row.sandbox_info = sandboxed.then(|| {
                    serde_json::from_value(serde_json::json!({
                        "enabled": true, "image": "test-image", "container_name": "handoff-mode"
                    }))
                    .unwrap()
                });
                let owner = PreparationOwner::default();
                owner.bind_launch("default", &row.id, generation, sandboxed, Some(&original));
                owner.begin_launch_handoff(&row);
                row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
                row.try_acquire_lifecycle_reservation(
                    LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    crate::time::Timestamp::now(),
                )
                .unwrap();
                let target = match change {
                    "mode" => {
                        row.sandbox_info = if sandboxed {
                            None
                        } else {
                            Some(serde_json::from_value(serde_json::json!({
                            "enabled": true, "image": "test-image", "container_name": "handoff-mode"
                        })).unwrap())
                        };
                        original.clone()
                    }
                    "root" | "cross-profile-root" => {
                        std::fs::rename(&root, root.with_file_name("retired-handoff-root"))
                            .unwrap();
                        Storage::new_unwatched("default").unwrap()
                    }
                    "sessions-target" | "cross-profile-sessions-target" => {
                        std::fs::remove_file(root.join("sessions.json")).unwrap();
                        symlink("sessions-b.json", root.join("sessions.json")).unwrap();
                        Storage::open_unwatched("default").unwrap()
                    }
                    "cross-profile"
                    | "cross-profile-staged-root"
                    | "cross-profile-staged-sessions-target" => original.clone(),
                    _ => unreachable!(),
                };
                let target = if change.starts_with("cross-profile") {
                    row.source_profile = "destination".into();
                    Storage::new_unwatched("destination").unwrap()
                } else {
                    target
                };
                owner.stage_launch_handoff(&row.source_profile, &row, Some(&target));
                let staged_replacement = change.starts_with("cross-profile-staged-");
                assert_eq!(
                    owner.is_live(),
                    change == "cross-profile" || staged_replacement,
                    "stage: {change}, sandboxed={sandboxed}"
                );
                if staged_replacement {
                    owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
                    assert!(
                        owner.is_live(),
                        "the staged destination must prove before source replacement"
                    );
                    let retired = root.with_file_name("retired-staged-handoff-root");
                    if change.ends_with("root") {
                        std::fs::rename(&root, &retired).unwrap();
                        let _replacement = Storage::new_unwatched("default").unwrap();
                    } else {
                        std::fs::remove_file(root.join("sessions.json")).unwrap();
                        symlink("sessions-b.json", root.join("sessions.json")).unwrap();
                    }
                    owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
                    assert!(!owner.is_live(), "staged successor proof must reject its replaced source: {change}, sandboxed={sandboxed}");
                    if change.ends_with("root") {
                        std::fs::rename(
                            &root,
                            root.with_file_name("replacement-staged-handoff-root"),
                        )
                        .unwrap();
                        std::fs::rename(&retired, &root).unwrap();
                    } else {
                        std::fs::remove_file(root.join("sessions.json")).unwrap();
                        symlink("sessions-a.json", root.join("sessions.json")).unwrap();
                    }
                    original.verify_bound_profile().unwrap();
                    owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
                    assert!(
                        !owner.is_live(),
                        "restoring the source cannot revive an observed replacement"
                    );
                }
                owner.bind_launch(
                    &row.source_profile,
                    &row.id,
                    row.lifecycle_generation,
                    row.is_sandboxed(),
                    Some(&target),
                );
                owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
                assert_eq!(
                    owner.is_live(),
                    change == "cross-profile",
                    "{change}, sandboxed={sandboxed}"
                );
            }
        }
    }

    #[test]
    fn preparation_launch_proof_rejects_missing_wrong_profile_operation_or_generation() {
        let (row, generation) = launch_row();
        for change in 0..5 {
            let owner = PreparationOwner::default();
            owner.bind_launch(
                &row.source_profile,
                &row.id,
                generation,
                row.is_sandboxed(),
                None,
            );
            owner.prove(std::slice::from_ref(&row), crate::time::Timestamp::now());
            assert!(owner.is_live());
            let mut changed = row.clone();
            match change {
                0 => changed.source_profile = "other".into(),
                1 => {
                    changed.lifecycle_reservation.as_mut().unwrap().op =
                        crate::session::LifecycleOperation::Stop
                }
                2 => changed.lifecycle_generation += 1,
                3 => changed.lifecycle_reservation = None,
                _ => changed.id = "another-session".into(),
            }
            owner.prove(&[changed], crate::time::Timestamp::now());
            assert!(!owner.is_live());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_superseded_worker_stays_alive_without_renewing() {
        let registry = Preparations::default();
        let key = key();
        let registration = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        let lease = registration.lease.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(observe(
            registration,
            Duration::from_millis(10),
            Default::default(),
            async {
                _ = entered.send(());
                finished.await.unwrap();
            },
        ));
        started.await.unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert!(lease.revision.load(Ordering::SeqCst) > 1);
        lease.owner.revoke();
        let revision = lease.revision.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_millis(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(lease.revision.load(Ordering::SeqCst), revision);
        assert!(registry.snapshot(&key).is_none());
        assert!(!worker.is_finished(), "the hook is still allowed to run");
        finish.send(()).unwrap();
        worker.await.unwrap();
        assert!(registry.snapshot(&key).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_queued_batch_items_keep_progress_after_active_owner_is_lost() {
        let registry = Preparations::default();
        let key = key();
        let registration = registry
            .register(key.clone(), "epoch", "/api/suggestions/start-batch")
            .unwrap();
        let (lost, loss) = tokio::sync::oneshot::channel();
        let (release_hook, hook_released) = tokio::sync::oneshot::channel();
        let (start_next, next_started) = tokio::sync::oneshot::channel();
        let (next_done, next_completed) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(observe(
            registration,
            Duration::from_millis(10),
            Default::default(),
            async move {
                let mut batch = batch(2);
                let stopped = batch.branch(async move {
                    current().unwrap().revoke();
                    _ = lost.send(());
                    hook_released.await.unwrap();
                });
                let queued = async move {
                    next_started.await.unwrap();
                    batch.branch(async {}).await;
                    _ = next_done.send(());
                };
                tokio::join!(stopped, queued);
            },
        ));
        loss.await.unwrap();
        let before = registry.snapshot(&key).unwrap().revision;
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert!(registry.snapshot(&key).unwrap().revision > before);
        start_next.send(()).unwrap();
        next_completed.await.unwrap();
        assert!(
            registry.snapshot(&key).is_none(),
            "only the stopped hook remains"
        );
        assert!(!worker.is_finished());
        release_hook.send(()).unwrap();
        worker.await.unwrap();
        assert!(registry.snapshot(&key).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_detached_worker_outlives_request_and_cleans_completion() {
        let registry = Preparations::default();
        let key = key();
        let registration = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        let work = Arc::new(crate::runtime_work::RuntimeWork::default());
        let (entered, started) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let request = tokio::spawn({
            let work = work.clone();
            async move {
                work.run(
                    "preparation.test",
                    observe(
                        registration,
                        Duration::from_millis(10),
                        Default::default(),
                        async {
                            _ = entered.send(());
                            finished.await.unwrap();
                        },
                    ),
                )
                .await
            }
        });
        started.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let before = registry.snapshot(&key).unwrap().revision;
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert!(registry.snapshot(&key).unwrap().revision > before);
        finish.send(()).unwrap();
        work.drain().await;
        assert!(registry.snapshot(&key).is_none());
    }

    #[tokio::test]
    async fn preparation_panic_and_cancellation_remove_progress() {
        let registry = Preparations::default();
        let key = key();
        let registration = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        let panic = tokio::spawn(observe(
            registration,
            Duration::from_millis(1),
            Default::default(),
            async {
                spawn_blocking(|| panic!("injected preparation panic"))
                    .await
                    .unwrap();
            },
        ));
        assert!(panic.await.unwrap_err().is_panic());
        assert!(registry.snapshot(&key).is_none());
        let registration = registry
            .register(key.clone(), "epoch", "/api/sessions")
            .unwrap();
        let (entered, started) = tokio::sync::oneshot::channel();
        let cancel = tokio::spawn(observe(
            registration,
            Duration::from_millis(1),
            Default::default(),
            async {
                _ = entered.send(());
                std::future::pending::<()>().await;
            },
        ));
        started.await.unwrap();
        cancel.abort();
        assert!(cancel.await.unwrap_err().is_cancelled());
        assert!(registry.snapshot(&key).is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn preparation_authenticated_routes_keep_work_and_reject_other_identities() {
        use base64::Engine;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("preparation-test-token".into()),
            |state| state.auth_mode = "token",
        );
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let finished = Arc::new(Mutex::new(Some(finished)));
        let app = axum::Router::new()
            .route("/api/preparations/{key}", axum::routing::get(get))
            .route(
                "/api/sessions",
                axum::routing::post({
                    let (entered, finished) = (entered.clone(), finished.clone());
                    move || {
                        let entered = entered.clone();
                        let finished = finished.lock().unwrap().take().unwrap();
                        async move {
                            spawn_blocking(move || {
                                assert!(current().is_some());
                                entered.add_permits(1);
                                // Sender drop also releases this thread if the test fails.
                                _ = finished.recv();
                                StatusCode::NO_CONTENT
                            })
                            .await
                            .unwrap()
                        }
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::runtime::mutation_scope,
            ))
            .layer(Extension(Preparations::default()))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::runtime::epoch_gate,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::access::cityhall_gate,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::auth::auth_middleware,
            ))
            .with_state(state.clone());
        let key = uuid::Uuid::new_v4().to_string();
        let lookup = format!("/api/preparations/{key}");
        let request = |method, path: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer preparation-test-token")
                .header(PREPARATION_KEY_HEADER, &key)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let original = tokio::spawn(
            app.clone()
                .oneshot(request(Method::POST, "/api/sessions?wait=1")),
        );
        tokio::time::timeout(Duration::from_secs(2), entered.acquire())
            .await
            .expect("the authenticated preparation must reach its worker")
            .unwrap()
            .forget();
        original.abort();
        assert!(original.await.unwrap_err().is_cancelled());
        let response = app
            .clone()
            .oneshot(request(Method::GET, &lookup))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let progress: PreparationProgress = serde_json::from_slice(&body).unwrap();
        assert_eq!(progress.operation, "/api/sessions");
        assert_eq!(progress.epoch, state.runtime.epoch());
        assert_eq!(
            app.clone()
                .oneshot(request(Method::POST, "/api/sessions"))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let mut other_browser = request(Method::GET, &lookup);
        other_browser.headers_mut().insert(
            "x-aoe-device-binding",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode([9; 32])
                .parse()
                .unwrap(),
        );
        assert_eq!(
            app.clone().oneshot(other_browser).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let mut unauthenticated = request(Method::GET, &lookup);
        unauthenticated.headers_mut().remove("authorization");
        assert_eq!(
            app.clone().oneshot(unauthenticated).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let mut stale_epoch = request(Method::GET, &lookup);
        stale_epoch.headers_mut().insert(
            crate::daemon::RUNTIME_EPOCH_HEADER,
            "old-daemon".parse().unwrap(),
        );
        assert_ne!(
            app.clone().oneshot(stale_epoch).await.unwrap().status(),
            StatusCode::OK
        );
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), state.runtime.work.drain())
            .await
            .expect("the original worker must complete after its gate opens");
        assert_eq!(
            app.oneshot(request(Method::GET, &lookup))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_blocking_generation_loss_stops_only_its_batch_branch() {
        let root = PreparationOwner::default();
        ASYNC_OWNER
            .scope(root.clone(), async {
                let (started, wait) = tokio::sync::oneshot::channel();
                let (finish, done) = tokio::sync::oneshot::channel();
                let mut batch = batch(2);
                let stopped = batch.branch(async {
                    spawn_blocking(|| current().unwrap().revoke())
                        .await
                        .unwrap();
                    _ = started.send(());
                    done.await.unwrap();
                });
                let running = batch.branch(async {
                    wait.await.unwrap();
                    assert!(root.is_live(), "another owned item still runs");
                    finish.send(()).unwrap();
                });
                tokio::join!(stopped, running);
            })
            .await;
        assert!(
            !root.is_live(),
            "completed/revoked items cannot renew a batch"
        );
    }
}
