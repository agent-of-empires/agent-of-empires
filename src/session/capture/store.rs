//! An agent's native conversation store and the transcripts in it, from its declared `store`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::{AgentStoreDeclaration, TranscriptLayout};

use crate::session::anchored_fs::missing_or_hostile;
use crate::session::AnchoredDir;

/// Encoded-cwd directories scanned for one session id. One entry per directory
/// an account has ever run the agent in.
const PROJECT_DIR_SCAN_MAX: usize = 4096;

/// The identity whose config `agent` reads: an ACP key such as `claude-code` maps to `claude`.
pub fn native_name(agent: &str) -> &str {
    crate::acp::agent_profiles::resolve(agent)
        .native_config_agent
        .unwrap_or(agent)
}

/// The store `agent` declares: core's own, which a takeover must equal, else the active
/// plugin declaration's.
pub fn declared_store(agent: &str) -> Option<AgentStoreDeclaration> {
    let native = native_name(agent);
    if let Some(definition) = crate::agents::native_definition(native) {
        return definition.native_store.cloned();
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        native,
        std::iter::empty(),
    )?
    .with_definition(|definition| definition.native_store.cloned())?
}

pub fn transcript_layout(agent: &str) -> Option<TranscriptLayout<'static>> {
    let store = declared_store(agent)?;
    let layout = store.transcript_layout()?;
    Some(TranscriptLayout {
        directory: intern(layout.directory),
        suffix: intern(layout.suffix),
    })
}

/// A plugin's declaration is owned, and a layout outlives it. Bounded by the distinct values
/// installed plugins declare.
fn intern(value: &str) -> &'static str {
    static VALUES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut values = VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = values.get(value) {
        return known;
    }
    let leaked: &'static str = Box::leak(value.into());
    values.insert(leaked);
    leaked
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

pub fn transcript_path(
    layout: TranscriptLayout,
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
) -> PathBuf {
    store
        .join(layout.directory)
        .join(encode_claude_project_path(agent_cwd))
        .join(format!("{session_id}{}", layout.suffix))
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
    match std::fs::metadata(transcript_path(layout, store, agent_cwd, session_id)) {
        Ok(metadata) => Some(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// A pinned conversation with a declared transcript layout can use the
/// recorded store even when the launch's working directory has changed.
pub(crate) fn pinned_transcript_layout(
    store: &AgentStoreDeclaration,
) -> Option<TranscriptLayout<'_>> {
    if store.pin_per_conversation {
        store.transcript_layout()
    } else {
        None
    }
}

/// Tri-state lookup over the declared project's directories. A missing recorded
/// root is unknown; only a newly configured store may genuinely not exist yet.
pub(crate) fn transcript_lookup_across_projects(
    layout: TranscriptLayout,
    store: &Path,
    agent_cwd: &str,
    session_id: &str,
    missing_root_is_absent: bool,
) -> Option<bool> {
    use std::io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
    if transcript_lookup(layout, store, agent_cwd, session_id) == Some(true) {
        return Some(true);
    }
    let projects = match std::fs::read_dir(store.join(layout.directory)) {
        Ok(projects) => projects,
        Err(error) if error.kind() == NotFound => {
            // Confirm a readable ancestor lacks the next layout component.
            // A dangling link is uncertainty, not absence.
            let mut entries = match std::fs::read_dir(store) {
                Ok(entries) => entries,
                Err(error)
                    if missing_root_is_absent
                        && error.kind() == NotFound
                        && std::fs::symlink_metadata(store)
                            .is_err_and(|error| error.kind() == NotFound) =>
                {
                    return Some(false);
                }
                Err(_) => return None,
            };
            let mut parent = store.to_path_buf();
            let mut components = Path::new(layout.directory).components().peekable();
            while let Some(std::path::Component::Normal(name)) = components.next() {
                if entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() != name)) {
                    return Some(false);
                }
                components.peek()?;
                parent.push(name);
                entries = std::fs::read_dir(&parent).ok()?;
            }
            return None;
        }
        Err(_) => return None,
    };
    let launch_folder = store
        .join(layout.directory)
        .join(encode_claude_project_path(agent_cwd));
    let leaf = format!("{session_id}{}", layout.suffix);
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
    let store = host_store(agent, project_path, declared, host_env).ok()?;
    let cwd = super::canonicalize_or_raw(project_path);
    transcript_lookup(layout, &store, &cwd.to_string_lossy(), session_id)
}

/// The store the launched pane of `agent` will read and write: the declared
/// `session.agent_config_dir`, which wrappers export after AoE hands the launch
/// its environment, then `config_dir_env` from the host environment or AoE's
/// own, then the default under the launch's `HOME`.
/// A relative directory is the project's, as the launched agent resolves it.
pub fn host_store(
    agent: &str,
    project_path: &str,
    declared: Option<&Path>,
    host_env: &[String],
) -> Result<PathBuf> {
    let store =
        declared_store(agent).with_context(|| format!("{agent} declares no native store"))?;
    let ambient = crate::hooks::resolve_config_dir_override(&store.config_dir_env, host_env)
        .map(PathBuf::from);
    let home = crate::session::environment::resolve_host_environment_value(host_env, "HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let inputs = StoreInputs {
        recorded: None,
        declared,
        ambient: ambient.as_deref(),
        home: home.as_deref(),
        container: false,
    };
    let dir = resolve(&store, &inputs, |path| Ok(path.to_path_buf()))?.dir;
    Ok(super::canonicalize_or_raw(project_path).join(dir))
}

/// The file name `layout` gives `session_id`.
pub fn transcript_name(layout: TranscriptLayout, session_id: &str) -> Result<String> {
    anyhow::ensure!(
        super::is_valid_session_id(session_id),
        "invalid conversation id {session_id:?}"
    );
    Ok(format!("{session_id}{}", layout.suffix))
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
    let encoded_dirs = root.read_dir(projects, PROJECT_DIR_SCAN_MAX)?;
    let capped = encoded_dirs.len() == PROJECT_DIR_SCAN_MAX;
    if capped {
        tracing::warn!(
            target: "session.store",
            root = %root.path().display(),
            scanned = PROJECT_DIR_SCAN_MAX,
            "stopped scanning the account's projects at the cap; a transcript \
             beyond it will not be carried"
        );
    }
    let found = encoded_dirs
        .into_iter()
        .map(|encoded| {
            let relative = projects.join(encoded).join(&leaf);
            let lookup = root.regular_lookup(&relative);
            (relative, lookup)
        })
        .collect();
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

    /// Every route looks the store up by the name a launch records, so both must agree.
    #[test]
    #[serial_test::serial]
    fn the_lookup_and_the_launch_definition_give_one_store() {
        let app = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let manifest = |id: &str, tool: &str, extra: &str| {
            format!(
                "id = \"{id}\"\nname = \"Store\"\nversion = \"1.0.0\"\napi_version = 76\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n\
                 [agent_integrations.launch]\noneshot_flag = \"-p\"\n{extra}"
            )
        };
        let own = "[agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_HOME\"\n\
                   default_dir = \".example\"\n";
        let omp = "[agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--resume\"\n\
                   [agent_integrations.launch.capture]\nbackend = \"omp\"\n\
                   host = \"pane_scoped\"\nsandbox = \"unsupported\"\n";
        for (id, tool, extra, variable) in [
            (
                "aoe.taken",
                "claude",
                String::new(),
                Some("CLAUDE_CONFIG_DIR"),
            ),
            (
                "acme.own",
                "example-own",
                own.to_string(),
                Some("EXAMPLE_HOME"),
            ),
            ("acme.omp", "example-omp", format!("{omp}{own}"), None),
        ] {
            crate::session::test_support::install_agent_plugin(id, &manifest(id, tool, &extra));
            let launched = crate::plugin::agent_integration::declared_agent(
                crate::plugin::registry(),
                tool,
                std::iter::empty(),
            )
            .unwrap_or_else(|| panic!("{tool} is declared"))
            .with_definition(|definition| definition.native_store.cloned())
            .unwrap();
            assert_eq!(declared_store(tool), launched, "{tool}");
            let found = launched.map(|store| store.config_dir_env);
            assert_eq!(found.as_deref(), variable, "{tool}");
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
            assert_eq!((layout.directory, layout.suffix), ("projects", ".jsonl"));
        }
    }
}
