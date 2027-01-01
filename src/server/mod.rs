//! The daemon.

pub(crate) mod access;
pub(crate) mod access_requests;
#[cfg(test)]
mod acp_client_tests;
pub(crate) mod acp_events;
pub mod acp_reconciler;
pub(crate) mod acp_sandbox;
#[cfg(all(test, unix))]
mod acp_sandbox_switch_tests;
pub mod acp_ws;
pub(crate) mod alias_io;
pub mod api;
#[cfg(feature = "web")]
pub(crate) mod assets;
pub(crate) mod attach_project;
pub mod auth;
mod body_drain;
pub mod callback;
pub(crate) mod conversation_summary;
pub(crate) mod create_progress;
pub(crate) mod device_code;
pub(crate) mod disk_watch;
pub mod exposure_auth;
pub(crate) mod idle_reap;
pub(crate) mod ingress;
pub(crate) mod ip_discovery;
pub mod lifecycle_feed;
pub mod live_ws;
pub mod login;
mod mcp;
pub mod mcp_auth;
pub(crate) mod mcp_oauth_proxy;
mod mcp_plugins;
pub mod mcp_probe;
mod orphan_session_cleanup;
mod pane;
pub mod passkeys;
pub(crate) mod peer;
pub(crate) mod plugin_mcp_socket;
pub(crate) mod plugin_prompts;
pub(crate) mod plugin_push;
pub mod plugin_session_api;
pub mod plugin_status;
pub mod principal;
#[cfg(test)]
mod publication_recovery_tests;
pub mod push;
pub mod push_expo;
pub mod push_send;
pub mod rate_limit;
pub(crate) mod reload;
pub(crate) mod router;
pub(crate) mod runtime;
pub(crate) mod runtime_ws;
pub(crate) mod sandbox_login;
pub(crate) mod serve_snapshot;
pub(crate) mod session_identity;
pub(crate) mod session_service;
pub(crate) mod session_spawn;
pub(crate) mod session_status_ws;
pub(crate) mod session_store;
pub(crate) mod sleep_inhibit;
pub(crate) mod smart_rename;
pub(crate) mod sound_cues;
pub(crate) mod speech;
pub(crate) mod startup;
pub(crate) mod startup_recovery;
pub(crate) mod state;
pub(crate) mod status_poll;
pub(crate) mod structured_repair;
mod systemd_reconcile;
#[cfg(test)]
mod test_helpers;
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub mod test_support;
pub mod tunnel;
pub(crate) mod unused;
pub(crate) mod voice;

#[cfg(test)]
#[path = "../acp/background_agent_server_tests.rs"]
pub(crate) mod background_agent_server_tests;
#[cfg(test)]
#[path = "../acp/acp_client/client_server_tests.rs"]
pub(crate) mod client_server_tests;
#[cfg(test)]
#[path = "../acp/acp_client/connection/connection_server_tests.rs"]
pub(crate) mod connection_server_tests;
#[cfg(test)]
#[path = "../acp/acp_client/control_server_tests.rs"]
pub(crate) mod control_server_tests;
#[cfg(test)]
#[path = "../acp/supervisor/drain_server_tests.rs"]
pub(crate) mod drain_server_tests;
#[cfg(test)]
#[path = "../acp/supervisor/launch_server_tests.rs"]
pub(crate) mod launch_server_tests;
#[cfg(test)]
#[path = "../../tests/integration/common/managed.rs"]
pub(crate) mod managed;
#[cfg(test)]
#[path = "../acp/acp_client/recovery_tests.rs"]
pub(crate) mod recovery_tests;
#[cfg(test)]
#[path = "../acp/supervisor/requests_server_tests.rs"]
pub(crate) mod requests_server_tests;
#[cfg(test)]
#[path = "../acp/acp_client/connection/reset_server_tests.rs"]
pub(crate) mod reset_server_tests;
#[cfg(test)]
#[path = "../process/runner/runner_server_tests.rs"]
pub(crate) mod runner_server_tests;
#[cfg(test)]
#[path = "../acp/state_server_tests.rs"]
pub(crate) mod state_server_tests;
#[cfg(test)]
#[path = "../acp/event_store/store_server_tests.rs"]
pub(crate) mod store_server_tests;
#[cfg(test)]
#[path = "../acp/task_transcript_server_tests.rs"]
pub(crate) mod task_transcript_server_tests;
#[cfg(test)]
#[path = "../acp/supervisor/teardown_server_tests.rs"]
pub(crate) mod teardown_server_tests;
#[cfg(test)]
#[path = "../acp/workflow_journal_server_tests.rs"]
pub(crate) mod workflow_journal_server_tests;

/// Re-export of the broadcast frame defined in `crate::acp::protocol`, kept under
/// `crate::server::` so existing supervisor/WS call sites keep resolving without churn.
pub use crate::acp::protocol::AcpBroadcastFrame;
pub(crate) use crate::session::mcp::daemon_endpoint;
pub use crate::session::mcp::session_credential;
use crate::util::secure_store;
pub(crate) use access::{is_untrusted_ip_literal, is_wildcard_bind, norm_host};
#[cfg(feature = "web")]
pub use assets::web_build_id;

/// No dashboard is embedded, so there is no bundle identity to report.
#[cfg(not(feature = "web"))]
pub fn web_build_id() -> Option<&'static str> {
    None
}
use crate::daemon::access_token as token;
pub(crate) use disk_watch::{
    add_profile_disk_watch, remove_profile_disk_watch, rename_profile_disk_watch,
};
pub use ip_discovery::{classify_host, discover_tagged_ips, local_published_hosts, IpKind};
pub use serve_snapshot::{FormFactorCounters, StructuredTelemetryCounters};
pub(crate) use sleep_inhibit::{
    SLEEP_INHIBIT_SNAPSHOT_ENABLED, SLEEP_INHIBIT_SNAPSHOT_SLOT_PRESENT,
};
pub(crate) use startup::resolve_auth_mode;
pub(crate) use startup::{start_server, ServerConfig};
pub use state::{AppState, CleanupDefaultsCache};
pub use token::TokenManager;
pub(crate) use token::{generate_token, TOKEN_REUSE_MAX_AGE};
