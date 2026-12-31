//! Read-only runtime read endpoint: `GET /api/runtime/read/ws`.
//!
//! One connection carries a Hello and a Snapshot, then the server closes. Reads
//! never mutate session, profile, group or project state.
//!
//! Authentication is the router's existing credential gate, so a caller without
//! a valid credential never reaches the upgrade. The same route serves the TCP
//! listener and the daemon's Unix socket.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
#[cfg(test)]
use std::time::Duration;
#[cfg(test)]
use tokio::net::UnixStream;

use crate::time::Timestamp;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
#[cfg(test)]
use futures_util::SinkExt;
use futures_util::StreamExt;

#[cfg(test)]
use tokio_tungstenite::tungstenite;

use super::login::SocketStop;
use super::principal::{authorize, Capability, Principal};
use super::AppState;
use crate::session::projection::SessionProjection;
use crate::session::{GroupTree, Instance, SessionBucket, Status, Storage};
use aoe_daemon_client::runtime_read::{
    invalid_session_profiles, valid_session_project_path, valid_stored_project_path,
    validate_groups, validate_projects, AggregateHealth, ApplicationFrame, ComponentHealth, Cursor,
    GroupRead, HealthCode, HelloData, Owner, ProfileHealth, ProfileHello, ProfileRead, ProjectRead,
    ProjectScope, SessionRead, SnapshotData, SnapshotHealth, StatusFreshness, WireState,
    WireStatus, WorkspaceRepo, WorktreeRead, CONNECTION_BUDGET, MESSAGE_LIMIT, PROTOCOL_VERSION,
};

/// The trusted namespace this build publishes for itself.
pub(crate) const NAMESPACE: &str = if cfg!(debug_assertions) {
    "debug:agent-of-empires-dev"
} else {
    "release:agent-of-empires"
};

/// Bound snapshot production and frame writes, not idle close handshakes.
pub(crate) const RUNTIME_READ_CONCURRENCY: usize = 8;

pub async fn runtime_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    stop: SocketStop,
) -> Response {
    // CityHall lockdown must not be bypassable by opening this route directly,
    // except by the local owner.
    if !authorize(principal.as_deref(), Capability::RuntimeReadInCityHall) {
        if let Some(response) = super::api::cityhall_block(&state) {
            return response;
        }
    }
    // Bound the connection, including a peer that stops reading or closing.
    ws.max_message_size(MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| async move {
            let read = tokio::time::timeout(CONNECTION_BUDGET, serve_runtime_read(socket, state));
            if let Some(Err(_)) = stop.run(read).await {
                tracing::warn!(target: "runtime.ws", "runtime read exceeded its budget");
            }
        })
        .into_response()
}

async fn serve_runtime_read(socket: WebSocket, state: Arc<AppState>) {
    run_read(ReadSocket::Web(socket), state, Owner::remote(), true).await;
}

/// Frame transports for `run_read`; the Unix one exists only to drive it in tests.
enum ReadSocket {
    Web(WebSocket),
    #[cfg(test)]
    Unix(tokio_tungstenite::WebSocketStream<UnixStream>),
}

impl ReadSocket {
    async fn send_text(&mut self, text: String) -> Result<(), ()> {
        match self {
            ReadSocket::Web(socket) => socket
                .send(Message::Text(text.into()))
                .await
                .map_err(|_| ()),
            #[cfg(test)]
            ReadSocket::Unix(socket) => socket
                .send(tungstenite::Message::Text(text.into()))
                .await
                .map_err(|_| ()),
        }
    }

    async fn wait_for_peer_close(&mut self) {
        match self {
            ReadSocket::Web(socket) => {
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            }
            #[cfg(test)]
            ReadSocket::Unix(socket) => {
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(message, tungstenite::Message::Close(_)) {
                        break;
                    }
                }
            }
        }
    }
    async fn close(&mut self) {
        match self {
            ReadSocket::Web(socket) => {
                let _ = socket.send(Message::Close(None)).await;
            }
            #[cfg(test)]
            ReadSocket::Unix(socket) => {
                let _ = socket.send(tungstenite::Message::Close(None)).await;
                let _ = socket.close(None).await;
            }
        }
    }
}

async fn run_read(
    mut socket: ReadSocket,
    state: Arc<AppState>,
    owner: Owner,
    close_after_frames: bool,
) {
    let Ok(admitted) = state.runtime_read_semaphore.clone().acquire_owned().await else {
        return;
    };
    let runtime = &RUNTIME;
    let recovery = match state
        .session_service
        .recovery_snapshots(!state.read_only && !state.cityhall_mode)
        .await
    {
        Ok(recovery) => recovery,
        Err(error) => {
            tracing::warn!(target: "runtime.ws", %error, "recovery observation unavailable");
            socket.close().await;
            return;
        }
    };
    let (sessions, cache, observed_at) = {
        let instances = state.instances.read().await;
        let cache = state
            .runtime_read_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows = Vec::with_capacity(instances.len() + cache.alias_only_instances.len());
        rows.extend(
            instances
                .iter()
                .chain(cache.alias_only_instances.iter())
                .map(|inst| {
                    let mut row = session_read(inst);
                    if let Some(snapshot) = recovery
                        .get(&inst.id)
                        .filter(|snapshot| snapshot.matches(inst))
                    {
                        row.recovery = snapshot.recovery.clone();
                        if let Some(recovery) = &row.recovery {
                            row.last_error = Some(recovery.diagnostic.clone());
                            row.last_error_evidence = recovery.evidence;
                        }
                    }
                    row
                }),
        );
        let metadata = super::reload::RuntimeReadCache {
            inventory: cache.inventory.clone(),
            alias_only_instances: Vec::new(),
            health: cache.health.clone(),
        };
        (
            rows,
            metadata,
            runtime.pinned_now.unwrap_or_else(Timestamp::now),
        )
    };
    // A cancelled blocking sample retains admission until its worker exits.
    let sampled = tokio::task::spawn_blocking(move || {
        let _flight = runtime
            .flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sample = build_snapshot(runtime, sessions, owner, observed_at, &cache);
        (sample, admitted)
    })
    .await;

    let (snapshot, admitted) = match sampled {
        Ok(sample) => sample,
        Err(error) => {
            tracing::error!(target: "runtime.ws", %error, "runtime sample task failed");
            socket.close().await;
            return;
        }
    };
    for frame in snapshot.encode() {
        match frame {
            Ok(encoded) => {
                // Refuse whole frames rather than truncate a listing.
                if encoded.len() > MESSAGE_LIMIT {
                    tracing::warn!(
                        target: "runtime.ws",
                        bytes = encoded.len(),
                        "runtime frame is over the client's message ceiling; closing without sending"
                    );
                    socket.close().await;
                    return;
                }
                if socket.send_text(encoded).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                tracing::error!(target: "runtime.ws", %error, "runtime frame encode failed");
                socket.close().await;
                return;
            }
        }
    }
    drop(admitted);
    if close_after_frames {
        socket.close().await;
    } else {
        socket.wait_for_peer_close().await;
    }
}

// Recorded wire fixtures.

/// Wire frames and identities for the fixture recorder.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub struct RecordedExchange {
    /// The Hello frame, as the producer's own serialiser wrote it.
    pub hello: Vec<u8>,
    /// The Snapshot frame, likewise.
    pub snapshot: Vec<u8>,
}

/// Recorded local transport declares the peer UID; remote transport does not.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub enum RecordedOwner {
    Local { uid: u32 },
    Remote,
}

/// Pin minted identities and observation time for deterministic recorded bytes.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub struct RecordingPins {
    pub runtime_epoch: String,
    pub prebind_instance_id: String,
    pub runtime_instance_id: String,
    /// The instant the observed freshness is stamped with.
    pub observed_at: Timestamp,
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn record_exchange(
    instances: &[Instance],
    owner: RecordedOwner,
    pins: &RecordingPins,
) -> RecordedExchange {
    let owner = match owner {
        RecordedOwner::Local { uid } => Owner::local(uid),
        RecordedOwner::Remote => Owner::remote(),
    };
    let runtime = RuntimeState {
        identity: RuntimeIdentity {
            runtime_epoch: pins.runtime_epoch.clone(),
            prebind_instance_id: pins.prebind_instance_id.clone(),
            runtime_instance_id: pins.runtime_instance_id.clone(),
        },
        sampler: Mutex::new(Sampler::default()),
        flight: Mutex::new(()),
        pinned_now: Some(pins.observed_at),
    };
    let sampled = build_snapshot(
        &runtime,
        instances.iter().map(session_read).collect(),
        owner,
        pins.observed_at,
        &crate::server::reload::RuntimeReadCache::accepted_inventory(),
    );
    let encode = |frame: Result<String, serde_json::Error>| {
        frame.expect("a recorded frame encodes").into_bytes()
    };
    let [hello, snapshot] = sampled.encode();
    RecordedExchange {
        hello: encode(hello),
        snapshot: encode(snapshot),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RuntimeIdentity {
    pub(crate) runtime_epoch: String,
    pub(crate) prebind_instance_id: String,
    pub(crate) runtime_instance_id: String,
}

/// Published revisions count successful samples; overflow latches unavailable freshness.
#[derive(Default)]
struct Sampler {
    successes: u64,
    latched: bool,
}

struct RuntimeState {
    identity: RuntimeIdentity,
    sampler: Mutex<Sampler>,
    /// The blocking worker owns sample exclusion, even if its caller is cancelled.
    flight: Mutex<()>,
    /// Recordings may pin time; production uses the wall clock.
    pinned_now: Option<Timestamp>,
}

impl RuntimeState {
    fn new() -> Self {
        let new_uuid = || uuid::Uuid::new_v4().to_string();
        Self {
            identity: RuntimeIdentity {
                runtime_epoch: new_uuid(),
                prebind_instance_id: new_uuid(),
                runtime_instance_id: new_uuid(),
            },
            sampler: Mutex::new(Sampler::default()),
            flight: Mutex::new(()),
            pinned_now: None,
        }
    }
}

/// One runtime per daemon process: the epoch and both instance identities are
/// minted once and reused by every Hello this process emits.
static RUNTIME: LazyLock<RuntimeState> = LazyLock::new(RuntimeState::new);

/// Keep the latched cursor nonzero so unavailable freshness is not a malformed snapshot.
const LATCHED_CURSOR: u64 = u64::MAX;

fn publish_freshness(runtime: &RuntimeState, observed_at: Timestamp) -> (StatusFreshness, u64) {
    let mut sampler = runtime
        .sampler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if sampler.latched {
        return (unavailable(), LATCHED_CURSOR);
    }
    let Some(next) = sampler.successes.checked_add(1) else {
        sampler.latched = true;
        return (unavailable(), LATCHED_CURSOR);
    };
    let Some(cursor) = next.checked_add(1) else {
        sampler.latched = true;
        return (unavailable(), LATCHED_CURSOR);
    };
    sampler.successes = next;
    (
        StatusFreshness::Observed {
            revision: next,
            observed_at: wire_timestamp(observed_at),
        },
        cursor,
    )
}

fn unavailable() -> StatusFreshness {
    StatusFreshness::Unavailable {
        revision: None,
        observed_at: None,
    }
}

struct Sampled {
    hello: HelloData,
    data: SnapshotData,
}

impl Sampled {
    fn encode(self) -> [Result<String, serde_json::Error>; 2] {
        [
            serde_json::to_string(&ApplicationFrame::Hello(self.hello)),
            serde_json::to_string(&ApplicationFrame::Snapshot(self.data)),
        ]
    }
}

fn wire_timestamp(value: Timestamp) -> String {
    value.to_rfc3339_opts(crate::time::SecondsFormat::AutoSi, true)
}

pub(crate) fn session_read(inst: &Instance) -> SessionRead {
    let row = SessionProjection::new(inst, &inst.source_profile);
    let timestamp = |value: Option<Timestamp>| value.map(wire_timestamp);
    SessionRead {
        id: row.id.to_string(),
        title: row.title.to_string(),
        project_path: row.project_path.to_string(),
        group_path: row.group_path.to_string(),
        tool: row.tool.to_string(),
        command: row.command.to_string(),
        profile: row.profile.to_string(),
        status: match row.status {
            Status::Running => WireStatus::Running,
            Status::Waiting => WireStatus::Waiting,
            Status::Idle => WireStatus::Idle,
            Status::Unknown => WireStatus::Unknown,
            Status::Stopped => WireStatus::Stopped,
            Status::Error => WireStatus::Error,
            Status::Starting => WireStatus::Starting,
            Status::Deleting => WireStatus::Deleting,
            Status::Creating => WireStatus::Creating,
        },
        state: match row.bucket {
            SessionBucket::Active => WireState::Live,
            SessionBucket::Archived => WireState::Archived,
            SessionBucket::Trashed => WireState::Trashed,
        },
        created_at: wire_timestamp(row.created_at),
        last_accessed_at: timestamp(row.last_accessed_at),
        idle_entered_at: timestamp(row.idle_entered_at),
        last_error: row.last_error.map(str::to_string),
        last_error_evidence: row.last_error_evidence,
        recovery: row.recovery.clone(),
        archived_at: timestamp(row.archived_at),
        ignored_at: timestamp(row.ignored_at),
        trashed_at: timestamp(row.trashed_at),
        active_snoozed_until: timestamp(row.active_snoozed_until),
        pinned_at: timestamp(row.pinned_at),
        agent_session_id: row.agent_session_id.map(str::to_string),
        parent_session_id: row.parent_session_id.map(str::to_string),
        has_worktree_info: row.worktree.is_some(),
        has_managed_worktree: row.has_managed_worktree(),
        worktree: row.worktree.map(|worktree| WorktreeRead {
            branch: worktree.branch.clone(),
            main_repo_path: worktree.main_repo_path.clone(),
            managed_by_aoe: worktree.managed_by_aoe,
            base_branch: worktree.base_branch.clone(),
        }),
        base_branch_override: row.base_branch_override.map(str::to_string),
        diff_base_generation: row.diff_base_generation,
        workspace_repos: row
            .workspace_repos
            .iter()
            .map(|repo| WorkspaceRepo {
                name: repo.name.clone(),
                source_path: repo.source_path.clone(),
                branch: repo.branch.clone(),
                base_branch_override: repo.base_branch_override.clone(),
                diff_base_generation: repo.diff_base_generation,
            })
            .collect(),
    }
}

/// Everything one profile contributes that is not derived from its sessions.
struct ProfileDisk {
    projects: Result<Vec<ProjectRead>, ()>,
    groups: Result<Vec<crate::session::Group>, ()>,
}

fn build_snapshot(
    runtime: &RuntimeState,
    mut sessions: Vec<SessionRead>,
    owner: Owner,
    observed_at: Timestamp,
    cache: &super::reload::RuntimeReadCache,
) -> Sampled {
    // `local_owner` mirrors the declared owner so the two can never disagree.
    let local_owner = owner.uid.is_some();
    let identity = &runtime.identity;
    let (freshness, cursor_revision) = publish_freshness(runtime, observed_at);

    let enumeration = super::reload::selectable_profiles();
    let enumeration_healthy = enumeration.is_ok();
    let mut current = enumeration.unwrap_or_default();
    // A retired cached owner keeps its key. Omitting a conflicting store can expose another conflict.
    loop {
        let mut changed = false;
        let mut position = 0;
        while position < current.len() {
            if current[position].listed {
                position += 1;
                continue;
            }
            let identity = current[position].identity;
            let reserved = |name: &str| {
                cache
                    .inventory
                    .iter()
                    .find(|profile| profile.name == name && profile.identity != identity)
                    .is_some_and(|owner| {
                        sessions.iter().any(|row| row.profile == owner.name)
                            && !current
                                .iter()
                                .any(|profile| profile.identity == owner.identity)
                    })
            };
            if reserved(&current[position].name) {
                let replacement = current[position]
                    .aliases
                    .iter()
                    .position(|name| !reserved(name));
                changed = true;
                if let Some(replacement) = replacement {
                    let profile = &mut current[position];
                    std::mem::swap(&mut profile.name, &mut profile.aliases[replacement]);
                } else {
                    current.remove(position);
                    continue;
                }
            }
            position += 1;
        }
        if !changed {
            break;
        }
    }
    let mut accepted_now = HashSet::new();
    if !cache.health.enumeration_failed {
        for profile in current.iter().filter(|profile| profile.listed) {
            if cache.inventory.iter().any(|prior| {
                prior.identity == profile.identity
                    || prior.name == profile.name
                    || prior.aliases.contains(&profile.name)
            }) {
                continue;
            }
            let Ok(mut rows) = Storage::open_unwatched(&profile.name)
                .and_then(|storage| storage.load_instances_readonly())
            else {
                continue;
            };
            let cached_ids: HashSet<&str> = sessions
                .iter()
                .filter(|row| row.profile == profile.name)
                .map(|row| row.id.as_str())
                .collect();
            rows.retain(|row| !cached_ids.contains(row.id.as_str()));
            drop(cached_ids);
            sessions.extend(rows.iter().map(session_read));
            accepted_now.insert(profile.identity);
        }
    }
    for row in &mut sessions {
        if let Some(accepted) = cache
            .inventory
            .iter()
            .find(|profile| profile.name == row.profile)
        {
            let representative = current
                .iter()
                .find(|profile| {
                    profile.name == accepted.name && profile.identity == accepted.identity
                })
                .or_else(|| {
                    current
                        .iter()
                        .find(|profile| profile.identity == accepted.identity)
                });
            if let Some(profile) = representative.filter(|profile| profile.name != row.profile) {
                row.profile.clone_from(&profile.name);
            }
        }
    }
    let mut inventory: BTreeMap<String, Option<super::reload::SelectableProfile>> = current
        .into_iter()
        .map(|profile| (profile.name.clone(), Some(profile)))
        .collect();
    for row in &sessions {
        inventory.entry(row.profile.clone()).or_insert(None);
    }
    for name in &cache.health.unreadable_profiles {
        let represented = cache
            .inventory
            .iter()
            .find(|profile| &profile.name == name)
            .is_some_and(|accepted| {
                inventory
                    .values()
                    .flatten()
                    .any(|profile| profile.identity == accepted.identity)
            });
        let selected_alias = inventory
            .values()
            .flatten()
            .any(|profile| profile.aliases.contains(name));
        if !represented && !selected_alias {
            inventory.entry(name.clone()).or_insert(None);
        }
    }
    // Retained row keys own ambiguous selections until an accepted reload.
    for profile in inventory.values_mut().flatten() {
        profile
            .aliases
            .retain(|alias| !sessions.iter().any(|row| &row.profile == alias));
    }
    let disk: BTreeMap<String, ProfileDisk> = inventory
        .iter()
        .map(|(name, profile)| {
            let accepted = profile.as_ref().is_some_and(|profile| {
                profile.listed
                    || cache
                        .inventory
                        .iter()
                        .any(|prior| prior.identity == profile.identity)
            });
            let external = profile.as_ref().is_some_and(|profile| !profile.listed);
            let projects = if accepted && external {
                let owned = name.clone();
                alias_sample(name, "projects", move || load_profile_projects(&owned))
            } else if accepted {
                load_profile_projects(name)
            } else {
                Err(())
            };
            let groups = if accepted && external {
                let owned = name.clone();
                alias_sample(name, "groups", move || load_profile_groups(&owned))
            } else if accepted {
                load_profile_groups(name)
            } else {
                Err(())
            };
            (name.clone(), ProfileDisk { projects, groups })
        })
        .collect();

    let global_projects = match crate::session::projects::load_global() {
        Ok(projects) => Some(
            projects
                .into_iter()
                .map(|project| ProjectRead {
                    merge_key: crate::session::projects::canonical_key(&project.path),
                    name: project.name,
                    path: project.path,
                    scope: ProjectScope::Global,
                    default_base_branch: project.default_base_branch,
                    default_tool: project.overrides.default_tool,
                    registered: true,
                })
                .collect::<Vec<_>>(),
        ),
        Err(error) => {
            tracing::warn!(target: "runtime.ws", %error, "global project registry unreadable");
            None
        }
    };
    let mut global_metadata_healthy = global_projects.is_some();
    let mut global_projects = global_projects.unwrap_or_default();
    drop_unusable_projects(&mut global_projects);
    if validate_projects(&global_projects, ProjectScope::Global).is_err() {
        tracing::warn!(target: "runtime.ws", "stored global projects violate the runtime read contract");
        global_projects.clear();
        global_metadata_healthy = false;
    }

    let listed_names: HashSet<&str> = inventory
        .iter()
        .filter(|(name, profile)| {
            profile
                .as_ref()
                .map(|profile| profile.listed)
                .or_else(|| {
                    cache
                        .inventory
                        .iter()
                        .find(|profile| &profile.name == *name)
                        .map(|profile| profile.listed)
                })
                .unwrap_or(true)
        })
        .map(|(name, _)| name.as_str())
        .collect();
    reconcile_legacy_rows(&mut sessions);
    let rejected: HashSet<String> = invalid_session_profiles(&sessions)
        .into_iter()
        .map(str::to_owned)
        .collect();
    for profile in &rejected {
        tracing::warn!(target: "runtime.ws", ?profile, "stored sessions violate the runtime read contract");
    }
    sessions.retain(|row| !rejected.contains(&row.profile));

    let mut profile_reads = Vec::with_capacity(inventory.len());
    let mut profile_health = BTreeMap::new();
    for (name, entry) in disk {
        let projects_healthy = entry.projects.is_ok();
        let mut groups_healthy = entry.groups.is_ok();
        let scoped: Vec<&SessionRead> = sessions.iter().filter(|row| row.profile == name).collect();
        let mut projects = entry.projects.unwrap_or_default();
        drop_unusable_projects(&mut projects);
        // Session project paths resolve through a profile or global registry.
        add_session_projects(&mut projects, &scoped, &global_projects);
        // Registry order, not a canonical sort: that is the order a local
        // `aoe project list` prints, and the wire carries the presentation.
        let mut identities: HashSet<(String, String)> = HashSet::new();
        projects.retain(|project| identities.insert((project.name.clone(), project.path.clone())));
        let stored_groups = entry.groups.unwrap_or_default();
        let tree = GroupTree::new_with_group_paths(
            scoped.iter().map(|row| row.group_path.as_str()),
            &stored_groups,
        );
        let mut groups = group_reads(&tree);
        if validate_groups(&groups).is_err() {
            tracing::warn!(target: "runtime.ws", ?name, "stored groups violate the runtime read contract");
            groups = group_reads(&GroupTree::new_with_group_paths(
                scoped.iter().map(|row| row.group_path.as_str()),
                &[],
            ));
            groups_healthy = false;
        }
        let health = ProfileHealth {
            profile_enumeration: component(
                groups_healthy && crate::session::valid_profile_name(&name),
                HealthCode::ProfileEnumeration,
            ),
            metadata: component(projects_healthy, HealthCode::Metadata),
            profile_data: component(
                !rejected.contains(&name)
                    && !cache.health.enumeration_failed
                    && inventory[&name].as_ref().is_some_and(|profile| {
                        accepted_now.contains(&profile.identity)
                            || cache.inventory.iter().any(|accepted| {
                                accepted.identity == profile.identity
                                    && !cache.health.unreadable_profiles.contains(&accepted.name)
                            })
                    }),
                HealthCode::ProfileEnumeration,
            ),
        };
        profile_health.insert(name.clone(), health);
        profile_reads.push(ProfileRead {
            listed: listed_names.contains(name.as_str()),
            aliases: inventory[&name]
                .as_ref()
                .map(|profile| profile.aliases.clone())
                .unwrap_or_default(),
            name,
            groups,
            projects,
            health,
        });
    }

    let snapshot_health = SnapshotHealth {
        global_enumeration: component(enumeration_healthy, HealthCode::Enumeration),
        global_metadata: component(global_metadata_healthy, HealthCode::Metadata),
        profiles: profile_health,
    };
    let aggregate = aggregate_health(&snapshot_health, &profile_reads);
    let config = if crate::session::app_dir_exists() {
        crate::session::config::Config::load_or_warn()
    } else {
        crate::session::config::Config::default()
    };
    let resolved = if !config.default_profile.is_empty() {
        Some(config.default_profile)
    } else {
        inventory
            .iter()
            .find(|(_, profile)| profile.as_ref().is_some_and(|profile| profile.listed))
            .map(|(name, _)| name.clone())
    };
    let default_profile = resolved
        .as_ref()
        .filter(|name| {
            profile_reads
                .iter()
                .any(|profile| &profile.name == *name || profile.aliases.contains(*name))
        })
        .cloned();

    Sampled {
        hello: HelloData {
            protocol_version: PROTOCOL_VERSION,
            runtime_epoch: identity.runtime_epoch.clone(),
            prebind_instance_id: identity.prebind_instance_id.clone(),
            runtime_instance_id: identity.runtime_instance_id.clone(),
            namespace: NAMESPACE.to_string(),
            // The transport decides: a TCP peer is remote, the daemon's own
            // socket peer is the local owner.
            owner,
            local_owner,
            health: aggregate,
            profiles: profile_reads
                .iter()
                .map(|profile| ProfileHello {
                    name: profile.name.clone(),
                    listed: profile.listed,
                    aliases: profile.aliases.clone(),
                    health: profile.health,
                })
                .collect(),
            status_freshness: freshness.clone(),
        },
        data: SnapshotData {
            namespace: NAMESPACE.to_string(),
            cursor: Cursor {
                epoch: identity.runtime_epoch.clone(),
                revision: cursor_revision,
            },
            health: snapshot_health,
            default_profile,
            resolved_default_profile: resolved,
            profiles: profile_reads,
            sessions,
            global_projects,
            status_freshness: freshness,
        },
    }
}

/// Omit stored paths that cannot represent an absolute native directory.
fn load_profile_projects(name: &str) -> Result<Vec<ProjectRead>, ()> {
    crate::session::projects::load_profile(name)
        .map(|projects| {
            projects
                .into_iter()
                .map(|project| ProjectRead {
                    merge_key: crate::session::projects::canonical_key(&project.path),
                    name: project.name,
                    path: project.path,
                    scope: ProjectScope::Profile,
                    default_base_branch: project.default_base_branch,
                    default_tool: project.overrides.default_tool,
                    registered: true,
                })
                .collect()
        })
        .map_err(|_| ())
}

fn load_profile_groups(name: &str) -> Result<Vec<crate::session::Group>, ()> {
    Storage::open_inventory_reference(name, crate::file_watch::FileWatchService::noop())
        .and_then(|storage| storage.load_groups_readonly())
        .map_err(|_| ())
}

/// A stale alias read is unavailable, never mixed into a fresh snapshot.
fn alias_sample<T>(
    name: &str,
    kind: &'static str,
    work: impl FnOnce() -> Result<T, ()> + Send + 'static,
) -> Result<T, ()>
where
    T: Clone + Send + Sync + 'static,
{
    let sampled = super::alias_io::sample(name, kind, work);
    match sampled.value {
        Some(value) if sampled.fresh => (*value).clone(),
        _ => Err(()),
    }
}

fn drop_unusable_projects(projects: &mut Vec<ProjectRead>) {
    projects.retain(|project| valid_stored_project_path(&project.path));
}

/// Preserve scoped orphans and sever cycles.
fn reconcile_legacy_rows(sessions: &mut [SessionRead]) {
    let index: HashMap<(&str, &str), usize> = sessions
        .iter()
        .enumerate()
        .map(|(position, row)| ((row.profile.as_str(), row.id.as_str()), position))
        .collect();
    let mut parents: HashMap<usize, usize> = sessions
        .iter()
        .enumerate()
        .filter_map(|(position, row)| {
            row.parent_session_id
                .as_deref()
                .and_then(|parent| index.get(&(row.profile.as_str(), parent)).copied())
                .map(|parent| (position, parent))
        })
        .collect();
    let severed = cycle_entries(&mut parents);
    for (position, row) in sessions.iter_mut().enumerate() {
        if severed.contains(&position) {
            row.parent_session_id = None;
        }
    }
}

/// Sever the first cycle entry reached from sorted starting rows.
fn cycle_entries(parents: &mut HashMap<usize, usize>) -> HashSet<usize> {
    use std::collections::hash_map::Entry;

    let mut entries = HashSet::new();
    let mut walked = HashMap::with_capacity(parents.len());
    let mut starts: Vec<_> = parents.keys().copied().collect();
    starts.sort_unstable();
    for start in starts {
        let mut cursor = Some(start);
        while let Some(row) = cursor {
            match walked.entry(row) {
                Entry::Occupied(visit) => {
                    if *visit.get() == start {
                        entries.insert(row);
                        parents.remove(&row);
                    }
                    break;
                }
                Entry::Vacant(visit) => {
                    visit.insert(start);
                }
            }
            cursor = parents.get(&row).copied();
        }
    }
    entries
}

fn component(healthy: bool, code: HealthCode) -> ComponentHealth {
    if healthy {
        ComponentHealth::Healthy
    } else {
        ComponentHealth::Degraded { code }
    }
}

/// Aggregate reads depend only on listed stores.
fn aggregate_health(health: &SnapshotHealth, profiles: &[ProfileRead]) -> AggregateHealth {
    let worst = [health.global_enumeration, health.global_metadata]
        .into_iter()
        .chain(
            profiles
                .iter()
                .filter(|profile| profile.listed)
                .flat_map(|profile| {
                    [
                        profile.health.profile_enumeration,
                        profile.health.metadata,
                        profile.health.profile_data,
                    ]
                }),
        )
        .find_map(|component| match component {
            ComponentHealth::Healthy => None,
            ComponentHealth::Degraded { code } => Some(code),
        });
    match worst {
        None => AggregateHealth::Healthy,
        Some(code) => AggregateHealth::Degraded { code },
    }
}

/// The profile's group inventory, in the order the tree holds them: the
/// registry's insertion order, then the groups its sessions imply. A group
/// with no session is in the registry and therefore still appears.
fn group_reads(tree: &GroupTree) -> Vec<GroupRead> {
    tree.get_all_groups()
        .iter()
        .map(|group| GroupRead {
            name: group.name.clone(),
            path: group.path.clone(),
            children: group.children.iter().map(|c| c.name.clone()).collect(),
        })
        .collect()
}

/// Add a profile-scoped project for every session project path the registries do
/// not already cover, so no row points at an unknown project.
fn add_session_projects(
    projects: &mut Vec<ProjectRead>,
    sessions: &[&SessionRead],
    global: &[ProjectRead],
) {
    let known: BTreeSet<String> = projects
        .iter()
        .map(|project| project.path.clone())
        .chain(global.iter().map(|project| project.path.clone()))
        .collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for session in sessions {
        let path = session.project_path.clone();
        if !valid_session_project_path(&path) || known.contains(&path) || !seen.insert(path.clone())
        {
            continue;
        }
        projects.push(ProjectRead {
            // A synthesized row is never merged, so it needs no canonical_key
            // call; the path is as good a key as any for a row nothing keys on.
            merge_key: path.clone(),
            name: path.rsplit('/').next().unwrap_or_default().to_string(),
            path,
            scope: ProjectScope::Profile,
            default_base_branch: None,
            default_tool: None,
            registered: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::runtime_read::validation::{
        component_healthy, profile_component_healthy, validate_hello, validate_snapshot,
    };
    use crate::session::{Group, WorkspaceInfo, WorkspaceRepo as StoredRepo, WorktreeInfo};
    use aoe_daemon_client::runtime_read::{parse_hello, parse_snapshot, validate_cross_message};

    #[test]
    #[serial_test::serial]
    fn emitted_nested_rows_satisfy_the_published_wire_schemas() {
        use crate::cli::runtime_read::pack::{validate_data, HELLO_SCHEMA, SNAPSHOT_SCHEMA};
        let _home = TempHome::new();
        let manager = tempfile::tempdir().unwrap();
        std::fs::create_dir(manager.path().join("systemd")).unwrap();
        std::fs::write(manager.path().join("systemd/private"), "").unwrap();
        let _env = crate::session::test_support::EnvGuard::unset(&["DBUS_SESSION_BUS_ADDRESS"])
            .and_set("XDG_RUNTIME_DIR", manager.path());
        crate::session::config::update_config(|config| config.systemd.enabled = true).unwrap();
        let mut session = named("a", "main");
        session.group_path = "team/sub".into();
        session.tool = "custom\tagent".into();
        session.last_error.set("terminal unavailable");
        session.last_error_evidence = Some(crate::session::OperationErrorEvidence::new(
            crate::session::ErrorEvidenceSource::TmuxObservation,
            crate::session::ErrorOperation::TerminalObservation,
        ));
        let mut repository = repo("beta\t", "/srv/beta\t");
        repository.branch = "feature\u{202e}review".into();
        session.worktree_info = Some(WorktreeInfo {
            branch: "feature\u{202e}review".into(),
            main_repo_path: "/repo/".into(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: Some("base\u{2066}review".into()),
        });
        session.workspace_info = Some(WorkspaceInfo {
            branch: "feature".into(),
            workspace_dir: "/repo/.aoe/workspace".into(),
            created_at: Timestamp::now(),
            cleanup_on_delete: true,
            repos: vec![repository],
        });
        let mut empty_path = named("empty-path", "main");
        empty_path.project_path.clear();
        let rows: Vec<_> = [session, empty_path].iter().map(session_read).collect();
        for owner in [Owner::remote(), Owner::local(0)] {
            let sampled = build_snapshot(
                &RuntimeState::new(),
                rows.clone(),
                owner,
                Timestamp::now(),
                &crate::server::reload::RuntimeReadCache::accepted_inventory(),
            );
            for (schema, frame) in [HELLO_SCHEMA, SNAPSHOT_SCHEMA]
                .into_iter()
                .zip(sampled.encode())
            {
                let frame: serde_json::Value = serde_json::from_str(&frame.unwrap()).unwrap();
                validate_data(schema, &frame["data"]).unwrap();
            }
        }
    }

    fn repo(name: &str, source_path: &str) -> StoredRepo {
        StoredRepo {
            name: name.into(),
            source_path: source_path.into(),
            branch: "main".into(),
            worktree_path: format!("{source_path}/.worktrees/main"),
            main_repo_path: source_path.into(),
            managed_by_aoe: true,
            branch_preexisting: false,
            base_branch: None,
            base_branch_override: None,
            diff_base_generation: 0,
        }
    }

    async fn cached_snapshot(state: &Arc<AppState>) -> SnapshotData {
        let instances = state.instances.read().await;
        let cache = state.runtime_read_cache.read().unwrap();
        let mut rows = Vec::with_capacity(instances.len() + cache.alias_only_instances.len());
        rows.extend(
            instances
                .iter()
                .chain(cache.alias_only_instances.iter())
                .map(session_read),
        );
        let sampled = build_snapshot(
            &RuntimeState::new(),
            rows,
            Owner::remote(),
            Timestamp::now(),
            &cache,
        );
        let [hello, snapshot] = sampled.encode().map(Result::unwrap);
        let hello = parse_hello(hello.as_bytes()).unwrap();
        let snapshot = parse_snapshot(snapshot.as_bytes()).unwrap();
        validate_hello(&hello).unwrap();
        validate_snapshot(&snapshot).unwrap();
        validate_cross_message(&hello, &snapshot, None).unwrap();
        snapshot
    }

    async fn native_session_ids(state: &Arc<AppState>) -> Vec<String> {
        let response = super::super::api::list_sessions(
            axum::extract::State(state.clone()),
            axum::extract::Query(crate::daemon::ListSessionsQuery {
                state: None,
                profile: None,
            }),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();
        envelope.sessions.into_iter().map(|row| row.id).collect()
    }

    fn cached_data_healthy(snapshot: &SnapshotData, profile: &str) -> bool {
        let profile = snapshot
            .profiles
            .iter()
            .find(|row| row.name == profile)
            .unwrap();
        profile_component_healthy(&profile.health.profile_data)
    }

    #[test]
    #[serial_test::serial]
    fn stored_rows_outside_the_contract_degrade_only_their_component() {
        let home = TempHome::new();
        Storage::new_unwatched("healthy").unwrap();
        let storage = Storage::new_unwatched("broken").unwrap();
        let directory = home.app_dir().join("profiles/broken");
        std::fs::write(
            directory.join("projects.json"),
            br#"[{"name":"kept","path":"/srv/kept","scope":"profile"}]"#,
        )
        .unwrap();
        let healthy = named("healthy-row", "healthy");
        for case in [
            "workspace-trailing",
            "workspace-dot",
            "workspace-parent",
            "workspace-duplicate",
            "relative-project",
            "tilde-project",
            "relative-worktree",
            "control-id",
            "bidi-id",
            "bidi-parent",
            "bidi-agent-id",
            "duplicate-id",
            "group-duplicate",
            "group-name",
            "global-project-duplicate",
        ] {
            let invalid_groups = matches!(case, "group-duplicate" | "group-name");
            let invalid_global = case == "global-project-duplicate";
            let invalid_sessions = !invalid_groups && !invalid_global;
            let mut groups = vec![Group::new("kept", "kept")];
            match case {
                "group-duplicate" => groups.push(Group::new("kept", "kept")),
                "group-name" => groups.push(Group::new("wrong", "session/child")),
                _ => {}
            }
            let stored_groups = serde_json::to_vec(&groups).unwrap();
            std::fs::write(directory.join("groups.json"), &stored_groups).unwrap();
            let loaded_groups = storage.load_groups_readonly().unwrap();
            assert_eq!(
                loaded_groups
                    .iter()
                    .map(|group| (&group.name, &group.path))
                    .collect::<Vec<_>>(),
                groups
                    .iter()
                    .map(|group| (&group.name, &group.path))
                    .collect::<Vec<_>>(),
                "{case}: the store must accept the regression input"
            );
            let global_projects: &[u8] = if invalid_global {
                br#"[{"name":"global","path":"/srv/global"},{"name":"global","path":"/srv/global"}]"#
            } else {
                br#"[{"name":"global","path":"/srv/global"}]"#
            };
            std::fs::write(home.app_dir().join("projects.json"), global_projects).unwrap();
            assert_eq!(
                crate::session::projects::load_global().unwrap().len(),
                if invalid_global { 2 } else { 1 },
                "{case}: the global store must accept the regression input"
            );
            let mut bad = named("bad-row", "broken");
            let mut rows = vec![named("otherwise-valid", "broken")];
            if !invalid_sessions {
                bad.group_path = "session/child".into();
                rows[0].group_path = "session/child".into();
            }
            match case {
                "workspace-trailing"
                | "workspace-dot"
                | "workspace-parent"
                | "workspace-duplicate" => {
                    let source = match case {
                        "workspace-trailing" => "/src/a/",
                        "workspace-dot" => "/src/./a",
                        "workspace-parent" => "/src/a/../b",
                        _ => "/src/a",
                    };
                    let repository = repo("a", source);
                    bad.workspace_info = Some(WorkspaceInfo {
                        branch: "main".into(),
                        workspace_dir: "/workspace".into(),
                        created_at: Timestamp::now(),
                        cleanup_on_delete: true,
                        repos: if case == "workspace-duplicate" {
                            vec![repository.clone(), repository]
                        } else {
                            vec![repository]
                        },
                    });
                }
                "relative-project" => bad.project_path = "relative/repo".into(),
                "tilde-project" => bad.project_path = "~/repo".into(),
                "relative-worktree" => {
                    bad.worktree_info = Some(WorktreeInfo {
                        branch: "main".into(),
                        main_repo_path: "relative/repo".into(),
                        managed_by_aoe: true,
                        created_at: Timestamp::now(),
                        base_branch: None,
                    });
                }
                "control-id" => bad.id = "bad\nid".into(),
                "bidi-id" => bad.id = "bad\u{202e}id".into(),
                "bidi-parent" => bad.parent_session_id = Some("bad\u{202e}parent".into()),
                "bidi-agent-id" => bad.agent_session_id = Some("bad\u{202e}agent".into()),
                "duplicate-id" => rows.push(bad.clone()),
                "group-duplicate" | "group-name" => {}
                "global-project-duplicate" => bad.project_path = "/srv/global".into(),
                _ => unreachable!(),
            }
            rows.push(bad);
            let stored = serde_json::to_vec(&rows).unwrap();
            std::fs::write(directory.join("sessions.json"), &stored).unwrap();
            let loaded = storage.load_instances_readonly().unwrap();
            assert_eq!(
                loaded.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                "{case}: the store must accept the regression input"
            );
            let instances = std::iter::once(&healthy).chain(loaded.iter());
            let sampled = build_snapshot(
                &RuntimeState::new(),
                instances.map(session_read).collect(),
                Owner::remote(),
                Timestamp::now(),
                &crate::server::reload::RuntimeReadCache::accepted_inventory(),
            );
            let [hello, snapshot] = sampled.encode().map(Result::unwrap);
            let hello = parse_hello(hello.as_bytes()).unwrap();
            let snapshot = parse_snapshot(snapshot.as_bytes()).unwrap();
            validate_hello(&hello).unwrap();
            validate_snapshot(&snapshot).unwrap();
            validate_cross_message(&hello, &snapshot, None).unwrap();
            let expected_ids: &[&str] = if invalid_sessions {
                &["healthy-row"]
            } else {
                &["healthy-row", "otherwise-valid", "bad-row"]
            };
            assert_eq!(
                snapshot
                    .sessions
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                expected_ids,
                "{case}"
            );
            assert!(cached_data_healthy(&snapshot, "healthy"), "{case}");
            assert_eq!(
                cached_data_healthy(&snapshot, "broken"),
                !invalid_sessions,
                "{case}"
            );
            let healthy_profile = snapshot
                .profiles
                .iter()
                .find(|row| row.name == "healthy")
                .unwrap();
            assert!(
                profile_component_healthy(&healthy_profile.health.profile_enumeration)
                    && profile_component_healthy(&healthy_profile.health.metadata),
                "{case}"
            );
            assert!(
                component_healthy(&snapshot.health.global_enumeration),
                "{case}"
            );
            assert_eq!(
                component_healthy(&snapshot.health.global_metadata),
                !invalid_global,
                "{case}"
            );
            let broken = snapshot
                .profiles
                .iter()
                .find(|row| row.name == "broken")
                .unwrap();
            assert!(profile_component_healthy(&broken.health.metadata), "{case}");
            assert_eq!(
                profile_component_healthy(&broken.health.profile_enumeration),
                !invalid_groups,
                "{case}"
            );
            assert_eq!(
                broken.groups.iter().any(|group| group.path == "kept"),
                !invalid_groups,
                "{case}"
            );
            if !invalid_sessions {
                for path in ["session", "session/child"] {
                    assert!(
                        broken.groups.iter().any(|group| group.path == path),
                        "{case}"
                    );
                }
            }
            if invalid_global {
                assert!(snapshot.global_projects.is_empty(), "{case}");
                assert!(
                    broken
                        .projects
                        .iter()
                        .any(|project| { project.path == "/srv/global" && !project.registered }),
                    "{case}"
                );
            } else {
                assert_eq!(snapshot.global_projects[0].path, "/srv/global", "{case}");
            }
            assert!(
                broken
                    .projects
                    .iter()
                    .any(|project| project.path == "/srv/kept"),
                "{case}"
            );
            assert_eq!(
                std::fs::read(directory.join("sessions.json")).unwrap(),
                stored,
                "{case}"
            );
            assert_eq!(
                std::fs::read(directory.join("groups.json")).unwrap(),
                stored_groups,
                "{case}"
            );
            assert_eq!(
                std::fs::read(home.app_dir().join("projects.json")).unwrap(),
                global_projects,
                "{case}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_name_retargeted_between_scans_cannot_recertify_its_cached_rows() -> anyhow::Result<()>
    {
        use super::super::reload::{
            load_all_profiles, load_read_projection, reload_state_instances_from_disk,
        };
        use super::super::state::StatusSource;
        use std::sync::atomic::Ordering;
        let home = TempHome::new();
        Storage::new_unwatched("main")?.update(|rows, _| {
            rows.push(named("old-main", "main"));
            Ok(())
        })?;
        crate::session::config::update_config(|config| config.default_profile = "main".into())?;
        let state =
            super::super::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.profile = std::sync::RwLock::new("main".into())
            });
        let epoch = state.mutation_epoch.load(Ordering::SeqCst);
        let first = load_all_profiles(&state.file_watch)?;
        let identity = first
            .inventory
            .iter()
            .find(|profile| profile.name == "main")
            .unwrap()
            .identity;
        let retired = tempfile::tempdir()?;
        std::fs::rename(
            home.app_dir().join("profiles/main"),
            retired.path().join("main"),
        )?;
        let replacement = Storage::new_unwatched("main")?;
        replacement.update(|rows, _| {
            rows.push(named("replacement-main", "main"));
            Ok(())
        })?;
        let bytes = std::fs::read(replacement.sessions_path())?;
        let (loaded, metadata) = load_read_projection(&state.file_watch, Ok(first));
        assert_eq!(
            loaded
                .cache
                .inventory
                .iter()
                .find(|profile| profile.name == "main")
                .unwrap()
                .identity,
            identity
        );
        reload_state_instances_from_disk(
            &state,
            loaded,
            Vec::new(),
            StatusSource::DiskOnly,
            epoch,
            metadata,
            Default::default(),
        )
        .await;
        let snapshot = cached_snapshot(&state).await;
        assert!(!cached_data_healthy(&snapshot, "main"));
        assert!(snapshot.sessions.iter().any(|row| row.id == "old-main"));
        assert!(!snapshot
            .sessions
            .iter()
            .any(|row| row.id == "replacement-main"));
        assert_eq!(std::fs::read(replacement.sessions_path())?, bytes);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_load_failures_recover_only_with_an_accepted_reload() {
        use crate::server::{
            reload::reload_state_instances_from_disk, state::StatusSource, test_support,
        };
        use std::sync::atomic::Ordering;
        let home = TempHome::new();
        for mode in [StatusSource::DiskOnly, StatusSource::TmuxApplied] {
            for (profile, id) in [("main", "bad"), ("safe", "good")] {
                Storage::new_unwatched(profile)
                    .unwrap()
                    .update(|rows, _| {
                        *rows = vec![named(id, profile)];
                        Ok(())
                    })
                    .unwrap();
            }
            let state = test_support::build_test_app_state(Vec::new());
            async {
                let (loaded, metadata) =
                    crate::server::reload::load_profiles_for_reload(&state.file_watch);
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    mode,
                    0,
                    metadata,
                    Default::default(),
                )
                .await
            }
            .await;
            let path = home.app_dir().join("profiles/main/sessions.json");
            let original = std::fs::read(&path).unwrap();
            std::fs::write(&path, "not json").unwrap();
            let (failed, failed_metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            state.mutation_epoch.store(1, Ordering::SeqCst);
            reload_state_instances_from_disk(
                &state,
                failed,
                vec![],
                mode,
                0,
                failed_metadata,
                Default::default(),
            )
            .await;
            let snapshot = cached_snapshot(&state).await;
            assert!(
                cached_data_healthy(&snapshot, "main"),
                "a stale failed load cannot degrade current rows"
            );
            assert!(snapshot.sessions.iter().any(|row| row.id == "bad"));
            async {
                let (loaded, metadata) =
                    crate::server::reload::load_profiles_for_reload(&state.file_watch);
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    mode,
                    1,
                    metadata,
                    Default::default(),
                )
                .await
            }
            .await;
            let snapshot = cached_snapshot(&state).await;
            assert!(!cached_data_healthy(&snapshot, "main"));
            assert!(!snapshot.sessions.iter().any(|row| row.id == "bad"));
            assert!(cached_data_healthy(&snapshot, "safe"));
            assert!(snapshot.sessions.iter().any(|row| row.id == "good"));
            std::fs::write(&path, &original).unwrap();
            assert!(
                !cached_data_healthy(&cached_snapshot(&state).await, "main"),
                "disk repair is not cache recovery"
            );
            let (recovered, recovered_metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            state.mutation_epoch.store(2, Ordering::SeqCst);
            reload_state_instances_from_disk(
                &state,
                recovered,
                vec![],
                mode,
                1,
                recovered_metadata,
                Default::default(),
            )
            .await;
            assert!(
                !cached_data_healthy(&cached_snapshot(&state).await, "main"),
                "a stale healthy load cannot clear a newer failure"
            );
            async {
                let (loaded, metadata) =
                    crate::server::reload::load_profiles_for_reload(&state.file_watch);
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    mode,
                    2,
                    metadata,
                    Default::default(),
                )
                .await
            }
            .await;
            let snapshot = cached_snapshot(&state).await;
            assert!(cached_data_healthy(&snapshot, "main"));
            assert!(snapshot.sessions.iter().any(|row| row.id == "bad"));
            std::fs::write(&path, "[]").unwrap();
            async {
                let (loaded, metadata) =
                    crate::server::reload::load_profiles_for_reload(&state.file_watch);
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    mode,
                    2,
                    metadata,
                    Default::default(),
                )
                .await
            }
            .await;
            let snapshot = cached_snapshot(&state).await;
            assert!(cached_data_healthy(&snapshot, "main"));
            assert!(!snapshot.sessions.iter().any(|row| row.profile == "main"));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_enumeration_keeps_rows_until_a_successful_empty_inventory() {
        use crate::daemon::{ReloadFailureCode, RuntimeHealth};
        use crate::server::{
            reload::{
                load_all_profiles, load_profiles_for_reload, load_read_projection,
                reload_state_instances_from_disk,
            },
            state::StatusSource,
            test_support,
        };
        use std::sync::atomic::Ordering;

        for mode in [StatusSource::DiskOnly, StatusSource::TmuxApplied] {
            let home = TempHome::new();
            Storage::new_unwatched("main")
                .unwrap()
                .update(|rows, _| {
                    *rows = vec![named("kept", "main")];
                    Ok(())
                })
                .unwrap();
            let state = test_support::build_test_app_state(Vec::new());
            let reload = |(loaded, metadata), read_epoch| {
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    mode,
                    read_epoch,
                    metadata,
                    Default::default(),
                )
            };
            reload(load_profiles_for_reload(&state.file_watch), 0).await;
            state.instances.write().await[0]
                .last_error
                .set("daemon-only");
            let accepted_metadata = state.canonical_metadata.read().await.clone();

            let profiles = home.app_dir().join("profiles");
            let stash = home.app_dir().join("profiles-stash");
            std::fs::rename(&profiles, &stash).unwrap();
            std::fs::write(&profiles, "not a directory").unwrap();
            let failed = load_profiles_for_reload(&state.file_watch);
            assert!(failed.0.cache.health.enumeration_failed);
            state.mutation_epoch.store(1, Ordering::SeqCst);
            reload(failed, 0).await;
            assert!(
                !state
                    .runtime_read_cache
                    .read()
                    .unwrap()
                    .health
                    .enumeration_failed
            );
            assert_eq!(*state.canonical_health.read().await, RuntimeHealth::Healthy);

            reload(load_profiles_for_reload(&state.file_watch), 1).await;
            assert!(
                state
                    .runtime_read_cache
                    .read()
                    .unwrap()
                    .health
                    .enumeration_failed
            );
            let degraded = RuntimeHealth::Degraded {
                code: ReloadFailureCode::ProfileEnumeration,
                profiles: Vec::new(),
            };
            assert_eq!(*state.canonical_health.read().await, degraded);
            assert_eq!(*state.canonical_metadata.read().await, accepted_metadata);
            let snapshot = cached_snapshot(&state).await;
            assert!(!component_healthy(&snapshot.health.global_enumeration));
            assert!(snapshot.sessions.iter().any(|row| row.id == "kept"));
            assert_eq!(
                state.instances.read().await[0].last_error.as_deref(),
                Some("daemon-only")
            );

            std::fs::remove_file(&profiles).unwrap();
            std::fs::rename(&stash, &profiles).unwrap();
            let canonical = load_all_profiles(&state.file_watch);
            assert!(canonical.is_ok());
            std::fs::rename(&profiles, &stash).unwrap();
            std::fs::write(&profiles, "not a directory").unwrap();
            let partial = load_read_projection(&state.file_watch, canonical);
            assert!(partial.0.cache.health.enumeration_failed);
            assert!(partial.1.is_ok());
            reload(partial, 1).await;
            assert_eq!(*state.canonical_health.read().await, degraded);
            assert_eq!(state.instances.read().await.len(), 1);

            std::fs::remove_file(&profiles).unwrap();
            std::fs::rename(&stash, &profiles).unwrap();
            reload(load_profiles_for_reload(&state.file_watch), 1).await;
            assert!(
                !state
                    .runtime_read_cache
                    .read()
                    .unwrap()
                    .health
                    .enumeration_failed
            );
            assert_eq!(*state.canonical_health.read().await, RuntimeHealth::Healthy);
            assert_eq!(state.instances.read().await.len(), 1);

            std::fs::remove_dir_all(&profiles).unwrap();
            reload(load_profiles_for_reload(&state.file_watch), 1).await;
            assert!(state.instances.read().await.is_empty());
            assert!(cached_snapshot(&state).await.sessions.is_empty());
        }
    }

    /// Read-only projection must not create quarantine sidecars.
    #[test]
    #[serial_test::serial]
    fn a_served_read_leaves_the_profile_directory_untouched() {
        let home = TempHome::new();
        let profile_dir = home.app_dir().join("profiles").join("main");
        std::fs::create_dir_all(&profile_dir).expect("main profile");
        std::fs::write(profile_dir.join("sessions.json"), "[]").expect("an empty session list");
        let groups = serde_json::json!([
            Group::new("alpha", "work/alpha"),
            { "name": "corrupt-no-path" },
            Group::new("beta", "work/beta"),
        ]);
        std::fs::write(
            profile_dir.join("groups.json"),
            serde_json::to_vec(&groups).expect("groups encode"),
        )
        .expect("a registry with one row that cannot deserialise");
        let before = directory_contents(&profile_dir);

        let sampled = build_snapshot(
            &RuntimeState::new(),
            Vec::new(),
            Owner::remote(),
            Timestamp::now(),
            &crate::server::reload::RuntimeReadCache::accepted_inventory(),
        );

        let published: Vec<&str> = sampled.data.profiles[0]
            .groups
            .iter()
            .map(|group| group.path.as_str())
            .collect();
        assert_eq!(
            published,
            ["work/alpha", "work/beta"],
            "the readable rows still reach the snapshot, so this is not fixed by not reading"
        );
        assert_eq!(
            before,
            directory_contents(&profile_dir),
            "the served read must not write beside the store it reads"
        );
    }

    /// Every regular file under `dir` as a sorted `(name, bytes)` list, so a
    /// created file and a rewritten one both show up as a difference.
    fn directory_contents(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut contents: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .expect("the profile directory")
            .map(|entry| {
                let entry = entry.expect("a directory entry");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).expect("a readable file"),
                )
            })
            .collect();
        contents.sort();
        contents
    }

    /// A missing configured default must not silently select another profile.
    #[test]
    #[serial_test::serial]
    fn a_deleted_configured_default_publishes_no_default() {
        let home = TempHome::new();
        let app_dir = home.app_dir();
        std::fs::create_dir_all(app_dir.join("profiles").join("zeta")).expect("zeta profile");
        std::fs::write(app_dir.join("config.toml"), "default_profile = \"gone\"\n")
            .expect("config");

        let sampled = build_snapshot(
            &RuntimeState::new(),
            [instance("a", "zeta")].iter().map(session_read).collect(),
            Owner::remote(),
            Timestamp::now(),
            &crate::server::reload::RuntimeReadCache::accepted_inventory(),
        );
        assert_eq!(sampled.data.default_profile, None);
        assert_eq!(sampled.data.profiles.len(), 1);

        // The local half refuses the same state, which is what makes publishing
        // no default the matching answer rather than a second policy.
        let refused =
            crate::session::resolve_existing_profile("").expect_err("the local path refuses");
        assert!(
            refused.to_string().contains("does not exist"),
            "unexpected refusal: {refused}"
        );
    }

    /// Owned XDG fixture with process-global environment exclusion.
    struct TempHome {
        _dir: tempfile::TempDir,
        _env: crate::server::test_support::RuntimeEnvGuard,
    }

    impl TempHome {
        fn new() -> Self {
            let mut env = crate::server::test_support::RuntimeEnvGuard::read_lock();
            let dir = tempfile::tempdir().expect("temp home");
            env.bind(dir.path());
            Self {
                _dir: dir,
                _env: env,
            }
        }

        /// The app dir the seeded profiles and config live in.
        fn app_dir(&self) -> std::path::PathBuf {
            self._dir.path().join(crate::session::APP_DIR_NAME_XDG)
        }
    }

    fn instance(id: &str, profile: &str) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.source_profile = profile.to_string();
        inst.title = format!("Session {id}");
        inst.tool = "claude".into();
        inst.group_path = "alpha/beta".into();
        inst.status = crate::session::Status::Waiting;
        inst
    }

    fn snapshot_frame(data: SnapshotData) -> Vec<u8> {
        serde_json::to_vec(&ApplicationFrame::Snapshot(data)).expect("snapshot encodes")
    }

    #[test]
    fn rows_carry_the_shown_status_instead_of_the_stored_one() {
        let mut inst = Instance::new("s", "/tmp");
        inst.source_profile = "live-without-detection-test".into();
        inst.tool = "my-shell".into();
        inst.status = Status::Unknown;
        assert_eq!(session_read(&inst).status, WireStatus::Running);
        let rest = crate::server::api::sessions::session_response_from_instance(&inst);
        assert_eq!(rest.status, Status::Running.wire_str());
    }

    /// `Instance::new` mints its own id, so a fixture row sets the one the test
    /// reads back.
    fn named(id: &str, profile: &str) -> Instance {
        let mut inst = instance(id, profile);
        inst.id = id.to_string();
        inst
    }

    fn row(id: &str, parent: Option<&str>, path: &str) -> SessionRead {
        let mut row = session_read(&named(id, "main"));
        row.parent_session_id = parent.map(str::to_string);
        row.project_path = path.to_string();
        row
    }

    #[test]
    #[serial_test::serial]
    fn persisted_group_keys_and_scoped_orphans_survive_projection() {
        let _home = TempHome::new();
        for key in [
            "team/",
            "work//task",
            "/task",
            "/",
            "work///task",
            "work/.",
            "work/..",
            "work/\nleaf",
        ] {
            let mut orphan = named("orphan", "main");
            orphan.parent_session_id = Some("deleted".into());
            let mut trailing = named("trailing", "main");
            trailing.project_path = "/repo/".into();
            let mut grouped = named("grouped", "main");
            grouped.group_path = key.into();
            let instances = [named("a", "main"), orphan, trailing, grouped];
            let sampled = build_snapshot(
                &RuntimeState::new(),
                instances.iter().map(session_read).collect(),
                Owner::remote(),
                Timestamp::now(),
                &crate::server::reload::RuntimeReadCache::accepted_inventory(),
            );
            let snapshot = parse_snapshot(&snapshot_frame(sampled.data)).unwrap();
            validate_snapshot(&snapshot).unwrap();
            let grouped = snapshot
                .sessions
                .iter()
                .find(|row| row.id == "grouped")
                .unwrap();
            assert_eq!(grouped.group_path, key);
            let groups = &snapshot
                .profiles
                .iter()
                .find(|profile| profile.name == "main")
                .unwrap()
                .groups;
            for expected in GroupTree::new_with_group_paths([key], &[]).get_all_groups() {
                assert!(
                    groups
                        .iter()
                        .any(|group| group.path == expected.path && group.name == expected.name),
                    "missing group {:?}",
                    expected.path
                );
            }
            let orphan = snapshot
                .sessions
                .iter()
                .find(|row| row.id == "orphan")
                .unwrap();
            assert_eq!(orphan.parent_session_id.as_deref(), Some("deleted"));
            let trailing = snapshot
                .sessions
                .iter()
                .find(|row| row.id == "trailing")
                .unwrap();
            assert_eq!(trailing.project_path, "/repo/");
        }
    }

    #[test]
    fn profile_local_orphans_survive_while_cycles_are_severed() {
        let mut cross = row("a", Some("b"), "/repo");
        cross.profile = "other".into();
        let b = row("b", None, "/repo");
        let orphan = row("c", Some("nowhere"), "/repo");
        let mut cycle = vec![row("x", Some("y"), "/repo"), row("y", Some("x"), "/repo")];
        cycle.push(row("z", Some("x"), "/repo"));
        let mut rows = vec![cross, b, orphan];
        rows.append(&mut cycle);

        reconcile_legacy_rows(&mut rows);

        let parents: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|row| (row.id.as_str(), row.parent_session_id.as_deref()))
            .collect();
        assert_eq!(
            parents,
            vec![
                ("a", Some("b")),
                ("b", None),
                ("c", Some("nowhere")),
                ("x", None),
                ("y", Some("x")),
                ("z", Some("x")),
            ]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn physical_alias_stores_are_cached_once_and_reload_acceptance_controls_readiness() {
        use super::super::reload::reload_state_instances_from_disk;
        use super::super::state::StatusSource;
        use std::sync::atomic::Ordering;
        let home = TempHome::new();
        let canonical = Storage::new_unwatched("main").unwrap();
        canonical
            .update(|rows, _| {
                *rows = vec![named("local", "main")];
                Ok(())
            })
            .unwrap();
        let external = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let root = home.app_dir().join("profiles");
        std::os::unix::fs::symlink(root.join("main"), root.join("inside")).unwrap();
        for name in ["remote-a", "remote-b"] {
            std::os::unix::fs::symlink(external.path(), root.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(empty.path(), root.join("empty")).unwrap();
        std::os::unix::fs::symlink(external.path().join("absent"), root.join("broken")).unwrap();
        std::fs::write(external.path().join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(external.path().join("file"), root.join("not-directory"))
            .unwrap();
        let remote = Storage::open_reference("remote-a").unwrap();
        remote
            .update(|rows, _| {
                *rows = vec![named("outside", "remote-a")];
                Ok(())
            })
            .unwrap();
        std::fs::write(
            home.app_dir().join("config.toml"),
            "default_profile = \"remote-b\"\n",
        )
        .unwrap();
        let state = super::super::test_support::build_test_app_state(Vec::new());
        let (loaded, loaded_metadata) =
            crate::server::reload::load_profiles_for_reload(&state.file_watch);
        assert_eq!(
            loaded
                .instances
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["local"]
        );
        assert_eq!(
            loaded
                .cache
                .alias_only_instances
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["outside"]
        );
        reload_state_instances_from_disk(
            &state,
            loaded,
            vec![],
            StatusSource::DiskOnly,
            0,
            loaded_metadata,
            Default::default(),
        )
        .await;
        let snapshot = cached_snapshot(&state).await;
        assert_eq!(snapshot.default_profile.as_deref(), Some("remote-b"));
        assert_eq!(
            snapshot
                .profiles
                .iter()
                .map(|profile| (profile.name.as_str(), profile.listed))
                .collect::<Vec<_>>(),
            [("empty", false), ("main", true), ("remote-a", false)]
        );
        assert_eq!(snapshot.profiles[1].aliases, ["inside"]);
        assert_eq!(snapshot.profiles[2].aliases, ["remote-b"]);
        assert!(cached_data_healthy(&snapshot, "empty"));
        assert_eq!(
            state
                .instances
                .read()
                .await
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["local"]
        );
        assert_eq!(native_session_ids(&state).await, ["local"]);
        std::fs::write(external.path().join("sessions.json"), b"[]").unwrap();
        assert_eq!(
            cached_snapshot(&state)
                .await
                .sessions
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["local", "outside"]
        );
        std::fs::remove_file(root.join("remote-a")).unwrap();
        std::fs::write(
            external.path().join("groups.json"),
            br#"[{"name":"current","path":"current"}]"#,
        )
        .unwrap();
        let renamed = cached_snapshot(&state).await;
        assert_eq!(
            renamed
                .sessions
                .iter()
                .find(|row| row.id == "outside")
                .unwrap()
                .profile,
            "remote-b"
        );
        let profile = renamed
            .profiles
            .iter()
            .find(|profile| profile.name == "remote-b")
            .unwrap();
        assert_eq!(profile.groups[0].path, "current");
        assert!(cached_data_healthy(&renamed, "remote-b"));
        let replacement = tempfile::tempdir().unwrap();
        std::fs::write(
            replacement.path().join("sessions.json"),
            serde_json::to_vec(&vec![named("replacement", "remote-b")]).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(root.join("remote-b")).unwrap();
        std::os::unix::fs::symlink(replacement.path(), root.join("remote-b")).unwrap();
        let retargeted = cached_snapshot(&state).await;
        assert!(!cached_data_healthy(&retargeted, "remote-b"));
        assert!(retargeted.sessions.iter().any(|row| row.id == "outside"));
        let (loaded, loaded_metadata) =
            crate::server::reload::load_profiles_for_reload(&state.file_watch);
        state.mutation_epoch.store(1, Ordering::SeqCst);
        reload_state_instances_from_disk(
            &state,
            loaded,
            vec![],
            StatusSource::DiskOnly,
            0,
            loaded_metadata,
            Default::default(),
        )
        .await;
        assert!(!cached_data_healthy(
            &cached_snapshot(&state).await,
            "remote-b"
        ));
        async {
            let (loaded, metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            reload_state_instances_from_disk(
                &state,
                loaded,
                vec![],
                StatusSource::DiskOnly,
                1,
                metadata,
                Default::default(),
            )
            .await
        }
        .await;
        let accepted = cached_snapshot(&state).await;
        assert!(cached_data_healthy(&accepted, "remote-b"));
        assert_eq!(
            accepted
                .sessions
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["local", "replacement"]
        );
        std::fs::write(replacement.path().join("sessions.json"), b"not json").unwrap();
        async {
            let (loaded, metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            reload_state_instances_from_disk(
                &state,
                loaded,
                vec![],
                StatusSource::DiskOnly,
                1,
                metadata,
                Default::default(),
            )
            .await
        }
        .await;
        assert!(!cached_data_healthy(
            &cached_snapshot(&state).await,
            "remote-b"
        ));
        std::fs::write(replacement.path().join("sessions.json"), b"[]").unwrap();
        assert!(!cached_data_healthy(
            &cached_snapshot(&state).await,
            "remote-b"
        ));
        async {
            let (loaded, metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            reload_state_instances_from_disk(
                &state,
                loaded,
                vec![],
                StatusSource::DiskOnly,
                1,
                metadata,
                Default::default(),
            )
            .await
        }
        .await;
        assert!(cached_data_healthy(
            &cached_snapshot(&state).await,
            "remote-b"
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn earlier_alias_representatives_preserve_empty_readiness_and_failed_load_latches() {
        use super::super::reload::reload_state_instances_from_disk;
        use super::super::state::StatusSource;
        for unreadable in [false, true] {
            let home = TempHome::new();
            let outside = tempfile::tempdir().unwrap();
            let root = home.app_dir().join("profiles");
            std::fs::create_dir_all(&root).unwrap();
            if unreadable {
                std::fs::write(outside.path().join("sessions.json"), b"not JSON").unwrap();
            }
            std::os::unix::fs::symlink(outside.path(), root.join("outside-z")).unwrap();
            let state = super::super::test_support::build_test_app_state(Vec::new());
            super::super::test_support::accept_runtime_read_cache_for_test(&state).await;
            std::os::unix::fs::symlink(outside.path(), root.join("outside-a")).unwrap();
            let renamed = cached_snapshot(&state).await;
            assert_eq!(
                renamed
                    .profiles
                    .iter()
                    .map(|profile| profile.name.as_str())
                    .collect::<Vec<_>>(),
                ["outside-a"]
            );
            assert_eq!(renamed.profiles[0].aliases, ["outside-z"]);
            assert_eq!(cached_data_healthy(&renamed, "outside-a"), !unreadable);
            assert!(renamed.sessions.is_empty());
            std::fs::write(outside.path().join("sessions.json"), b"[]").unwrap();
            assert_eq!(
                cached_data_healthy(&cached_snapshot(&state).await, "outside-a"),
                !unreadable
            );
            state
                .mutation_epoch
                .store(1, std::sync::atomic::Ordering::SeqCst);
            async {
                let (loaded, metadata) =
                    crate::server::reload::load_profiles_for_reload(&state.file_watch);
                reload_state_instances_from_disk(
                    &state,
                    loaded,
                    vec![],
                    StatusSource::DiskOnly,
                    0,
                    metadata,
                    Default::default(),
                )
                .await
            }
            .await;
            assert_eq!(
                cached_data_healthy(&cached_snapshot(&state).await, "outside-a"),
                !unreadable
            );
            super::super::test_support::accept_runtime_read_cache_for_test(&state).await;
            assert!(cached_data_healthy(
                &cached_snapshot(&state).await,
                "outside-a"
            ));
        }
    }

    async fn socket_pair() -> (ReadSocket, tokio_tungstenite::WebSocketStream<UnixStream>) {
        let (server, peer) = UnixStream::pair().unwrap();
        let server = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server,
            tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let peer = tokio_tungstenite::WebSocketStream::from_raw_socket(
            peer,
            tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        (ReadSocket::Unix(server), peer)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_responses_release_capacity_before_peer_close() {
        async fn response(
            peer: &mut tokio_tungstenite::WebSocketStream<UnixStream>,
        ) -> serde_json::Value {
            let mut snapshot = serde_json::Value::Null;
            for expected in ["hello", "snapshot"] {
                let frame = peer.next().await.unwrap().unwrap();
                let value: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(value["kind"], expected);
                snapshot = value;
            }
            snapshot
        }

        let _home = TempHome::new();
        let state =
            super::super::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.runtime_read_semaphore = Arc::new(tokio::sync::Semaphore::new(1));
            });
        let (first_socket, mut first_peer) = socket_pair().await;
        let first = tokio::spawn(run_read(
            first_socket,
            state.clone(),
            Owner::remote(),
            false,
        ));
        tokio::time::timeout(Duration::from_secs(5), response(&mut first_peer))
            .await
            .unwrap();

        let (second_socket, mut second_peer) = socket_pair().await;
        let second = tokio::spawn(run_read(second_socket, state, Owner::remote(), false));
        let second_response =
            tokio::time::timeout(Duration::from_secs(5), response(&mut second_peer)).await;
        drop(first_peer);
        drop(second_peer);
        tokio::time::timeout(Duration::from_secs(5), async {
            first.await.unwrap();
            second.await.unwrap();
        })
        .await
        .unwrap();
        assert!(
            second_response.is_ok(),
            "an idle close must not block the next read"
        );
    }
}
