//! End-to-end tests for Agent of Empires.
//!
//! These tests exercise the full `aoe` binary -- both TUI mode (via tmux) and
//! CLI subcommands (via subprocess). They catch startup failures, rendering
//! bugs, config resolution errors, and full-flow regressions that unit and
//! integration tests miss.
//!
//! # Running
//!
//! ```sh
//! cargo test --features e2e-tests --test e2e              # run all e2e tests
//! cargo test --features e2e-tests --test e2e -- --nocapture  # with screen dumps on failure
//! ```
//!
//! TUI tests require tmux and are skipped automatically if it is not installed.
//! Docker-dependent tests are `#[ignore]` and require a running Docker daemon.

mod harness;

mod acp_boot_checkpoints;
mod acp_live_e2e;
mod add_project_cli;
mod archive_restore;
mod archive_structured;
mod autostart;
mod claude_shared_project_correlation_e2e;
mod cli;
mod cli_session_id_capture;
mod clipboard;
mod custom_order_tui;
mod daemon_config;
mod diagnostics_strip;
mod errors;
mod fake_agent;
mod filewatch_config_malformed;
mod filewatch_config_profile_switch;
mod filewatch_tui_dynamic_profile;
mod filewatch_tui_reload;
mod force_remove_tmux_teardown_e2e;
mod fork_cli;
mod fork_structured_e2e;
mod hermes_shared_project_correlation_e2e;
mod hide_stopped;
mod ignore_direct_input;
mod kiro_launch;
mod live_send_paste_e2e;
mod live_send_unknown_status_e2e;
mod live_takeover;
mod live_terminal_swap_e2e;
mod live_vt_revocation_e2e;
mod logs;
mod mcp_config;
mod new_session;
mod omp_fork_e2e;
mod opencode_preassign_no_runtime_panic;
mod opencode_store_fork;
mod permission_response_e2e;
mod pi_fork_e2e;
mod pinned_session_id_e2e;
mod plugin_command_executor_e2e;
mod plugins;
mod preview_hyperlink_e2e;
mod profile_lazy_creation;
mod profile_picker;
mod project_registry;
mod purge_restore_race;
mod read_only_native_admission;
mod remote_home_e2e;
#[cfg(target_os = "linux")]
mod remove_structured_runner;
mod restart_structured;
mod resume_fallback;
mod sandbox;
mod send_structured_e2e;
mod serve;
mod serve_lock;
mod session_wait;
mod settings;
mod skills_tui;
mod stacked_list_resize;
mod stop_confirm;
#[cfg(target_os = "linux")]
mod systemd_scope;
mod tool_sessions;
mod tui_daemon_sidebar_e2e;
mod unified_view;
mod update_command;
mod welcome;
