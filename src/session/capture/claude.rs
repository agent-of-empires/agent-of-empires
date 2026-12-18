//! Claude Code transcript lookup.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::canonicalize_or_raw;

/// Claude's per-project directory name: every char other than ASCII alphanumerics and `-` becomes `-`.
pub(crate) fn encode_claude_project_path(project_path: &str) -> String {
    project_path
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The Claude config root the launched pane will read and write.
///
/// A declared `session.agent_config_dir` wins outright, matching
/// [`crate::hooks::declared_trust_path`]: the wrappers that setting exists for
/// export the variable themselves, after AoE has handed the launch its
/// environment, so it is absent from `host_env` in exactly that case. Without
/// one, precedence follows [`crate::hooks::agent_settings_path_in`]: the
/// session's host environment, then AoE's own env, then `~/.claude`.
pub(crate) fn claude_home_for_host_environment(
    declared: Option<&Path>,
    host_env: &[String],
) -> Result<PathBuf> {
    if let Some(dir) = declared {
        return Ok(dir.to_path_buf());
    }
    match crate::hooks::resolve_config_dir_override("CLAUDE_CONFIG_DIR", host_env) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine home directory"))?
            .join(".claude")),
    }
}

/// The identity a store path is compared by: symlinks resolved, a missing
/// leaf compared lexically.
fn claude_store_identity(path: &Path) -> PathBuf {
    super::canonicalize_allowing_missing_leaf(path).unwrap_or_else(|| path.to_path_buf())
}

/// Whether `store` is Claude's built-in `<home>/.claude` store.
pub(crate) fn is_default_claude_store(store: &Path, home: &Path) -> bool {
    claude_store_identity(store) == claude_store_identity(&home.join(".claude"))
}

/// Whether the default store at `store` was *named* rather than left implicit
/// (#4127), which is the only case that must keep exporting
/// `CLAUDE_CONFIG_DIR`: Claude reads `$CLAUDE_CONFIG_DIR/.claude.json`
/// whenever the variable is set, so an implicit default has to stay unset.
///
/// Both ways of naming it count, and the callers differ in which they observe:
/// a launch routes from the declared `session.agent_config_dir` and the ambient
/// `CLAUDE_CONFIG_DIR`, while a legacy binding is re-derived at read time from
/// the same two sources. A declaration naming the built-in store outright
/// (`<home>/.claude` itself) is not a name of it, only an alias of it is.
pub(crate) fn is_explicit_claude_store_route(
    store: &Path,
    home: &Path,
    declared: Option<&Path>,
    ambient: Option<&Path>,
) -> bool {
    if !is_default_claude_store(store, home) {
        return false;
    }
    let aliases_default = declared.is_some_and(|declared| {
        is_default_claude_store(declared, home)
            && crate::git::template::lexical_normalize(declared)
                != crate::git::template::lexical_normalize(&home.join(".claude"))
    });
    aliases_default
        || ambient
            .is_some_and(|ambient| claude_store_identity(ambient) == claude_store_identity(store))
}

/// Whether the effective route for `pin` exports `CLAUDE_CONFIG_DIR` at `home`.
pub(crate) fn exports_claude_store(pin: &ClaudeStorePin, home: Option<&Path>) -> bool {
    !home.is_some_and(|home| {
        is_default_claude_store(&pin.store, home) && pin.exported_default_store != Some(true)
    })
}

/// The store and export provenance pinned by a conversation binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeStorePin {
    pub store: PathBuf,
    pub exported_default_store: Option<bool>,
}

impl ClaudeStorePin {
    pub(crate) fn of(execution: &crate::session::ExecutionBinding) -> Option<Self> {
        Some(Self {
            store: execution.stores.first()?.clone(),
            exported_default_store: execution.exported_default_store,
        })
    }
}

/// True only when Claude's home resolves and `<config>/projects/<cwd>/<id>.jsonl`
/// is missing, so a never-prompted pinned id can launch fresh instead of failing
/// `--resume`. The config dir resolves as the launch does (see
/// [`claude_home_for_host_environment`]); probing the wrong tree would downgrade
/// real conversations. Existence only, so an idle conversation still counts as
/// present.
pub(crate) fn claude_host_transcript_confirmed_absent(
    project_path: &str,
    session_id: &str,
    host_env: &[String],
    declared_config_dir: Option<&Path>,
) -> bool {
    claude_host_transcript_lookup(project_path, session_id, host_env, declared_config_dir)
        == Some(false)
}

/// [`claude_transcript_lookup_in`] in the store the host launch resolves; `None` when Claude's
/// home doesn't resolve.
pub(crate) fn claude_host_transcript_lookup(
    project_path: &str,
    session_id: &str,
    host_env: &[String],
    declared_config_dir: Option<&Path>,
) -> Option<bool> {
    let claude_home = claude_home_for_host_environment(declared_config_dir, host_env).ok()?;
    let canonical = canonicalize_or_raw(project_path);
    claude_transcript_lookup_in(&claude_home, &canonical.to_string_lossy(), session_id)
}

/// [`claude_host_transcript_confirmed_absent`] for a known store and the cwd as the agent sees it,
/// which for a container is not a host path and so is not canonicalized here.
pub(crate) fn claude_transcript_confirmed_absent_in(
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> bool {
    claude_transcript_lookup_in(store, agent_cwd, session_id) == Some(false)
}

/// Whether `<store>/projects/<cwd>/<id>.jsonl` is a file. Only a lookup that reports it missing
/// is `Some(false)`; one that can't tell (permissions, I/O, a link loop) is `None`, so neither a
/// fresh launch nor a confirmation rests on it.
pub(crate) fn claude_transcript_lookup_in(
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> Option<bool> {
    let path = store
        .join("projects")
        .join(encode_claude_project_path(agent_cwd))
        .join(format!("{session_id}.jsonl"));
    match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn encode_claude_project_path_replaces_non_alphanumerics() {
        for (input, expected) in [
            ("/Users/foo/bar", "-Users-foo-bar"),
            ("my-project-123", "my-project-123"),
            (
                "/home/user/my project (copy)",
                "-home-user-my-project--copy-",
            ),
        ] {
            assert_eq!(encode_claude_project_path(input), expected);
        }
    }

    /// Only a lookup that reports the transcript missing is absence; one that can't tell, here a
    /// project dir linked to itself, is neither absent nor present.
    #[test]
    fn transcript_lookup_reads_only_not_found_as_absent() {
        let store = tempfile::tempdir().unwrap();
        let sid = "11111111-2222-4333-8444-555555555555";
        let dir = |cwd: &str| {
            store
                .path()
                .join("projects")
                .join(encode_claude_project_path(cwd))
        };
        std::fs::create_dir_all(dir("/present")).unwrap();
        std::fs::write(dir("/present").join(format!("{sid}.jsonl")), "x\n").unwrap();
        std::os::unix::fs::symlink(dir("/loop"), dir("/loop")).unwrap();
        // (case, agent cwd, lookup)
        for (case, cwd, want) in [
            ("present", "/present", Some(true)),
            ("missing", "/missing", Some(false)),
            ("loop", "/loop", None),
        ] {
            assert_eq!(
                claude_transcript_lookup_in(store.path(), cwd, sid),
                want,
                "{case}"
            );
            assert_eq!(
                claude_transcript_confirmed_absent_in(store.path(), cwd, sid),
                want == Some(false),
                "{case}"
            );
        }
    }

    /// Absence is existence-only (an hour-old transcript still counts), and a declared
    /// `session.agent_config_dir` wins over the host environment: the wrappers it exists for export
    /// `CLAUDE_CONFIG_DIR` themselves after launch, so probing the environment's directory would
    /// report every real conversation absent and downgrade a good `--resume` to a `--session-id`
    /// the agent rejects.
    #[test]
    fn transcript_absence_is_existence_only_in_the_declared_store() {
        // The probe resolves the existing prefix of the project path, so on
        // macOS a hardcoded `/tmp/...` fixture would resolve to
        // `/private/tmp/...` and encode under a directory that does not
        // exist. Drive both sides of the probe from a canonical spelling.
        let store_dir = tempfile::tempdir().unwrap();
        let empty_dir = tempfile::tempdir().unwrap();
        let store = std::fs::canonicalize(store_dir.path()).unwrap();
        let empty = std::fs::canonicalize(empty_dir.path()).unwrap();
        let project = store.join("myproject");
        let never = store.join("never-opened-project");
        let project_dir = store
            .join("projects")
            .join(encode_claude_project_path(project.to_str().unwrap()));
        std::fs::create_dir_all(&project_dir).unwrap();
        let present = "11111111-2222-3333-4444-555555555555";
        let missing = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let file = project_dir.join(format!("{present}.jsonl"));
        std::fs::write(&file, "data\n").unwrap();
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(hour_ago))
            .unwrap();
        let project = project.to_str().unwrap();
        let never = never.to_str().unwrap();
        // (CLAUDE_CONFIG_DIR, declared dir, project, sid, confirmed absent)
        for (env, declared, project, sid, absent) in [
            (&store, None, project, present, false),
            (&store, None, project, missing, true),
            (&store, None, never, present, true),
            (&empty, None, project, present, true),
            (&empty, Some(store.as_path()), project, present, false),
        ] {
            let _env = crate::session::test_support::EnvGuard::set(&[(
                "CLAUDE_CONFIG_DIR",
                env.as_path(),
            )]);
            assert_eq!(
                claude_host_transcript_confirmed_absent(project, sid, &[], declared),
                absent,
                "{project} {sid} declared={declared:?}"
            );
        }
    }
}
