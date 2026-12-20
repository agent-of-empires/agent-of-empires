//! Everything the `server`, `tui` and `cli` modules of the root crate build on.
//!
//! The manifest is `aoe-core/Cargo.toml`; nothing here may use the root crate.

#![deny(rustdoc::private_intra_doc_links)]
#![deny(rustdoc::broken_intra_doc_links)]

pub mod acp;
pub mod agents;
pub mod build_info;
pub mod containers;
pub mod daemon;
pub mod events;
pub mod file_watch;
pub mod git;
pub mod github;
pub mod hooks;
pub mod json_probe;
pub mod logging;
pub mod mcp_oauth;
pub mod migrations;
pub mod plugin;
pub mod process;
pub mod runtime_work;
pub mod session;
pub mod sound;
pub mod status_hooks;
pub mod task_util;
pub mod telemetry;
pub mod terminal;
/// Machine-state dump a test prints when it panics.
#[cfg(any(test, debug_assertions))]
pub mod test_diag;
/// Shared exclusion for the participating server/session environment guards.
#[cfg(any(test, debug_assertions))]
pub mod test_env_lock;
#[doc(hidden)]
pub mod test_mode;
#[cfg(all(test, unix))]
#[path = "process/test_pty.rs"]
mod test_pty;
#[doc(hidden)]
pub mod test_require;
pub mod theme;
pub use aoe_daemon_client::time;
pub mod tips;
pub mod tmux;
pub mod update;
pub mod util;
pub mod yaml;
