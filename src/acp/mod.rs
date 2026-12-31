//! Acp: native rendering of structured agent state via ACP.

#![deny(clippy::allow_attributes_without_reason)]

pub mod acp_client;
pub mod adapter_lock;
pub mod adapters;
pub mod agent_compat;
pub mod agent_policy;
pub mod agent_profiles;
pub mod agent_registry;
pub mod aoe_meta;
pub mod approvals;
pub mod background_agent;
pub mod capability_probe;
pub mod client;
pub mod command_lookup;
pub mod context_primer;
pub mod control_cache;
pub mod control_protocol;
pub mod dispatch;
pub mod elicitations;
pub mod establishment;
pub mod event_sender;
pub mod event_store;
pub mod fs_handler;
pub mod install_hints;
pub mod launch_env;
pub mod mcp_config;
pub mod mcp_oauth_inject;
pub mod mcp_rewrite;
pub mod mcp_stamp;
pub mod node;
pub mod operation_effect;
/// Recall cache of per-agent ACP config options, consumed by the dashboard's
/// defaults page.
pub mod option_catalog;
pub mod permissions;
pub mod protocol;
pub mod prune;
pub mod quickstart;
pub mod resolved_agent;
pub mod retained;
pub mod runner_lifecycle;
pub mod session_listing;
pub mod session_paths;
pub mod session_tee;
pub mod startup_claim;
pub mod state;
pub mod supervisor;
pub mod task_transcript;
pub mod terminal_handler;
pub mod transcript;
pub mod transcript_rung;
pub mod version_probe;
pub mod workflow_journal;

pub use agent_registry::{
    display_name_for, inherited_acp_base, pick_acp_agent_name, pinned_model_for_tool,
    runs_always_yolo, AgentRegistry, AgentSpec,
};
pub use approvals::{Approval, ApprovalDecision, Nonce};
pub use state::{AcpState, Event};
