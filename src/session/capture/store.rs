//! An agent's native conversation store and the transcripts in it, from its declared `store`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::{AgentStoreDeclaration, TranscriptCwd, TranscriptLayout};

use crate::session::anchored_fs::missing_or_hostile;
use crate::session::AnchoredDir;

/// Encoded-cwd directories scanned for one session id. One entry per directory
/// an account has ever run the agent in.
const PROJECT_DIR_SCAN_MAX: usize = 4096;

/// The store `agent` declares, under its native identity; an ACP key such as
/// `claude-code` maps to the agent whose config it reads.
pub fn declared_store(agent: &str) -> Option<&'static AgentStoreDeclaration> {
    let native = crate::acp::agent_profiles::resolve(agent)
        .native_config_agent
        .unwrap_or(agent);
    crate::agents::native_definition(native)?.native_store
}

pub fn transcript_layout(agent: &str) -> Option<TranscriptLayout<'static>> {
    declared_store(agent)?.transcript_layout()
}

/// The `{cwd}` of a transcript layout: every char other than ASCII alphanumerics and `-`
/// becomes `-`.
pub fn encode_claude_project_path(project_path: &str) -> String {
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

/// The path `layout` names when neither the cwd directory nor the file name is a
/// wildcard. A layout with `*` needs [`transcript_lookup`] or [`transcripts_by_id`].
pub fn transcript_path(
    layout: TranscriptLayout,
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> Option<PathBuf> {
    let cwd = match layout.cwd {
        TranscriptCwd::Flattened => encode_claude_project_path(agent_cwd),
        TranscriptCwd::Any => return None,
    };
    let pattern = transcript_name(layout, session_id).ok()?;
    if pattern.contains('*') {
        return None;
    }
    Some(store.join(layout.directory).join(cwd).join(pattern))
}

pub(crate) fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.as_bytes(), text.as_bytes());
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(star) = star {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Whether the transcript is a file. Only a lookup that reports it missing is `Some(false)`;
/// one that can't tell (permissions, I/O, a link loop) is `None`, so neither a fresh launch
/// nor a confirmation rests on it.
pub fn transcript_lookup(
    layout: TranscriptLayout,
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> Option<bool> {
    let pattern = transcript_name(layout, session_id).ok()?;
    let directory = store.join(layout.directory);
    let mut unknown = false;
    let cwd_dirs: Vec<PathBuf> = match layout.cwd {
        TranscriptCwd::Flattened => vec![directory.join(encode_claude_project_path(agent_cwd))],
        TranscriptCwd::Any => match std::fs::read_dir(&directory) {
            Ok(entries) => {
                let mut dirs = Vec::new();
                for entry in entries {
                    let Ok(entry) = entry else {
                        unknown = true;
                        continue;
                    };
                    let path = entry.path();
                    match std::fs::metadata(&path) {
                        Ok(metadata) if metadata.is_dir() => dirs.push(path),
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => unknown = true,
                    }
                }
                dirs
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
        },
    };
    let wildcard = pattern.contains('*');
    for dir in cwd_dirs {
        if wildcard {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    unknown = true;
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    unknown = true;
                    continue;
                };
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !wildcard_matches(&pattern, &name) {
                    continue;
                }
                match entry.metadata() {
                    Ok(metadata) if metadata.is_file() => return Some(true),
                    Ok(_) => {}
                    Err(_) => unknown = true,
                }
            }
        } else {
            match std::fs::metadata(dir.join(&pattern)) {
                Ok(metadata) if metadata.is_file() => return Some(true),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => unknown = true,
            }
        }
    }
    (!unknown).then_some(false)
}

/// [`transcript_lookup`] in the store a host launch of `agent` resolves; `None` when the
/// agent declares no layout or its store doesn't resolve.
pub fn host_transcript_lookup(
    agent: &str,
    project_path: &str,
    session_id: &str,
    host_env: &[String],
    declared: Option<&Path>,
) -> Option<bool> {
    let layout = transcript_layout(agent)?;
    let store = host_store(agent, declared, host_env).ok()?;
    let cwd = super::canonicalize_or_raw(project_path);
    transcript_lookup(layout, &store, &cwd.to_string_lossy(), session_id)
}

/// The store the launched pane of `agent` will read and write: the declared
/// `session.agent_config_dir`, which wrappers export after AoE hands the launch
/// its environment, then `config_dir_env` from the host environment or AoE's
/// own, then the default, as `crate::hooks::agent_settings_path_in` resolves it.
pub fn host_store(agent: &str, declared: Option<&Path>, host_env: &[String]) -> Result<PathBuf> {
    let store =
        declared_store(agent).with_context(|| format!("{agent} declares no native store"))?;
    let ambient = crate::hooks::resolve_config_dir_override(&store.config_dir_env, host_env)
        .map(PathBuf::from);
    let home = dirs::home_dir();
    let inputs = StoreInputs {
        recorded: None,
        declared,
        ambient: ambient.as_deref(),
        home: home.as_deref(),
        container: false,
    };
    Ok(resolve(store, &inputs, |path| Ok(path.to_path_buf()))?.dir)
}

/// The file name pattern `layout` gives `session_id`, with `*` wildcards.
pub fn transcript_name(layout: TranscriptLayout, session_id: &str) -> Result<String> {
    anyhow::ensure!(
        super::is_valid_session_id(session_id),
        "invalid conversation id {session_id:?}"
    );
    Ok(format!("{}{}{}", layout.prefix, session_id, layout.suffix))
}

/// Each working directory's path to a transcript, and what is there, as
/// `AnchoredDir::regular_lookup` answers it.
pub type Transcripts = Vec<(PathBuf, Result<Option<bool>>)>;

/// The paths of `found` that are regular files, and the first lookup that couldn't tell
/// whether one is there. A stray file or link among the directories holds none.
pub fn regular_transcripts(found: Transcripts) -> (Vec<PathBuf>, Option<anyhow::Error>) {
    let mut files = Vec::new();
    let mut unknown = None;
    for (relative, lookup) in found {
        match lookup {
            Ok(Some(true)) => files.push(relative),
            Err(error) if !missing_or_hostile(&error) => {
                unknown.get_or_insert_with(|| {
                    error.context(format!("looking up {}", relative.display()))
                });
            }
            _ => {}
        }
    }
    (files, unknown)
}

/// Every file `layout` can name for `session_id` under `root`, in any working directory.
///
/// The encoded directory is derived from the cwd the agent ran in, which for a
/// sandboxed session is the container's workspace path rather than the host's,
/// so this scans instead of recomputing it. A session that moved between
/// directories has one transcript per cwd it spoke in.
/// The second value says the scan stopped at `PROJECT_DIR_SCAN_MAX`, so a transcript may
/// exist beyond it.
pub fn transcripts_by_id(
    layout: TranscriptLayout,
    root: &AnchoredDir,
    session_id: &str,
) -> Result<(Transcripts, bool)> {
    let leaf = transcript_name(layout, session_id)?;
    let projects = Path::new(layout.directory);
    if root.directory_modified(projects)?.is_none() {
        return Ok((Vec::new(), false));
    }
    let encoded_dirs = root.read_dir_complete(projects, PROJECT_DIR_SCAN_MAX)?;
    let mut capped = encoded_dirs.len() == PROJECT_DIR_SCAN_MAX;
    if capped {
        tracing::warn!(
            target: "session.store",
            root = %root.path().display(),
            scanned = PROJECT_DIR_SCAN_MAX,
            "stopped scanning the account's projects at the cap; a transcript \
             beyond it will not be carried"
        );
    }
    let mut found = Vec::new();
    for encoded in encoded_dirs {
        let directory = projects.join(&encoded);
        if !leaf.contains('*') {
            let relative = directory.join(&leaf);
            let lookup = root.regular_lookup(&relative);
            found.push((relative, lookup));
            continue;
        }
        let files = match root.read_dir_complete(&directory, PROJECT_DIR_SCAN_MAX) {
            Ok(files) => files,
            Err(error) if missing_or_hostile(&error) => continue,
            Err(error) => {
                found.push((
                    directory.clone(),
                    Err(error.context(format!("listing {}", directory.display()))),
                ));
                continue;
            }
        };
        if files.len() == PROJECT_DIR_SCAN_MAX {
            capped = true;
        }
        for file in files {
            let Some(name) = file.to_str() else {
                continue;
            };
            if !wildcard_matches(&leaf, name) {
                continue;
            }
            let relative = directory.join(&file);
            let lookup = root.regular_lookup(&relative);
            found.push((relative, lookup));
        }
    }
    Ok((found, capped))
}

/// The identity a store path is compared by: symlinks resolved, a missing
/// leaf compared lexically.
fn identity(path: &Path) -> PathBuf {
    super::canonicalize_allowing_missing_leaf(path).unwrap_or_else(|| path.to_path_buf())
}

/// Whether `dir` is the store's built-in `<home>/<default_dir>`.
pub fn is_default(store: &AgentStoreDeclaration, dir: &Path, home: &Path) -> bool {
    identity(dir) == identity(&home.join(&store.default_dir))
}

/// Whether the default store at `dir` was named rather than left implicit
/// (#4127): by a declaration aliasing it, or by the ambient variable. A
/// declaration spelling `<home>/<default_dir>` itself does not name it.
pub fn is_explicit_route(
    store: &AgentStoreDeclaration,
    dir: &Path,
    home: &Path,
    declared: Option<&Path>,
    ambient: Option<&Path>,
) -> bool {
    if !is_default(store, dir, home) {
        return false;
    }
    let default = home.join(&store.default_dir);
    declared.is_some_and(|declared| {
        is_default(store, declared, home)
            && crate::git::template::lexical_normalize(declared)
                != crate::git::template::lexical_normalize(&default)
    }) || ambient.is_some_and(|ambient| identity(ambient) == identity(dir))
}

/// What decides a launch's store.
pub struct StoreInputs<'a> {
    /// The canonical store a recorded conversation pinned, and whether its
    /// launch exported the default store (`None`: derive it now).
    pub recorded: Option<(&'a Path, Option<bool>)>,
    /// `session.agent_config_dir`.
    pub declared: Option<&'a Path>,
    /// The ambient `config_dir_env` value.
    pub ambient: Option<&'a Path>,
    pub home: Option<&'a Path>,
    /// A container always exports its isolated store.
    pub container: bool,
}

pub struct StoreRoute {
    pub dir: PathBuf,
    /// The store a new conversation would use: canonical when it resolves.
    pub selected: Option<PathBuf>,
    /// What chose `selected`: `agent_config_dir`, `environment` or `default`.
    pub source: &'static str,
    pub default: bool,
    /// Whether the launch sets `config_dir_env` to `dir`.
    pub export: bool,
}

/// Routes the store: recorded > `agent_config_dir` > ambient > default.
/// `canonical` resolves a selector; without a recorded store its error is the result.
pub fn resolve(
    store: &AgentStoreDeclaration,
    inputs: &StoreInputs,
    canonical: impl Fn(&Path) -> Result<PathBuf>,
) -> Result<StoreRoute> {
    let (spelling, source) = match (inputs.declared, inputs.ambient) {
        (Some(dir), _) => (Some(dir.to_path_buf()), "agent_config_dir"),
        (None, Some(dir)) => (Some(dir.to_path_buf()), "environment"),
        (None, None) => (
            inputs.home.map(|home| home.join(&store.default_dir)),
            "default",
        ),
    };
    let resolved = spelling
        .as_deref()
        .map(&canonical)
        .unwrap_or_else(|| Err(anyhow::anyhow!("Cannot determine home directory")));
    let selected = resolved.as_ref().ok().cloned().or(spelling);
    let dir = match inputs.recorded {
        Some((recorded, _)) => recorded.to_path_buf(),
        None => resolved?,
    };
    let default = inputs
        .home
        .is_some_and(|home| is_default(store, &dir, home));
    let explicit = || match inputs.recorded {
        Some((_, Some(exported))) => exported,
        _ => inputs.home.is_some_and(|home| {
            let ambient = inputs.ambient.and_then(|ambient| canonical(ambient).ok());
            is_explicit_route(store, &dir, home, inputs.declared, ambient.as_deref())
        }),
    };
    let export = inputs.container || store.export_default || !default || explicit();
    Ok(StoreRoute {
        dir,
        selected,
        source,
        default,
        export,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_store_routes_by_precedence_and_exports_only_a_named_default() {
        let store = AgentStoreDeclaration {
            config_dir_env: "EXAMPLE_HOME".into(),
            default_dir: ".example".into(),
            export_default: false,
            pin_per_conversation: true,
            transcript: None,
        };
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (default, declared, ambient, recorded) = (
            home.join(".example"),
            home.join("declared"),
            home.join("ambient"),
            home.join("recorded"),
        );
        let route = |recorded: Option<(&Path, Option<bool>)>,
                     declared: Option<&Path>,
                     ambient: Option<&Path>| {
            let inputs = StoreInputs {
                recorded,
                declared,
                ambient,
                home: Some(home),
                container: false,
            };
            let route = resolve(&store, &inputs, |path| Ok(path.to_path_buf())).unwrap();
            (route.dir, route.export)
        };
        let all = (Some(declared.as_path()), Some(ambient.as_path()));
        for (recorded, declared_dir, ambient_dir, want) in [
            (
                Some((recorded.as_path(), None)),
                all.0,
                all.1,
                (&recorded, true),
            ),
            (None, all.0, all.1, (&declared, true)),
            (None, None, all.1, (&ambient, true)),
            (None, None, None, (&default, false)),
            (
                Some((default.as_path(), None)),
                None,
                None,
                (&default, false),
            ),
            (
                Some((default.as_path(), Some(true))),
                None,
                None,
                (&default, true),
            ),
            (None, None, Some(default.as_path()), (&default, true)),
        ] {
            assert_eq!(
                route(recorded, declared_dir, ambient_dir),
                (want.0.clone(), want.1)
            );
        }
    }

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

    #[test]
    fn claude_keeps_its_bundled_store_under_both_native_names() {
        for name in ["claude", "claude-code"] {
            let store = declared_store(name).expect("bundled Claude declares a store");
            assert_eq!(store.config_dir_env, "CLAUDE_CONFIG_DIR");
            assert_eq!(store.default_dir, ".claude");
            let layout = transcript_layout(name).expect("bundled Claude declares a layout");
            assert_eq!(
                (layout.directory, layout.cwd, layout.prefix, layout.suffix),
                ("projects", TranscriptCwd::Flattened, "", ".jsonl")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bucket_that_cannot_be_inspected_is_unknown_not_absent() {
        let layout = TranscriptLayout {
            directory: "sessions",
            cwd: TranscriptCwd::Any,
            prefix: "*_",
            suffix: ".jsonl",
        };
        let store = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(store.path().join("sessions")).unwrap();
        std::os::unix::fs::symlink("bucket", store.path().join("sessions/bucket")).unwrap();
        assert_eq!(
            transcript_lookup(layout, store.path(), "/work", "sid"),
            None
        );
    }

    #[test]
    fn a_bucket_layout_looks_up_and_lists_a_prefixed_transcript() {
        let layout = TranscriptLayout {
            directory: "sessions",
            cwd: TranscriptCwd::Any,
            prefix: "*_",
            suffix: ".jsonl",
        };
        let store = tempfile::tempdir().unwrap();
        let bucket = store.path().join("sessions/--work--");
        std::fs::create_dir_all(&bucket).unwrap();
        let file = bucket.join("2026-01-02T03-04-05-678Z_sid.jsonl");
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(
            transcript_lookup(layout, store.path(), "/work", "sid"),
            Some(true)
        );
        assert_eq!(
            transcript_lookup(layout, store.path(), "/work", "other"),
            Some(false)
        );
        let anchored = AnchoredDir::open(store.path()).unwrap();
        let (found, capped) = transcripts_by_id(layout, &anchored, "sid").unwrap();
        assert!(!capped);
        let (files, unknown) = regular_transcripts(found);
        assert!(unknown.is_none());
        assert_eq!(
            files,
            [PathBuf::from(
                "sessions/--work--/2026-01-02T03-04-05-678Z_sid.jsonl"
            )]
        );
    }
}
