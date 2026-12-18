//! Seam for `mcp.call.confirm`: the host asks the calling session's user through the Daemon.

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::plugin::host_api::DispatchError;

pub(crate) trait AskUser: Send + Sync {
    /// Opens a prompt on the worker's open call named in `params` and waits for the answer.
    /// `held` says whether a request id is still one this worker instance received.
    fn confirm<'a>(
        &'a self,
        plugin: &'a str,
        held: &'a (dyn Fn(&str) -> bool + Send + Sync),
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, DispatchError>>;
}
