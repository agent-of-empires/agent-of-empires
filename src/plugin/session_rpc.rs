//! The session calls a plugin worker may make. The server answers them; the host decides which
//! calls they are and which capability they need, also when no server is wired up.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::acp::control_cache::ControlStateCache;
use crate::plugin::ask_user::AskUser;
use crate::plugin::host_api::{DispatchError, PluginRpcContext, CAP_SESSION_READ};

pub const CAP_ACP_CAPABILITIES_READ: &str = "acp.capabilities.read";
pub const CAP_ACP_CAPABILITIES_PROBE: &str = "acp.capabilities.probe";
pub const CAP_SESSION_CREATE: &str = "session.create";
pub const CAP_SESSION_PROMPT: &str = "session.prompt";
pub const CAP_SESSION_MESSAGE: &str = "session.message";
pub const CAP_SESSION_TRANSCRIPT_READ: &str = "session.transcript.read";
pub const CAP_SESSION_TRANSCRIPT_PROVIDE: &str = "session.transcript.provide";
pub const CAP_SESSION_USAGE_PUBLISH: &str = "session.usage.publish";

/// What the plugin host needs from whoever owns the sessions.
pub trait SessionRpc: Send + Sync {
    /// Answers one call for which `handles` is true, capability check included.
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a PluginRpcContext,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, DispatchError>>;

    /// Why sessions failed to start, for the host's own session reads.
    fn start_errors(&self) -> Arc<ControlStateCache>;

    /// The plugin's worker is gone, so no session it was reviving will report a status again.
    fn worker_stopped<'a>(&'a self, plugin_id: &'a str) -> BoxFuture<'a, ()>;

    /// Who answers a worker's `mcp.call.confirm`: the calling session's user.
    fn ask_user(&self) -> &dyn AskUser;
}

/// Whether `method` is a session call.
pub(crate) fn handles(method: &str) -> bool {
    required_capability(method).is_some()
}

/// The base capability a session call requires, so the host refuses it the same way whether or
/// not the server is wired up.
pub(crate) fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "acp.capabilities.get" => Some(CAP_ACP_CAPABILITIES_READ),
        "acp.capabilities.probe" => Some(CAP_ACP_CAPABILITIES_PROBE),
        "sessions.status.list" => Some(CAP_SESSION_READ),
        "sessions.reach.check" => Some(CAP_SESSION_READ),
        "sessions.create" => Some(CAP_SESSION_CREATE),
        "sessions.turn.send" => Some(CAP_SESSION_PROMPT),
        "sessions.message.send" => Some(CAP_SESSION_MESSAGE),
        "sessions.last_turn.get" => Some(CAP_SESSION_TRANSCRIPT_READ),
        "sessions.transcript.append" => Some(CAP_SESSION_TRANSCRIPT_PROVIDE),
        "sessions.usage.publish" => Some(CAP_SESSION_USAGE_PUBLISH),
        _ => None,
    }
}
