//! Compare-and-set write of a session's diff base override, shared by the CLI and the Daemon.

use super::Instance;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiffBaseUpdateError {
    #[error("session not found")]
    SessionNotFound,
    #[error("a session in trash cannot change its diff base; restore it first")]
    Trashed,
    #[error("unknown workspace repo")]
    UnknownRepo,
    #[error(
        "this session is a multi-repo workspace; name the repo to set a diff base for ({})",
        available.join(", ")
    )]
    RepoRequired { available: Vec<String> },
    #[error("diff base changed since generation {expected}, current is {actual}")]
    GenerationMismatch { expected: u64, actual: u64 },
    #[error("diff base generation is exhausted")]
    GenerationExhausted,
}

/// Set or clear the override on the target repo, or on the session itself when it has no
/// workspace repos, and return the target's new generation. A single-repo workspace
/// targets its one repo. Every accepted write bumps the generation, including a repeat of
/// the current value. Any error leaves `rows` untouched.
pub fn apply_diff_base_update(
    rows: &mut [Instance],
    id: &str,
    repo: Option<&str>,
    value: Option<String>,
    expected_generation: Option<u64>,
) -> Result<u64, DiffBaseUpdateError> {
    let inst = rows
        .iter_mut()
        .find(|i| i.id == id)
        .ok_or(DiffBaseUpdateError::SessionNotFound)?;
    if inst.is_trashed() {
        return Err(DiffBaseUpdateError::Trashed);
    }
    let repos = inst.all_repos();
    let index = match (repo, repos.len()) {
        (Some(name), _) => Some(
            repos
                .iter()
                .position(|r| r.name == name)
                .ok_or(DiffBaseUpdateError::UnknownRepo)?,
        ),
        (None, 0) => None,
        (None, 1) => Some(0),
        (None, _) => {
            return Err(DiffBaseUpdateError::RepoRequired {
                available: repos.iter().map(|r| r.name.clone()).collect(),
            })
        }
    };
    let (slot, generation) = match index {
        Some(i) => {
            let r = &mut inst
                .workspace_info
                .as_mut()
                .expect("repos imply workspace")
                .repos[i];
            (&mut r.base_branch_override, &mut r.diff_base_generation)
        }
        None => (
            &mut inst.base_branch_override,
            &mut inst.diff_base_generation,
        ),
    };
    if let Some(expected) = expected_generation {
        if expected != *generation {
            return Err(DiffBaseUpdateError::GenerationMismatch {
                expected,
                actual: *generation,
            });
        }
    }
    let next = generation
        .checked_add(1)
        .ok_or(DiffBaseUpdateError::GenerationExhausted)?;
    *slot = value;
    *generation = next;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{WorkspaceInfo, WorkspaceRepo};

    fn session(repos: &[&str]) -> Vec<Instance> {
        let mut inst = Instance::new("t", "/p");
        if !repos.is_empty() {
            inst.workspace_info = Some(WorkspaceInfo {
                branch: "b".into(),
                workspace_dir: "/ws".into(),
                repos: repos
                    .iter()
                    .map(|n| WorkspaceRepo {
                        name: n.to_string(),
                        source_path: format!("/src/{n}"),
                        branch: "b".into(),
                        worktree_path: format!("/ws/{n}"),
                        main_repo_path: format!("/src/{n}"),
                        managed_by_aoe: true,
                        branch_preexisting: false,
                        base_branch: None,
                        base_branch_override: None,
                        diff_base_generation: 0,
                    })
                    .collect(),
                created_at: crate::time::Timestamp::now(),
                cleanup_on_delete: true,
            });
        }
        vec![inst]
    }

    fn set(
        rows: &mut [Instance],
        repo: Option<&str>,
        value: Option<&str>,
        expected: Option<u64>,
    ) -> Result<u64, DiffBaseUpdateError> {
        let id = rows[0].id.clone();
        apply_diff_base_update(rows, &id, repo, value.map(str::to_string), expected)
    }

    #[test]
    fn writes_bump_the_generation_including_repeats_and_clears() {
        let mut rows = session(&[]);
        assert_eq!(set(&mut rows, None, Some("a"), None), Ok(1));
        assert_eq!(set(&mut rows, None, Some("a"), None), Ok(2), "same value");
        assert_eq!(set(&mut rows, None, None, None), Ok(3));
        assert_eq!(set(&mut rows, None, None, None), Ok(4), "already clear");
        assert_eq!(rows[0].base_branch_override, None);
        assert_eq!(rows[0].diff_base_generation, 4);
    }

    #[test]
    fn stale_token_is_refused_without_changes_even_after_aba() {
        let mut rows = session(&[]);
        assert_eq!(set(&mut rows, None, Some("a"), Some(0)), Ok(1));
        assert_eq!(set(&mut rows, None, Some("b"), Some(1)), Ok(2));
        assert_eq!(set(&mut rows, None, Some("a"), Some(2)), Ok(3));
        let err = set(&mut rows, None, Some("z"), Some(1)).unwrap_err();
        assert_eq!(
            err,
            DiffBaseUpdateError::GenerationMismatch {
                expected: 1,
                actual: 3
            }
        );
        assert_eq!(rows[0].base_branch_override.as_deref(), Some("a"));
        assert_eq!(rows[0].diff_base_generation, 3);
        assert_eq!(
            set(&mut rows, None, None, Some(3)),
            Ok(4),
            "clear is conditional too"
        );
    }

    #[test]
    fn target_resolution_and_refusals_leave_rows_untouched() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut rows = session(&["api"]);
        assert_eq!(set(&mut rows, None, Some("x"), None), Ok(1));
        assert_eq!(rows[0].all_repos()[0].diff_base_generation, 1);
        assert_eq!(
            (rows[0].diff_base_generation, &rows[0].base_branch_override),
            (0, &None),
            "a one-repo workspace never touches the session counter"
        );
        assert_eq!(set(&mut rows, Some("api"), Some("y"), Some(1)), Ok(2));
        assert_eq!(
            set(&mut rows, Some("web"), Some("y"), None),
            Err(DiffBaseUpdateError::UnknownRepo)
        );

        let mut rows = session(&["api", "web"]);
        assert_eq!(
            set(&mut rows, None, Some("x"), None),
            Err(DiffBaseUpdateError::RepoRequired {
                available: names(&["api", "web"])
            })
        );
        assert_eq!(set(&mut rows, Some("web"), Some("x"), None), Ok(1));
        let state: Vec<_> = rows[0]
            .all_repos()
            .iter()
            .map(|r| (r.base_branch_override.as_deref(), r.diff_base_generation))
            .collect();
        assert_eq!(state, vec![(None, 0), (Some("x"), 1)]);

        let mut rows = session(&[]);
        assert_eq!(
            set(&mut rows, Some("api"), Some("x"), None),
            Err(DiffBaseUpdateError::UnknownRepo)
        );
        assert_eq!(
            apply_diff_base_update(&mut rows, "missing", None, None, None),
            Err(DiffBaseUpdateError::SessionNotFound)
        );
        rows[0].trash();
        assert_eq!(
            set(&mut rows, None, Some("x"), None),
            Err(DiffBaseUpdateError::Trashed)
        );
        assert_eq!(rows[0].diff_base_generation, 0);
    }

    #[test]
    fn exhausted_generation_is_refused_unchanged() {
        let mut rows = session(&[]);
        rows[0].diff_base_generation = u64::MAX;
        rows[0].base_branch_override = Some("a".into());
        assert_eq!(
            set(&mut rows, None, Some("b"), None),
            Err(DiffBaseUpdateError::GenerationExhausted)
        );
        assert_eq!(rows[0].base_branch_override.as_deref(), Some("a"));
        assert_eq!(rows[0].diff_base_generation, u64::MAX);
    }

    #[test]
    fn generation_defaults_to_zero_and_survives_a_reload() {
        let mut rows = session(&["api"]);
        let bare = serde_json::to_value(&rows[0]).unwrap();
        assert!(bare.get("diff_base_generation").is_none());
        assert!(bare["workspace_info"]["repos"][0]
            .get("diff_base_generation")
            .is_none());
        let loaded: Instance = serde_json::from_value(bare).unwrap();
        assert_eq!(loaded.all_repos()[0].diff_base_generation, 0);

        set(&mut rows, None, Some("x"), None).unwrap();
        let reloaded: Instance =
            serde_json::from_str(&serde_json::to_string(&rows[0]).unwrap()).unwrap();
        assert_eq!(reloaded.all_repos()[0].diff_base_generation, 1);
        assert_eq!(
            reloaded.all_repos()[0].base_branch_override.as_deref(),
            Some("x")
        );
    }
}
