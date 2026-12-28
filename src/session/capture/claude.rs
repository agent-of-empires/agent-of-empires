//! Claude Code transcript lookup.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// [`super::store::host_store`] for Claude.
pub fn claude_home_for_host_environment(
    declared: Option<&Path>,
    host_env: &[String],
) -> Result<PathBuf> {
    super::store::host_store("claude", declared, host_env)
}

/// The Claude home of a launch whose `HOME` is `home` and `CLAUDE_CONFIG_DIR` is `ambient`.
pub(crate) fn claude_home_under(
    home: Option<&Path>,
    declared: Option<&Path>,
    ambient: Option<&Path>,
) -> Result<PathBuf> {
    let store =
        super::store::declared_store("claude").context("Claude declares no native store")?;
    let inputs = super::store::StoreInputs {
        recorded: None,
        declared,
        ambient,
        home,
        container: false,
    };
    Ok(super::store::resolve(store, &inputs, |path| Ok(path.to_path_buf()))?.dir)
}

/// The store and export provenance pinned by a conversation binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeStorePin {
    pub store: PathBuf,
    pub exported_default_store: Option<bool>,
}

impl ClaudeStorePin {
    /// Whether a launch at `home` exports the pinned store's variable.
    pub fn exports(
        &self,
        store: &aoe_plugin_api::agent_integration::AgentStoreDeclaration,
        home: Option<&Path>,
    ) -> bool {
        let inputs = super::store::StoreInputs {
            recorded: Some((&self.store, self.exported_default_store)),
            declared: None,
            ambient: None,
            home,
            container: false,
        };
        super::store::resolve(store, &inputs, |path| Ok(path.to_path_buf()))
            .is_ok_and(|route| route.export)
    }

    pub fn of(execution: &crate::session::ExecutionBinding) -> Option<Self> {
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
pub fn claude_host_transcript_confirmed_absent(
    project_path: &str,
    session_id: &str,
    host_env: &[String],
    declared_config_dir: Option<&Path>,
) -> bool {
    claude_host_transcript_lookup(project_path, session_id, host_env, declared_config_dir)
        == Some(false)
}

/// [`super::store::host_transcript_lookup`] for Claude.
pub fn claude_host_transcript_lookup(
    project_path: &str,
    session_id: &str,
    host_env: &[String],
    declared_config_dir: Option<&Path>,
) -> Option<bool> {
    super::store::host_transcript_lookup(
        "claude",
        project_path,
        session_id,
        host_env,
        declared_config_dir,
    )
}

/// [`super::store::transcript_lookup`] in Claude's layout.
pub fn claude_transcript_lookup_in(
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> Option<bool> {
    let layout = super::store::transcript_layout("claude")?;
    super::store::transcript_lookup(layout, store, agent_cwd, session_id)
}

/// [`claude_transcript_lookup_in`] over every project directory: `/cd` moves a transcript to another
/// one, and `--resume` still finds it there. A directory that denies access counts as missing unless
/// it is the launch one, or one folder left by `sudo` would fail every session never prompted.
pub fn claude_transcript_lookup_in_store(
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> Option<bool> {
    use std::io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
    if claude_transcript_lookup_in(store, agent_cwd, session_id) == Some(true) {
        return Some(true);
    }
    let projects = match std::fs::read_dir(store.join("projects")) {
        Ok(projects) => projects,
        Err(error) => return (error.kind() == NotFound).then_some(false),
    };
    let launch_folder = store
        .join("projects")
        .join(super::store::encode_claude_project_path(agent_cwd));
    let leaf = format!("{session_id}.jsonl");
    let mut unreadable = false;
    for project in projects {
        let Ok(project) = project else {
            unreadable = true;
            continue;
        };
        match std::fs::metadata(project.path().join(&leaf)) {
            Ok(metadata) if metadata.is_file() => return Some(true),
            Ok(_) => {}
            Err(error) => {
                unreadable |= match error.kind() {
                    NotFound | NotADirectory => false,
                    PermissionDenied => project.path() == launch_folder,
                    _ => true,
                }
            }
        }
    }
    (!unreadable).then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::capture::encode_claude_project_path;
    use std::time::Duration;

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
        }

        let missing = "99999999-2222-4333-8444-555555555555";
        let in_store = |cwd, sid| claude_transcript_lookup_in_store(store.path(), cwd, sid);
        assert_eq!(in_store("/moved-from", sid), Some(true));
        let too_long_for_a_folder = format!("/{}", "long".repeat(80));
        assert_eq!(in_store(&too_long_for_a_folder, sid), Some(true));
        assert_eq!(
            in_store("/missing", missing),
            None,
            "the loop could hold it"
        );
        std::fs::remove_file(dir("/loop")).unwrap();
        std::fs::create_dir(dir("/denied")).unwrap();
        let mode = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(dir("/denied"), mode).unwrap();
        };
        mode(0o000);
        let elsewhere = in_store("/missing", missing);
        let launched_there = in_store("/denied", missing);
        let denies = std::fs::read_dir(dir("/denied")).is_err();
        mode(0o700);
        assert_eq!(elsewhere, Some(false));
        assert_eq!(launched_there, if denies { None } else { Some(false) });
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
