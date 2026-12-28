//! An agent's native conversation store, routed from its declared `store`.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use aoe_plugin_api::agent_integration::AgentStoreDeclaration;

use crate::session::conversation_carry::split_pattern;

/// The store `agent` declares, under its native identity; an ACP key such as
/// `claude-code` maps to the agent whose config it reads.
pub fn declared_store(agent: &str) -> Option<&'static AgentStoreDeclaration> {
    let native = crate::acp::agent_profiles::resolve(agent)
        .native_config_agent
        .unwrap_or(agent);
    crate::agents::native_definition(native)?.native_store
}

/// A directory as it was: a retargeted link, a swapped mount or a new folder differs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirId {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl DirId {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path)
            .ok()
            .filter(|found| found.is_dir())?;
        Some(Self {
            path: std::fs::canonicalize(path).ok()?,
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}

/// The directories a store's declared `conversation_files` pattern led to for one conversation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptDirs {
    /// The folder before the pattern's `*`.
    root: DirId,
    /// The `*` folder that held the conversation, by name.
    folder: (String, DirId),
}

/// Where `store` holds `session_id`; `None` unless its file is there.
pub fn transcript_dirs(store: &Path, pattern: &str, session_id: &str) -> Option<TranscriptDirs> {
    let (root, leaf) = split_pattern(pattern, session_id).ok()?;
    let root = store.join(root);
    let folder = std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .find(|entry| entry.path().join(&leaf).is_file())?;
    Some(TranscriptDirs {
        folder: (
            folder.file_name().into_string().ok()?,
            DirId::of(&folder.path())?,
        ),
        root: DirId::of(&root)?,
    })
}

/// Whether the conversation is certainly gone, for a caller about to replace its id: the
/// directories it was seen under are still there, and each one can be searched.
pub fn transcript_certainly_absent(
    store: &Path,
    pattern: &str,
    session_id: &str,
    last: &TranscriptDirs,
) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let Ok((root, leaf)) = split_pattern(pattern, session_id) else {
        return false;
    };
    let root = store.join(root);
    let (name, folder) = &last.folder;
    // A folder that is gone may have been moved with the conversation in it.
    if DirId::of(&root).as_ref() != Some(&last.root)
        || DirId::of(&root.join(name)).as_ref() != Some(folder)
    {
        return false;
    }
    let Ok(mut entries) = std::fs::read_dir(&root) else {
        return false;
    };
    entries.all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        let file = entry.path().join(&leaf);
        match std::fs::metadata(&file) {
            Ok(found) => !found.is_file(),
            // A dangling link, folder or file, may point to an unmounted disk.
            Err(error) if error.kind() == NotFound => entry.path().exists() && !file.is_symlink(),
            Err(error) => error.kind() == NotADirectory,
        }
    })
}

/// What a later launch needs to prove a conversation deleted.
#[derive(Debug, Clone)]
pub struct LostProof {
    pub store: PathBuf,
    pub pattern: String,
    pub dirs: TranscriptDirs,
}

impl LostProof {
    pub fn certainly_gone(&self, session_id: &str) -> bool {
        transcript_certainly_absent(&self.store, &self.pattern, session_id, &self.dirs)
    }
}

/// The conversation file pattern `agent`'s store declares.
pub fn conversation_files(agent: &str) -> Option<String> {
    declared_store(agent)?.conversation_files.clone()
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
            conversation_files: None,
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
    fn claude_keeps_its_bundled_store_under_both_native_names() {
        for name in ["claude", "claude-code"] {
            let store = declared_store(name).expect("bundled Claude declares a store");
            assert_eq!(store.config_dir_env, "CLAUDE_CONFIG_DIR");
            assert_eq!(store.default_dir, ".claude");
        }
    }

    /// Only a search of the same, readable directories proves a conversation gone.
    #[test]
    fn a_transcript_is_gone_only_from_the_directories_that_held_it() {
        const FILES: &str = "projects/*/{session_id}.jsonl";
        let id = "11111111-1111-4111-8111-111111111111";
        let tmp = tempfile::tempdir().unwrap();
        let at = |path: &str| tmp.path().join(path);
        let make = |path: &str| std::fs::create_dir_all(at(path)).unwrap();
        let link = |to: &str, from: &str| std::os::unix::fs::symlink(at(to), at(from)).unwrap();
        let file = at(&format!("one/launch/{id}.jsonl"));
        for dir in ["store", "one/launch", "two/launch", "empty"] {
            make(dir);
        }
        link("one", "store/projects");
        std::fs::write(&file, "").unwrap();
        let store = at("store");
        let seen = transcript_dirs(&store, FILES, id).unwrap();
        let gone = || transcript_certainly_absent(&store, FILES, id, &seen);
        assert!(!gone(), "it is there");
        std::fs::remove_file(&file).unwrap();
        assert!(gone(), "deleted");
        std::fs::write(at("one/a-stray-file"), "").unwrap();
        assert!(gone());

        link("unmounted", "one/dangling");
        assert!(!gone(), "a dangling folder could hold it");
        std::fs::remove_file(at("one/dangling")).unwrap();
        make("one/other");
        link("unmounted", &format!("one/other/{id}.jsonl"));
        assert!(!gone(), "a dangling file is not a deleted one");
        std::fs::remove_dir_all(at("one/other")).unwrap();

        let mode = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(at("two/launch"), mode).unwrap();
        };
        std::fs::remove_file(at("store/projects")).unwrap();
        link("two", "store/projects");
        assert!(!gone(), "the root was retargeted");
        std::fs::remove_file(at("store/projects")).unwrap();
        link("one", "store/projects");
        std::fs::rename(at("one/launch"), at("moved")).unwrap();
        assert!(!gone(), "its folder may have been moved away");
        link("empty", "one/launch");
        assert!(!gone(), "its folder was replaced");
        std::fs::remove_file(at("one/launch")).unwrap();

        std::fs::remove_file(at("store/projects")).unwrap();
        link("two", "store/projects");
        assert_eq!(transcript_dirs(&store, FILES, id), None, "nothing seen");
        let file = at(&format!("two/launch/{id}.jsonl"));
        std::fs::write(&file, "").unwrap();
        let seen = transcript_dirs(&store, FILES, id).unwrap();
        std::fs::remove_file(&file).unwrap();
        let gone = || transcript_certainly_absent(&store, FILES, id, &seen);
        mode(0o000);
        let denied = gone();
        let enforced = std::fs::read_dir(at("two/launch")).is_err();
        mode(0o700);
        assert_eq!(denied, !enforced);
        assert!(gone(), "access restored");
    }
}
