//! Session CRUD, ensure-* lifecycle endpoints, and per-file diff handlers.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::daemon::{AttachProjectBody, RenameSessionBody, SetWorktreeNameBody};
use crate::daemon::{
    CleanupDefaults, ContextResumeAvailability, ContextResumeIndeterminateReason,
    ContextResumeUnavailableReason, CreateSessionBody, DeleteSessionBody, ListSessionsQuery,
    PendingApproval, PlanSummary, PurgeOutcome, ReclaimOwnershipBody, SessionResponse,
    SessionSuggestion, SubagentSummary, TrashSessionBody, Tristate, UpdateArchiveBody,
    UpdateDiffBaseBody, UpdateGroupBody, UpdateHiddenBody, UpdateIgnoredBody, UpdateMcpAccessBody,
    UpdateNotificationsBody, UpdatePinBody, UpdateSnoozeBody, UpdateUnreadBody,
    WorkspaceRepoSummary,
};
use aoe_daemon_client::ResolveAccessRequestBody;

use crate::git::error::GitError;
use crate::session::config::SessionConfig;
use crate::session::{
    duplicate_session_error, is_duplicate_session, Instance, LifecycleOperation, Status, Storage,
    TerminalContextResume,
};

use super::validate_no_shell_injection;
use super::AppState;
use super::{api_error, bare_not_found, session_not_found, validate_display_label};

mod archive_unused;
mod artifacts;
mod attachments;
mod cli_create;
mod create;
mod delete;
mod diff;
mod ensure;
mod file_edit;
mod file_tree;
mod import;
mod lifecycle;
mod list;
mod maintenance;
mod model;
mod rename;
mod restart_all;
mod resume_target;
mod search;
mod send;
mod surfaces;
mod update;
mod worktree_cleanup;

pub(crate) use archive_unused::archive_unused;
pub use archive_unused::archive_unused_sessions;
pub use artifacts::*;
pub use attachments::{attach_surface, detach_surface, list_surface_attachments};
pub(crate) use cli_create::{
    custom_agent_named_retired, default_sandbox, resolve_cli_parent, resolve_offer_tool,
    unknown_agent_message,
};
pub use create::*;
pub use delete::*;
pub use diff::*;
pub use ensure::*;
pub use file_edit::*;
pub use file_tree::*;
pub(in crate::server) use import::ImportPlan;
pub use import::{apply_session_import, launch_session_import, plan_session_import};
pub(crate) use lifecycle::recovery_restart;
pub use lifecycle::*;
pub use list::*;
pub(super) use maintenance::local_caller;
pub(crate) use model::overlay_hidden;
#[cfg(test)]
pub(crate) use model::session_response_from_instance;
pub(crate) use model::SessionCfgStore;
use model::*;
pub use rename::*;
pub use restart_all::restart_all_sessions;
pub use resume_target::set_resume_target;
#[cfg(test)]
pub(crate) use resume_target::set_session_id_for_test;
pub use search::*;
pub use send::*;
pub use surfaces::*;
pub(crate) use update::commit_profile_update;
pub use update::*;
pub(in crate::server) use worktree_cleanup::CleanupPlan;
pub use worktree_cleanup::{apply_worktree_cleanup, plan_worktree_cleanup};

/// Shell-metacharacter gate for the free-form spawn fields a client can set
/// on a session, shared by the create and restart routes so the two cannot
/// drift.
///
/// `command_override` is deliberately absent: it is an `argv[0]` program path
/// rather than shell input, and the create route gates it on the agent
/// registry and the ACP identity check instead (#7), never on metacharacters.
pub(super) fn validate_shell_fields(checks: &[(&str, &str)]) -> Result<(), String> {
    checks
        .iter()
        .find_map(|(value, name)| validate_no_shell_injection(value, name).err())
        .map_or(Ok(()), Err)
}

#[cfg(test)]
pub(crate) mod tests;
