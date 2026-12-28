//! The session facts every read surface (CLI, runtime wire, REST) shares.
//!
//! Borrowed and typed so each surface formats timestamps and names fields to
//! its own contract without a second derivation from the `Instance`.

use crate::time::Timestamp;

use super::{Instance, SessionBucket, Status, WorkspaceRepo, WorktreeInfo};

pub struct SessionProjection<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub project_path: &'a str,
    pub group_path: &'a str,
    pub tool: &'a str,
    pub command: &'a str,
    /// Supplied by the caller: a store listing names its own profile, which can
    /// differ from the row's `source_profile`.
    pub profile: &'a str,
    pub status: Status,
    pub bucket: SessionBucket,
    pub created_at: Timestamp,
    pub last_accessed_at: Option<Timestamp>,
    pub idle_entered_at: Option<Timestamp>,
    pub last_idle_at: Option<Timestamp>,
    pub last_error: Option<&'a str>,
    pub last_error_evidence: Option<super::OperationErrorEvidence>,
    pub archived_at: Option<Timestamp>,
    pub ignored_at: Option<Timestamp>,
    pub hidden_at: Option<Timestamp>,
    pub trashed_at: Option<Timestamp>,
    pub active_snoozed_until: Option<Timestamp>,
    pub pinned_at: Option<Timestamp>,
    pub agent_session_id: Option<&'a str>,
    pub parent_session_id: Option<&'a str>,
    pub worktree: Option<&'a WorktreeInfo>,
    pub base_branch_override: Option<&'a str>,
    pub diff_base_generation: u64,
    pub workspace_repos: &'a [WorkspaceRepo],
}

impl<'a> SessionProjection<'a> {
    pub fn new(inst: &'a Instance, profile: &'a str) -> Self {
        Self {
            id: &inst.id,
            title: &inst.title,
            project_path: &inst.project_path,
            group_path: &inst.group_path,
            tool: &inst.tool,
            command: &inst.command,
            profile,
            status: inst.shown_status(),
            bucket: inst.effective_bucket(),
            created_at: inst.created_at,
            last_accessed_at: inst.last_accessed_at,
            idle_entered_at: inst.idle_entered_at,
            last_idle_at: inst.last_idle_at,
            last_error: if inst.sandbox_stop_failed {
                Some(crate::session::trash::STOP_FAILED)
            } else {
                inst.last_error.as_deref()
            },
            last_error_evidence: inst.last_error_evidence,
            archived_at: inst.archived_at,
            ignored_at: inst.ignored_at,
            hidden_at: inst.hidden_at,
            trashed_at: inst.trashed_at,
            active_snoozed_until: inst.active_snoozed_until(),
            pinned_at: inst.pinned_at,
            agent_session_id: inst.agent_session_id.as_deref(),
            parent_session_id: inst.parent_session_id.as_deref(),
            worktree: inst.worktree_info.as_ref(),
            base_branch_override: inst.base_branch_override.as_deref(),
            diff_base_generation: inst.diff_base_generation,
            workspace_repos: inst.all_repos(),
        }
    }

    pub fn has_managed_worktree(&self) -> bool {
        self.worktree
            .is_some_and(|worktree| worktree.managed_by_aoe)
    }
}
