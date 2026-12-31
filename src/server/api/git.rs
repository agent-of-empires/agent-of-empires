//! Git endpoints: branch and worktree listing, and the repo probe.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};

use super::{api_error, AppState};

#[derive(Deserialize)]
pub struct BranchesQuery {
    pub path: String,
    /// Include remote-only branches alongside local ones. Used by the
    /// new-session wizard's base-branch picker so users can base a new
    /// worktree off a teammate's not-yet-fetched branch. See #948.
    #[serde(default)]
    pub include_remote: bool,
}

#[derive(Serialize)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
    /// Set when the branch only exists on the remote (no local copy).
    /// Omitted on responses where every branch is local.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_only: bool,
}

pub async fn list_branches(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<BranchesQuery>,
) -> impl IntoResponse {
    // Probes an arbitrary filesystem path for git branches, and is not
    // reachable from the CityHall name-only wizard.
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let include_remote = query.include_remote;
    let result = tokio::task::spawn_blocking(move || {
        let path = std::path::Path::new(&query.path);
        if !crate::git::GitWorktree::is_git_repo(path) {
            return Err("Path is not a git repository".to_string());
        }

        let current = std::process::Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(path)
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let mut result: Vec<BranchInfo> = if include_remote {
            crate::git::diff::list_branches_with_remotes(path)
                .map_err(|e| e.to_string())?
                .into_iter()
                .take(400)
                .map(|entry| BranchInfo {
                    is_current: entry.name == current,
                    name: entry.name,
                    remote_only: entry.remote_only,
                })
                .collect()
        } else {
            crate::git::diff::list_branches(path)
                .map_err(|e| e.to_string())?
                .into_iter()
                .take(200)
                .map(|name| BranchInfo {
                    is_current: name == current,
                    name,
                    remote_only: false,
                })
                .collect()
        };

        result.sort_by_key(|b| std::cmp::Reverse(b.is_current));

        Ok(result)
    })
    .await;

    match result {
        Ok(Ok(branches)) => (
            StatusCode::OK,
            Json(serde_json::to_value(branches).unwrap()),
        )
            .into_response(),
        Ok(Err(msg)) => api_error(StatusCode::BAD_REQUEST, "not_a_repo", msg),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Serialize)]
pub struct WorktreeInfo {
    pub branch: String,
    pub path: String,
}

/// Existing worktrees with a branch checked out, so the wizard can offer them
/// when attaching instead of asking for a typed branch name.
pub async fn list_worktrees(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<IsRepoQuery>,
) -> impl IntoResponse {
    // Probes an arbitrary filesystem path, and is not reachable from the
    // CityHall name-only wizard.
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let result = tokio::task::spawn_blocking(move || {
        crate::git::GitWorktree::list_branch_worktrees_at(std::path::Path::new(&query.path))
            .map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(entries)) => {
            let worktrees: Vec<WorktreeInfo> = entries
                .into_iter()
                .filter_map(|wt| {
                    Some(WorktreeInfo {
                        branch: wt.branch?,
                        path: wt.path.display().to_string(),
                    })
                })
                .collect();
            (StatusCode::OK, Json(worktrees)).into_response()
        }
        Ok(Err(msg)) => api_error(StatusCode::BAD_REQUEST, "not_a_repo", msg),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct IsRepoQuery {
    pub path: String,
}

/// Reports whether `path` is a git repository, using the same
/// `GitWorktree::is_git_repo` gate the session builder enforces (`builder.rs`
/// single-worktree path). The new-session wizard probes this to disable the
/// worktree toggle for a plain folder. Returns 200 `{ "is_git_repo": bool }`;
/// a transient failure surfaces as a non-200 so the client can stay optimistic
/// rather than misreport a real repo as a non-repo.
pub async fn is_git_repo(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<IsRepoQuery>,
) -> impl IntoResponse {
    // Probes an arbitrary filesystem path, and is not reachable from the
    // CityHall name-only wizard.
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let result = tokio::task::spawn_blocking(move || {
        crate::git::GitWorktree::is_git_repo(std::path::Path::new(&query.path))
    })
    .await;

    match result {
        Ok(is_git_repo) => (
            StatusCode::OK,
            Json(serde_json::json!({ "is_git_repo": is_git_repo })),
        )
            .into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}
