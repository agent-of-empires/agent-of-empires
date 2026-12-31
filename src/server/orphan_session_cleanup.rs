use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Extension, State},
    http::HeaderMap,
    response::Response,
    Json,
};
use uuid::Uuid;

use super::{
    api::{api_error_with_code_header, cityhall_block, read_only_response},
    auth::{AuthenticatedBrowserSession, AuthenticatedTokenHash},
    principal::Principal,
    session_store::NativeSessionStore,
    AppState,
};
use crate::{
    daemon::{
        ApiErrorCode, KeptOrphanSession, OrphanSessionApplyBody, OrphanSessionCandidate,
        OrphanSessionKeepReason as Keep, OrphanSessionOutcome, OrphanSessionPlan,
        OrphanSessionPlanBody, RuntimeHealth, UncheckedOrphanSession, RUNTIME_EPOCH_HEADER,
    },
    session::{orphans::checked_orphaned_session, Instance, SessionStore, Storage},
    time::Timestamp,
};

const PLAN_TTL: Duration = Duration::from_secs(300);
const MAX_PLANS: usize = 32;
const MAX_PLANS_PER_CALLER: usize = 4;
const MAX_CANDIDATES: usize = 512;

pub(in crate::server) type Caller = (Principal, Option<String>, Option<[u8; 32]>);

pub(in crate::server) struct Plans<T>(Mutex<HashMap<Uuid, Entry<T>>>);

struct Entry<T> {
    caller: Caller,
    expires: Instant,
    data: T,
}

pub(in crate::server) struct Plan {
    pub profile: String,
    pub identity: (u64, u64),
    pub rows: BTreeMap<String, RowIdentity>,
}

impl Plan {
    pub(in crate::server) fn preview(
        storage: &Storage,
        offset: usize,
        limit: usize,
    ) -> anyhow::Result<(Self, Candidates)> {
        let identity = storage.bound_profile_identity()?;
        let mut candidates = select_candidates(&storage.load_instances_complete()?, offset, limit)?;
        storage.verify_bound_profile()?;
        let plan = Self {
            profile: storage.profile().to_owned(),
            identity,
            rows: std::mem::take(&mut candidates.rows),
        };
        Ok((plan, candidates))
    }

    pub(in crate::server) async fn lock_rows(
        &mut self,
        state: &AppState,
    ) -> (
        Vec<tokio::sync::OwnedMutexGuard<()>>,
        Vec<KeptOrphanSession>,
    ) {
        let mut kept = Vec::new();
        let mut guards = Vec::new();
        for id in self.rows.keys() {
            match state.instance_lock(id).await.try_lock_owned() {
                Ok(guard) => guards.push(guard),
                Err(_) => kept.push(KeptOrphanSession {
                    id: id.clone(),
                    reason: Keep::Busy,
                }),
            }
        }
        for row in &kept {
            self.rows.remove(&row.id);
        }
        (guards, kept)
    }
}

impl<T> Default for Plans<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Plans<T> {
    pub(in crate::server) fn insert(&self, caller: Caller, data: T) -> Option<String> {
        self.insert_entry(Entry {
            caller,
            expires: Instant::now() + PLAN_TTL,
            data,
        })
    }

    fn insert_entry(&self, plan: Entry<T>) -> Option<String> {
        let mut plans = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plans.retain(|_, entry| entry.expires > Instant::now());
        let mut own_count = 0;
        let oldest = plans
            .iter()
            .filter(|(_, entry)| entry.caller == plan.caller)
            .inspect(|_| own_count += 1)
            .min_by_key(|(_, entry)| entry.expires);
        if own_count >= MAX_PLANS_PER_CALLER || plans.len() >= MAX_PLANS {
            let oldest = *oldest?.0;
            plans.remove(&oldest);
        }
        let id = Uuid::new_v4();
        plans.insert(id, plan);
        Some(id.to_string())
    }

    pub(in crate::server) fn take(&self, id: &str, caller: &Caller) -> Option<T> {
        let id = Uuid::parse_str(id).ok()?;
        let mut plans = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plans.retain(|_, entry| entry.expires > Instant::now());
        if plans.get(&id)?.caller != *caller {
            return None;
        }
        plans.remove(&id).map(|entry| entry.data)
    }
}

#[derive(PartialEq, Eq)]
pub(in crate::server) struct RowIdentity {
    created_at: Timestamp,
    generation: u64,
    title: String,
    project_path: String,
    missing_path: String,
    worktree: bool,
}

impl RowIdentity {
    pub(in crate::server) fn of(row: &Instance) -> Option<Self> {
        let worktree = row.worktree_info.is_some();
        let missing_path = if worktree {
            &row.project_path
        } else {
            &row.workspace_info.as_ref()?.workspace_dir
        };
        Some(Self {
            created_at: row.created_at,
            generation: row.lifecycle_generation,
            title: row.title.clone(),
            project_path: row.project_path.clone(),
            missing_path: missing_path.clone(),
            worktree,
        })
    }
}

#[derive(Default)]
pub(in crate::server) struct Candidates {
    rows: BTreeMap<String, RowIdentity>,
    pub display: Vec<OrphanSessionCandidate>,
    total: usize,
    pub unchecked: Vec<UncheckedOrphanSession>,
    pub more_unchecked: usize,
}

fn select_candidates(
    inventory: &[Instance],
    offset: usize,
    limit: usize,
) -> anyhow::Result<Candidates> {
    let mut candidates = Candidates::default();
    let mut seen = HashSet::with_capacity(inventory.len());
    let now = Timestamp::now();
    for row in inventory {
        anyhow::ensure!(seen.insert(row.id.as_str()), "duplicate Session ID");
        match checked_orphaned_session(row, now) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                if candidates.unchecked.len() < MAX_CANDIDATES {
                    use std::io::ErrorKind;
                    let reason = match error.kind() {
                        ErrorKind::InvalidData => "Checkout path is not absolute",
                        ErrorKind::PermissionDenied => "Permission denied",
                        ErrorKind::NotADirectory => "A parent path is not a directory",
                        _ => "Checkout metadata is unavailable",
                    };
                    candidates.unchecked.push(UncheckedOrphanSession {
                        id: row.id.clone(),
                        title: row.title.clone(),
                        reason: Some(reason.into()),
                    });
                } else {
                    candidates.more_unchecked += 1;
                }
                continue;
            }
        }
        candidates.total += 1;
        if candidates.total <= offset || candidates.rows.len() == limit {
            continue;
        }
        let binding = RowIdentity::of(row).expect("orphaned rows have a checkout");
        candidates.display.push(OrphanSessionCandidate {
            id: row.id.clone(),
            title: row.title.clone(),
            missing_path: binding.missing_path.clone(),
        });
        candidates.rows.insert(row.id.clone(), binding);
    }
    Ok(candidates)
}

pub(in crate::server) fn caller(
    headers: &HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
) -> Option<Caller> {
    let principal = principal?.0;
    let login = login.map(|Extension(AuthenticatedBrowserSession(id))| id);
    let token = token.map(|Extension(AuthenticatedTokenHash(hash))| hash);
    (headers.contains_key(RUNTIME_EPOCH_HEADER)
        && match principal {
            Principal::LocalPeer { .. } => true,
            Principal::Device => login.is_some(),
            Principal::TokenHolder => token.is_some_and(|hash| hash != [0; 32]),
        })
    .then_some((principal, login, token))
}

fn refuse(code: ApiErrorCode, message: &'static str) -> Response {
    api_error_with_code_header(code, message)
}

pub(in crate::server) fn denied(headers: &HeaderMap) -> Response {
    if headers.contains_key(RUNTIME_EPOCH_HEADER) {
        refuse(
            ApiErrorCode::AccessPolicyDenied,
            "An authenticated owner is required",
        )
    } else {
        refuse(
            ApiErrorCode::RuntimeEpochMismatch,
            "A Daemon epoch is required",
        )
    }
}

fn stale_plan() -> Response {
    refuse(
        ApiErrorCode::StaleTarget,
        "Cleanup plan is no longer applicable; preview again",
    )
}

fn inventory_unavailable() -> Response {
    refuse(
        ApiErrorCode::CleanupInventoryUnavailable,
        "The Session inventory could not be checked",
    )
}

fn outcome_unconfirmed() -> Response {
    refuse(
        ApiErrorCode::OutcomeUnconfirmed,
        "Check the Session inventory before trying cleanup again",
    )
}

pub(super) async fn plan_orphan_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
    Json(body): Json<OrphanSessionPlanBody>,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let Some(caller) = caller(&headers, principal, login, token) else {
        return denied(&headers);
    };
    if state.read_only && body.prepare_apply {
        return read_only_response();
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    if *state.canonical_health.read().await != RuntimeHealth::Healthy {
        return inventory_unavailable();
    }
    let profile = {
        let metadata = state.canonical_metadata.read().await;
        let profile = body
            .profile
            .unwrap_or_else(|| metadata.default_profile.clone());
        if !metadata.profiles.iter().any(|entry| entry.name == profile) {
            return refuse(ApiErrorCode::ProfileNotFound, "Profile not found");
        }
        profile
    };
    let worker_profile = profile.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let _namespace = namespace;
        let storage = Storage::open_unwatched(&worker_profile)?;
        Plan::preview(&storage, body.offset, MAX_CANDIDATES)
    })
    .await;
    let Ok(Ok((
        plan,
        Candidates {
            display: sessions,
            total: total_candidates,
            unchecked,
            more_unchecked,
            ..
        },
    ))) = result
    else {
        return inventory_unavailable();
    };
    let Ok(snapshot) = state.runtime.publish(&state).await else {
        return inventory_unavailable();
    };
    let plan_id = if body.prepare_apply && !plan.rows.is_empty() {
        let Some(id) = state.runtime.orphan_session_plans.insert(caller, plan) else {
            return refuse(
                ApiErrorCode::CleanupPlanCapacity,
                "Cleanup plan capacity reached; try a fresh preview shortly",
            );
        };
        Some(id)
    } else {
        None
    };
    super::runtime::mutation_response(
        &snapshot.value.cursor,
        Json(OrphanSessionPlan {
            profile,
            sessions,
            plan_id,
            total_candidates,
            unchecked,
            more_unchecked,
        }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("no confirmed Session remains eligible")]
struct NoChange;

#[derive(Debug, thiserror::Error)]
#[error("the bound profile changed")]
pub(in crate::server) struct ProfileChanged;

pub(super) async fn apply_orphan_session_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
    body: Result<Json<OrphanSessionApplyBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return read_only_response();
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return axum::response::IntoResponse::into_response(error),
    };
    let Some(caller) = caller(&headers, principal, login, token) else {
        return denied(&headers);
    };
    let Some(mut plan) = state
        .runtime
        .orphan_session_plans
        .take(&body.plan_id, &caller)
    else {
        return stale_plan();
    };
    if body.discard {
        let Ok(snapshot) = state.runtime.publish(&state).await else {
            return inventory_unavailable();
        };
        return super::runtime::mutation_response(
            &snapshot.value.cursor,
            Json(OrphanSessionOutcome {
                removed: Vec::new(),
                kept: Vec::new(),
            }),
        );
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    if *state.canonical_health.read().await != RuntimeHealth::Healthy {
        return inventory_unavailable();
    }
    if !state
        .canonical_metadata
        .read()
        .await
        .profiles
        .iter()
        .any(|entry| entry.name == plan.profile)
    {
        return stale_plan();
    }
    let (guards, busy) = plan.lock_rows(&state).await;
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guards = (namespace, guards);
        apply(&worker, plan, busy)
    })
    .await;
    let outcome = match result {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) if error.is::<ProfileChanged>() => return stale_plan(),
        Ok(Err(error)) if error.is::<crate::session::NativeStoreUnavailable>() => {
            return inventory_unavailable();
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "orphan Session cleanup outcome unavailable");
            return outcome_unconfirmed();
        }
        Err(_) => return outcome_unconfirmed(),
    };
    let Ok(snapshot) = state.runtime.publish(&state).await else {
        return outcome_unconfirmed();
    };
    super::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
}

fn retained_resources(
    state: &AppState,
    panes: &crate::tmux::LiveSessionSnapshot,
    row: &Instance,
) -> Option<Keep> {
    if row.sandbox_info.is_some() || row.sandbox_pin.is_some() {
        return Some(Keep::SandboxUnretired);
    }
    if !state
        .acp_supervisor
        .capture_retirement(&row.id)
        .is_ok_and(|target| target.is_unowned())
    {
        return Some(Keep::WorkerUnretired);
    }
    if row.terminal_scopes.as_ref().is_none_or(|scopes| {
        scopes.iter().any(|scope| {
            !matches!(
                scope,
                crate::process::worker_registry::ScopeOwnership::Unscoped
            )
        })
    }) {
        return Some(Keep::TerminalUnretired);
    }
    if row.agent_session_id.is_some()
        || row.agent_session_binding.is_some()
        || !row.prior_tool_session_ids.is_empty()
        || row.resume_binding.is_some()
        || matches!(
            row.resume_intent,
            crate::session::ResumeIntent::Use(_) | crate::session::ResumeIntent::Fork { .. }
        )
        || !state
            .acp_event_store
            .highest_seq_checked(&row.id)
            .is_ok_and(|seq| seq == 0)
    {
        return Some(Keep::HistoryRetained);
    }
    if !panes.session_resources_absent(&row.id) {
        return Some(Keep::TerminalUnretired);
    }
    None
}

pub(in crate::server) fn apply(
    state: &Arc<AppState>,
    plan: Plan,
    kept: Vec<KeptOrphanSession>,
) -> anyhow::Result<OrphanSessionOutcome> {
    apply_with_terminal_snapshot(state, plan, kept, crate::tmux::LiveSessionSnapshot::new)
}

pub(in crate::server) fn apply_with_terminal_snapshot(
    state: &Arc<AppState>,
    mut plan: Plan,
    kept: Vec<KeptOrphanSession>,
    snapshot: impl FnOnce() -> crate::tmux::LiveSessionSnapshot,
) -> anyhow::Result<OrphanSessionOutcome> {
    let store = NativeSessionStore::open(state.clone(), &plan.profile, None)
        .map_err(|error| error.context(crate::session::NativeStoreUnavailable))?;
    let storage = store.storage();
    let identity = plan.identity;
    let check_profile = || -> anyhow::Result<()> {
        storage
            .verify_bound_profile()
            .map_err(|error| error.context(ProfileChanged))?;
        anyhow::ensure!(
            storage.bound_profile_identity()? == identity,
            ProfileChanged
        );
        Ok(())
    };
    check_profile()?;
    let mut held = Vec::new();
    let mut outcome = OrphanSessionOutcome {
        removed: Vec::new(),
        kept,
    };
    let mut lock_result = Ok(());
    plan.rows.retain(
        |id, _| match storage.try_acquire_instance_lifecycle_lock(id) {
            Ok(Some(lock)) => {
                held.push(lock);
                true
            }
            Ok(None) => {
                outcome.kept.push(KeptOrphanSession {
                    id: id.clone(),
                    reason: Keep::Busy,
                });
                false
            }
            Err(error) => {
                lock_result = Err(error);
                false
            }
        },
    );
    lock_result.map_err(|error| error.context(crate::session::NativeStoreUnavailable))?;
    if plan.rows.is_empty() {
        return Ok(outcome);
    }
    let _spawn_fences: Vec<_> = plan
        .rows
        .keys()
        .map(|id| state.acp_supervisor.fence_spawn_admission(id))
        .collect();
    let panes = snapshot();
    let mut retained = HashMap::new();
    let result = store.commit(&mut |rows, _| {
        check_profile()?;
        let now = Timestamp::now();
        let mut seen = HashSet::new();
        for row in rows.iter() {
            let Some(expected) = plan.rows.get(&row.id) else {
                continue;
            };
            anyhow::ensure!(
                seen.insert(row.id.as_str()),
                crate::session::NativeStoreUnavailable
            );
            if RowIdentity::of(row).as_ref() == Some(expected)
                && checked_orphaned_session(row, now).map_err(|error| {
                    anyhow::Error::from(error).context(crate::session::NativeStoreUnavailable)
                })?
            {
                if let Some(reason) = retained_resources(state, &panes, row) {
                    retained.insert(row.id.clone(), reason);
                } else {
                    outcome.removed.push(row.id.clone());
                }
            }
        }
        if outcome.removed.is_empty() {
            return Err(NoChange.into());
        }
        outcome.removed.sort_unstable();
        rows.retain(|row| outcome.removed.binary_search(&row.id).is_err());
        Ok(())
    });
    if let Err(error) = result {
        if !error.is::<NoChange>() {
            return Err(error);
        }
    }
    for id in plan.rows.into_keys() {
        if outcome.removed.binary_search(&id).is_err() {
            outcome.kept.push(KeptOrphanSession {
                reason: retained.remove(&id).unwrap_or(Keep::Changed),
                id,
            });
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orphan(name: &str, path: &std::path::Path) -> Instance {
        let mut row = Instance::new(name, path.to_str().unwrap());
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: name.into(),
            main_repo_path: path.parent().unwrap().to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        row
    }

    #[test]
    fn preview_refuses_duplicate_id_after_the_batch_limit() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let mut rows: Vec<_> = (0..MAX_CANDIDATES)
            .map(|i| orphan(&format!("row-{i}"), &missing))
            .collect();
        rows.push(rows[0].clone());
        assert!(select_candidates(&rows, 0, MAX_CANDIDATES).is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn apply_retains_an_orphan_with_a_worker_lease() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let mut row = orphan("working", &root.path().join("missing"));
        row.runtime = crate::session::View::Structured;
        let id = row.id.clone();
        let state =
            super::super::test_support::build_native_test_app_state(vec![row.clone()]).await;
        state.acp_supervisor.test_insert_worker(&id).await;
        let outcome = tokio::task::spawn_blocking(move || {
            let storage = Storage::open_unwatched("default").unwrap();
            let outcome = apply(
                &state,
                Plan {
                    profile: "default".into(),
                    identity: storage.bound_profile_identity().unwrap(),
                    rows: BTreeMap::from([(id.clone(), RowIdentity::of(&row).unwrap())]),
                },
                Vec::new(),
            )
            .unwrap();
            assert!(storage
                .load_instances_complete()
                .unwrap()
                .iter()
                .any(|row| row.id == id));
            outcome
        })
        .await
        .unwrap();
        assert!(outcome.removed.is_empty());
        assert!(matches!(
            outcome.kept.as_slice(),
            [KeptOrphanSession {
                reason: Keep::WorkerUnretired,
                ..
            }]
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_resources_and_history_keep_the_session_record() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let mut row = orphan("current title", &root.path().join("missing"));
        row.runtime = crate::session::View::Terminal;
        let state =
            super::super::test_support::build_native_test_app_state(vec![row.clone()]).await;
        let empty = crate::tmux::LiveSessionSnapshot::from_parts(Some(Vec::new()), None);
        for name in [
            crate::tmux::Session::generate_name(&row.id, "old title"),
            crate::tmux::TerminalSession::generate_name_indexed(&row.id, "old title", 2),
            crate::tmux::ContainerTerminalSession::generate_name_indexed(&row.id, "old title", 1),
        ] {
            let live = crate::tmux::LiveSessionSnapshot::from_parts(Some(vec![name]), None);
            assert!(matches!(
                retained_resources(&state, &live, &row),
                Some(Keep::TerminalUnretired)
            ));
        }
        row.terminal_scopes = None;
        assert!(matches!(
            retained_resources(&state, &empty, &row),
            Some(Keep::TerminalUnretired)
        ));
        row.terminal_scopes = Some(vec![
            crate::process::worker_registry::ScopeOwnership::Unresolved,
        ]);
        assert!(matches!(
            retained_resources(&state, &empty, &row),
            Some(Keep::TerminalUnretired)
        ));
        row.terminal_scopes = Some(vec![
            crate::process::worker_registry::ScopeOwnership::Unscoped,
        ]);
        assert!(retained_resources(&state, &empty, &row).is_none());
        let mut sandboxed = row.clone();
        let sandbox: crate::session::SandboxInfo = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "image": "test-image",
            "container_name": "orphan-sandbox",
            "container_id": "recorded-container",
        }))
        .unwrap();
        sandboxed.sandbox_info = Some(sandbox);
        assert!(matches!(
            retained_resources(&state, &empty, &sandboxed),
            Some(Keep::SandboxUnretired)
        ));
        sandboxed.sandbox_info.as_mut().unwrap().container_id = None;
        assert!(matches!(
            retained_resources(&state, &empty, &sandboxed),
            Some(Keep::SandboxUnretired)
        ));
        let mut current = row.clone();
        current.tool = "claude".into();
        current.agent_session_id = Some("native-conversation".into());
        let mut parked = current.clone();
        parked.swap_tool("pi");
        assert!(parked.agent_session_id.is_none());
        let mut bound = row.clone();
        bound.resume_binding = Some(crate::session::ConversationBinding::unknown("native"));
        let mut pinned = row.clone();
        pinned.resume_intent = crate::session::ResumeIntent::Use("native".into());
        let mut forked = row.clone();
        forked.resume_intent = crate::session::ResumeIntent::Fork {
            from: "parent".into(),
        };
        for candidate in [current, parked, bound, pinned, forked] {
            assert!(matches!(
                retained_resources(&state, &empty, &candidate),
                Some(Keep::HistoryRetained)
            ));
        }
        state
            .acp_event_store
            .record(
                &row.id,
                1,
                &crate::acp::Event::SessionCleared,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(matches!(
            retained_resources(&state, &empty, &row),
            Some(Keep::HistoryRetained)
        ));
        assert_eq!(
            state.acp_event_store.highest_seq_checked(&row.id).unwrap(),
            1
        );
    }

    #[test]
    fn full_plan_cache_reclaims_callers_abandoned_preview_before_other_profiles() {
        let plans = Plans::default();
        let caller = |uid| (Principal::LocalPeer { uid }, None, None);
        let now = Instant::now();
        let plan = |uid, profile: &str, offset| Entry {
            caller: caller(uid),
            expires: now + PLAN_TTL + Duration::from_secs(offset),
            data: profile.to_owned(),
        };

        let preserved = plans.insert_entry(plan(2, "other", 0)).unwrap();
        let oldest = plans.insert_entry(plan(1, "default", 1)).unwrap();
        for offset in 2..=MAX_PLANS_PER_CALLER as u64 {
            plans.insert_entry(plan(1, "default", offset)).unwrap();
        }

        let fresh = plans.insert_entry(plan(1, "default", 100)).unwrap();
        assert!(plans.take(&oldest, &caller(1)).is_none());
        assert_eq!(plans.take(&preserved, &caller(2)).unwrap(), "other");
        assert!(plans.take(&fresh, &caller(2)).is_none());
        assert_eq!(plans.take(&fresh, &caller(1)).unwrap(), "default");
    }

    #[test]
    fn full_plan_cache_refuses_new_caller_without_invalidating_live_plans() {
        let plans = Plans::default();
        let caller = |uid| (Principal::LocalPeer { uid }, None, None);
        let issued: Vec<_> = (0..MAX_PLANS as u32)
            .map(|uid| (uid, plans.insert(caller(uid), ()).unwrap()))
            .collect();

        assert!(plans.insert(caller(MAX_PLANS as u32), ()).is_none());
        for (uid, id) in issued {
            assert!(plans.take(&id, &caller(uid)).is_some());
        }
    }
}
