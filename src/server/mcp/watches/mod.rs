//! `watch_sessions`, `unwatch_sessions` and `list_watches`: a session asks to be woken with a
//! prompt when other sessions enter a status.

mod delivery;
mod engine;
mod logic;
mod store;

pub(crate) use engine::spawn;

use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::CallToolResult;
use rmcp::service::{RequestContext, RoleServer};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use self::store::{NewWatch, WatchError};
use super::reach::reach_for;
use super::wait::WireStatus;
use super::{caller_session_id, read_only_refusal, tool_error, McpServer};
use crate::session::status_watch::{FireMode, StatusWatch};
use crate::session::Instance;

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WireFire {
    #[default]
    Every,
    Each,
    First,
}

impl From<WireFire> for FireMode {
    fn from(fire: WireFire) -> Self {
        match fire {
            WireFire::Every => Self::Every,
            WireFire::Each => Self::Each,
            WireFire::First => Self::First,
        }
    }
}

impl From<FireMode> for WireFire {
    fn from(fire: FireMode) -> Self {
        match fire {
            FireMode::Every => Self::Every,
            FireMode::Each => Self::Each,
            FireMode::First => Self::First,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct WatchSessionsParams {
    /// The sessions to watch, at most 50, each within this session's reach.
    session_ids: Vec<String>,
    /// Wake this session when a target enters any of these: `Running`, `Waiting`, `Idle`,
    /// `Error`, `Stopped` or `Starting`.
    statuses: Vec<WireStatus>,
    /// `every` (default) fires on each matching transition until `unwatch_sessions`; `each`
    /// fires once per target, then the watch ends; `first` fires on the first matching
    /// transition of any target, then the watch ends.
    #[serde(default)]
    fire: WireFire,
    /// Also fire at once for a target already in a watched status. Default false.
    #[serde(default)]
    fire_if_already: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct UnwatchParams {
    watch_id: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TargetInfo {
    session_id: String,
    title: String,
    status: WireStatus,
    /// Whether this target has already fired the watch.
    fired: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct WatchInfo {
    watch_id: u64,
    statuses: Vec<WireStatus>,
    fire: WireFire,
    targets: Vec<TargetInfo>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct WatchList {
    watches: Vec<WatchInfo>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Unwatched {
    removed: bool,
}

fn info_of(instances: &[Instance], watch: &StatusWatch) -> WatchInfo {
    WatchInfo {
        watch_id: watch.id,
        statuses: watch.statuses.iter().map(|s| (*s).into()).collect(),
        fire: watch.fire.into(),
        targets: watch
            .targets
            .iter()
            .filter_map(|t| {
                let inst = instances.iter().find(|i| i.id == t.session_id)?;
                Some(TargetInfo {
                    session_id: inst.id.clone(),
                    title: inst.title.clone(),
                    status: inst.status.into(),
                    fired: t.fired,
                })
            })
            .collect(),
    }
}

fn refusal(error: WatchError) -> CallToolResult {
    match error {
        WatchError::InvalidRequest(message) => tool_error("invalid_request", message),
        WatchError::OutOfScope => tool_error(
            "out_of_scope",
            "`session_ids` names a session outside what this session's access level reaches, whether or not it exists.",
        ),
        WatchError::NotFound => tool_error("not_found", "This session has no such watch."),
        WatchError::LimitReached => tool_error(
            "limit_reached",
            format!(
                "A session may hold at most {} watches; remove one with `unwatch_sessions`.",
                StatusWatch::MAX_PER_WATCHER
            ),
        ),
        WatchError::Persist => tool_error("update_failed", "The watch could not be saved."),
    }
}

fn calling_session(context: &RequestContext<RoleServer>) -> Result<String, Box<CallToolResult>> {
    caller_session_id(context).ok_or_else(|| {
        Box::new(tool_error(
            "invalid_request",
            "Watches belong to a calling session; this credential has none.",
        ))
    })
}

#[rmcp::tool_router(router = watches_router, vis = "pub(super)")]
impl McpServer {
    #[rmcp::tool(
        description = "Get woken with a prompt when other sessions enter a status, so a \
            parent notices a stuck child without polling. `session_ids` lists up to 50 sessions \
            within this session's reach; `statuses` lists what to watch for (`Running`, \
            `Waiting`, `Idle`, `Error`, `Stopped`, `Starting`). The prompt names the watch, the \
            session and its new status, and is queued if this session is busy; a stopped \
            session is started by it. `fire`: `every` (default) until `unwatch_sessions`, \
            `each` once per target then the watch ends, `first` once for the first matching \
            target then the watch ends. `fire_if_already` also fires for a target already in a \
            watched status. Watches survive a daemon restart and end when a target is trashed, \
            archived, deleted or leaves this session's reach. Returns `watch_id` and each \
            target's current status. If any session is out of reach nothing is registered."
    )]
    async fn watch_sessions(
        &self,
        Parameters(params): Parameters<WatchSessionsParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<WatchInfo>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let caller = calling_session(&context).map_err(|e| *e)?;
        let reach = reach_for(&self.state, &caller).await;
        let fire_if_already = params.fire_if_already;
        let watch = store::register(
            &self.state,
            &reach,
            NewWatch {
                targets: params.session_ids,
                statuses: params.statuses.into_iter().map(Into::into).collect(),
                fire: params.fire.into(),
                fire_if_already,
            },
        )
        .await
        .map_err(refusal)?;
        if fire_if_already {
            engine::resync_one(&self.state, &caller).await;
        }
        let instances = self.state.instances.read().await;
        Ok(Json(info_of(&instances, &watch)))
    }

    #[rmcp::tool(
        description = "Remove one of this session's watches by the `watch_id` `watch_sessions` \
            returned. A watch that ended on its own is already gone."
    )]
    async fn unwatch_sessions(
        &self,
        Parameters(params): Parameters<UnwatchParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<Unwatched>, CallToolResult> {
        if let Some(refusal) = read_only_refusal(&self.state) {
            return Err(refusal);
        }
        let caller = calling_session(&context).map_err(|e| *e)?;
        store::unregister(&self.state, &caller, params.watch_id)
            .await
            .map_err(refusal)?;
        Ok(Json(Unwatched { removed: true }))
    }

    #[rmcp::tool(
        description = "List this session's own watches with their statuses, fire mode and \
            targets with their current status and whether each already fired."
    )]
    async fn list_watches(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<WatchList>, CallToolResult> {
        let caller = calling_session(&context).map_err(|e| *e)?;
        engine::resync_one(&self.state, &caller).await;
        let watches = store::list(&self.state, &caller).await;
        let instances = self.state.instances.read().await;
        Ok(Json(WatchList {
            watches: watches.iter().map(|w| info_of(&instances, w)).collect(),
        }))
    }
}
