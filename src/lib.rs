//! Agent of Empires library: the Daemon, the TUI and the CLI, on top of `aoe-core`.

#![deny(rustdoc::private_intra_doc_links)]
#![deny(rustdoc::broken_intra_doc_links)]

pub mod cli;
pub mod server;
#[cfg(all(test, unix))]
#[path = "process/test_pty.rs"]
mod test_pty;
pub mod tui;

pub use aoe_core::{
    acp, agents, build_info, containers, daemon, events, file_watch, git, github, hooks,
    json_probe, logging, mcp_oauth, migrations, plugin, process, runtime_work, session, sound,
    status_hooks, task_util, telemetry, terminal, test_mode, test_require, theme, time, tips, tmux,
    update, util, yaml,
};
#[cfg(debug_assertions)]
pub use aoe_core::{test_diag, test_env_lock};

/// Tells core what this build ships. Call it before anything loads the plugin registry.
pub fn register_builtins() {
    #[cfg(feature = "web")]
    plugin::registry::register_web();
}

/// Core is a normal dependency of this crate's tests, so it cannot see that it is under test.
#[cfg(test)]
#[ctor::ctor(unsafe)]
fn set_up_tests() {
    test_mode::enable();
    register_builtins();
}
