//! Host-initiated calls to a plugin worker's declared `provider.<name>` methods.

use std::time::Duration;

use aoe_plugin_api::{PluginManifest, ProviderCall, PROVIDER_CALL_METHOD_PREFIX};
use serde_json::Value;

use crate::daemon::ApiErrorCode;
use crate::plugin::native_data;
use crate::plugin::worker_call::{WorkerCall, LAUNCH_WAIT, START_WAIT};
use crate::plugin::worker_requests::{WorkerRef, WorkerRequestError};

#[derive(Debug)]
pub enum ProviderCallError {
    /// No enabled, granted plugin has this id.
    NotActive,
    /// The active manifest does not declare this call.
    Undeclared,
    RequestTooLarge,
    ResponseTooLarge,
    /// The reply to a search has no `results` list.
    MissingResults,
    Worker(WorkerRequestError),
}

impl std::fmt::Display for ProviderCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotActive => f.write_str("plugin is not active"),
            Self::Undeclared => f.write_str("plugin does not declare this provider call"),
            Self::RequestTooLarge => f.write_str("request params exceed the call's max_bytes"),
            Self::ResponseTooLarge => f.write_str("worker reply exceeds the call's max_bytes"),
            Self::MissingResults => f.write_str("worker reply has no results list"),
            Self::Worker(e) => e.fmt(f),
        }
    }
}

impl ProviderCallError {
    pub fn api_code(&self) -> ApiErrorCode {
        match self {
            Self::NotActive => ApiErrorCode::ProviderPluginInactive,
            Self::Undeclared => ApiErrorCode::ProviderCallUndeclared,
            Self::RequestTooLarge => ApiErrorCode::ProviderRequestTooLarge,
            Self::ResponseTooLarge => ApiErrorCode::ProviderResponseTooLarge,
            Self::Worker(WorkerRequestError::NoWorker) => ApiErrorCode::ProviderNoWorker,
            Self::Worker(WorkerRequestError::Timeout | WorkerRequestError::AdmissionTimeout) => {
                ApiErrorCode::ProviderTimeout
            }
            Self::Worker(WorkerRequestError::WorkerGone) => ApiErrorCode::ProviderWorkerGone,
            Self::Worker(WorkerRequestError::Superseded | WorkerRequestError::ContextGone) => {
                ApiErrorCode::ProviderSuperseded
            }
            Self::Worker(WorkerRequestError::MethodNotFound) => {
                ApiErrorCode::ProviderMethodNotFound
            }
            Self::MissingResults | Self::Worker(WorkerRequestError::Rejected) => {
                ApiErrorCode::ProviderRejected
            }
            Self::Worker(WorkerRequestError::QueueFull) => ApiErrorCode::ProviderQueueFull,
        }
    }
}

/// Calls `provider.<name>` on the active plugin `plugin_id`, found in the registry.
pub async fn call_active(
    caller: &dyn WorkerCall,
    plugin_id: &str,
    name: &str,
    params: Value,
) -> Result<Value, ProviderCallError> {
    let registry = crate::plugin::registry();
    let active = registry
        .active()
        .find(|p| p.id() == plugin_id)
        .map(|p| (&p.manifest, p.manifest_hash.as_str()));
    call(caller, plugin_id, active, name, params).await
}

/// `active` is the plugin's manifest and hash when it is enabled and granted. The host builds
/// the method, timeout and size cap from the declaration; the caller supplies only the name and
/// params. The worker's stdout reader is unbounded by design (honest-worker model), so the
/// reply cap is checked after the read.
pub async fn call(
    caller: &dyn WorkerCall,
    plugin_id: &str,
    active: Option<(&PluginManifest, &str)>,
    name: &str,
    params: Value,
) -> Result<Value, ProviderCallError> {
    let (manifest, manifest_hash) = active.ok_or(ProviderCallError::NotActive)?;
    let decl = manifest
        .provider_calls
        .iter()
        .find(|c| c.name == name)
        .ok_or(ProviderCallError::Undeclared)?;
    let worker = WorkerRef {
        plugin_id,
        manifest_hash,
    };
    dispatch(caller, worker, decl, params).await
}

/// Sends `decl`'s request to the worker and holds both sides to its limits.
pub(super) async fn dispatch(
    caller: &dyn WorkerCall,
    worker: WorkerRef<'_>,
    decl: &ProviderCall,
    params: Value,
) -> Result<Value, ProviderCallError> {
    if serialized_len(&params) > decl.max_bytes {
        return Err(ProviderCallError::RequestTooLarge);
    }
    let method = format!("{PROVIDER_CALL_METHOD_PREFIX}{}", decl.name);
    let declared_timeout = Duration::from_millis(decl.timeout_ms);
    let (start_wait, timeout) = match decl.name.as_str() {
        native_data::LIST_MCP => (START_WAIT, declared_timeout.min(LAUNCH_WAIT)),
        native_data::LIST_SESSIONS => (START_WAIT, declared_timeout),
        _ => (declared_timeout, declared_timeout),
    };
    let ticket = caller.new_ticket();
    let reply = caller
        .call_as(&ticket, worker, &method, params, start_wait, timeout)
        .await
        .map_err(ProviderCallError::Worker)?;
    if serialized_len(&reply) > decl.max_bytes {
        return Err(ProviderCallError::ResponseTooLarge);
    }
    Ok(reply)
}

fn serialized_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::plugin::worker_requests::CallTicket;
    use futures_util::future::BoxFuture;
    use serde_json::json;
    use std::sync::Mutex;

    pub type Reply = Result<Value, WorkerRequestError>;

    pub struct Fake {
        reply: Mutex<Option<Reply>>,
        pub calls: Mutex<Vec<(String, String, String, Value, Duration)>>,
        start_wait: Mutex<Option<Duration>>,
    }

    impl Fake {
        pub fn replying(reply: Reply) -> Self {
            Self {
                reply: Mutex::new(Some(reply)),
                calls: Mutex::default(),
                start_wait: Mutex::default(),
            }
        }
    }

    impl WorkerCall for Fake {
        fn call<'a>(
            &'a self,
            _: WorkerRef<'a>,
            _: &'a str,
            _: Value,
            _: Duration,
        ) -> BoxFuture<'a, Reply> {
            unreachable!()
        }

        fn new_ticket(&self) -> CallTicket {
            CallTicket::new("h-1".into())
        }

        fn call_as<'a>(
            &'a self,
            _: &'a CallTicket,
            worker: WorkerRef<'a>,
            method: &'a str,
            params: Value,
            start_wait: Duration,
            timeout: Duration,
        ) -> BoxFuture<'a, Reply> {
            *self.start_wait.lock().unwrap() = Some(start_wait);
            self.calls.lock().unwrap().push((
                worker.plugin_id.into(),
                worker.manifest_hash.into(),
                method.into(),
                params,
                timeout,
            ));
            let reply = self.reply.lock().unwrap().take().expect("one call");
            Box::pin(async move { reply })
        }

        fn notify_sent<'a>(
            &'a self,
            _: &'a CallTicket,
            _: &'a str,
            _: Value,
        ) -> BoxFuture<'a, bool> {
            unreachable!()
        }

        fn report_failure(&self, _: &str, _: &str) {
            unreachable!()
        }

        fn report_serve_failure(&self, _: &str, _: &str) {
            unreachable!()
        }

        fn report_serve_notice(&self, _: &str, _: &str) {
            unreachable!()
        }
    }

    fn manifest() -> PluginManifest {
        PluginManifest::from_toml_str(
            "id = \"acme.p\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 30\n\
             capabilities = [\"runtime.worker\"]\n\n\
             [runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n\
             [[provider_calls]]\nname = \"status\"\ntimeout_ms = 1234\nmax_bytes = 16\n\
             [[provider_calls]]\nname = \"mcp.list_native\"\ntimeout_ms = 60000\n",
        )
        .unwrap()
    }

    async fn run(
        fake: &Fake,
        active: bool,
        name: &str,
        params: Value,
    ) -> Result<Value, ProviderCallError> {
        let m = manifest();
        call(
            fake,
            "acme.p",
            active.then_some((&m, "sha256:h")),
            name,
            params,
        )
        .await
    }

    #[tokio::test]
    async fn dispatches_the_declared_method_with_the_declared_timeout() {
        let fake = Fake::replying(Ok(json!({"ok": 1})));
        let out = run(&fake, true, "status", json!({"a": 1})).await.unwrap();
        assert_eq!(out, json!({"ok": 1}));
        let calls = fake.calls.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            [(
                "acme.p".to_string(),
                "sha256:h".to_string(),
                "provider.status".to_string(),
                json!({"a": 1}),
                Duration::from_millis(1234)
            )]
        );
    }

    #[tokio::test]
    async fn a_native_mcp_list_cannot_hold_a_launch_for_its_declared_timeout() {
        let declared = Duration::from_millis(1234);
        for (name, start_wait, timeout) in [
            ("status", declared, declared),
            (native_data::LIST_MCP, START_WAIT, LAUNCH_WAIT),
        ] {
            let fake = Fake::replying(Ok(json!({})));
            run(&fake, true, name, json!({})).await.unwrap();
            assert_eq!(*fake.start_wait.lock().unwrap(), Some(start_wait), "{name}");
            assert_eq!(fake.calls.lock().unwrap()[0].4, timeout, "{name}");
        }
    }

    #[tokio::test]
    async fn refused_calls_never_reach_the_worker() {
        let cases = [
            (false, "status", json!({})),
            (true, "other", json!({})),
            (true, "status", json!({"padding": "xxxxxxxxxxxxxxxxxxxx"})),
        ];
        let mut errors = Vec::new();
        for (active, name, params) in cases {
            let fake = Fake::replying(Ok(json!(null)));
            errors.push(run(&fake, active, name, params).await.unwrap_err());
            assert!(fake.calls.lock().unwrap().is_empty());
        }
        assert!(matches!(errors[0], ProviderCallError::NotActive));
        assert!(matches!(errors[1], ProviderCallError::Undeclared));
        assert!(matches!(errors[2], ProviderCallError::RequestTooLarge));
    }
}
