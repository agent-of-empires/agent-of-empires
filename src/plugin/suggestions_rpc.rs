//! Suggestions calls a plugin worker may make. The server answers them; the
//! host decides which calls they are and which capability they need, also when
//! no server is wired up.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::plugin::host_api::{DispatchError, PluginRpcContext};

pub const CAP_SUGGESTIONS_READ: &str = "suggestions.read";
pub const CAP_SUGGESTIONS_WRITE: &str = "suggestions.write";

/// What the plugin host needs from the server to answer suggestions calls.
pub trait SuggestionsRpc: Send + Sync {
    /// Answers one call for which [`handles`] is true, capability check included.
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a PluginRpcContext,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, DispatchError>>;
}

/// Whether `method` is a suggestions call.
pub fn handles(method: &str) -> bool {
    required_capability(method).is_some()
}

/// The capability a suggestions call requires, so the host refuses it the same
/// way whether or not the server is wired up.
pub fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "suggestions.get" | "suggestions.projects" | "suggestions.prepare" => {
            Some(CAP_SUGGESTIONS_READ)
        }
        "suggestions.refresh"
        | "suggestions.checks.run"
        | "suggestions.fix"
        | "suggestions.dismiss"
        | "suggestions.restore"
        | "suggestions.source.set"
        | "suggestions.prefs.set"
        | "suggestions.preset.set"
        | "suggestions.preset.reset"
        | "suggestions.mapping.set"
        | "suggestions.mapping.delete"
        | "suggestions.start" => Some(CAP_SUGGESTIONS_WRITE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_start_set_is_not_a_handled_method() {
        assert!(!handles("suggestions.auto_start.set"));
        assert!(required_capability("suggestions.auto_start.set").is_none());
    }
}
