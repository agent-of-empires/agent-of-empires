//! An agent's native conversation store and the transcripts in it, from its declared `store`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::{AgentStoreDeclaration, TranscriptLayout};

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

/// The file name `layout` gives `session_id`.
pub fn transcript_name(layout: TranscriptLayout, session_id: &str) -> Result<String> {
    anyhow::ensure!(
        super::is_valid_session_id(session_id),
        "invalid conversation id {session_id:?}"
    );
    Ok(format!("{session_id}{}", layout.suffix))
}

/// A directory as it was: a retargeted link, a swapped mount or a new folder differs.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirId {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl DirId {
    /// Where `path` leads, with the identity of the directory there. The identity is zero
    /// before it exists. A dangling link does not say where it will lead.
    pub fn leading_to(path: &Path) -> Option<Self> {
        if path.is_symlink() && !path.exists() {
            return None;
        }
        Self::of(path).or_else(|| {
            Some(Self {
                path: super::canonicalize_allowing_missing_leaf(path)?,
                ..Self::default()
            })
        })
    }

    /// Identity of the handle actually used for a proof-bearing read.
    pub(crate) fn from_anchor(root: &AnchoredDir) -> Result<Self> {
        let (dev, ino) = root.identity()?;
        #[cfg(target_os = "macos")]
        let dev = dev as u64;
        anyhow::ensure!(ino != 0, "directory has no observable identity");
        let path = root.path().canonicalize()?;
        root.require_current()?;
        Ok(Self { path, dev, ino })
    }

    /// A helper identity is useful only when the host can compare both actual handles.
    pub(crate) fn from_helper(root: &AnchoredDir, dev: u64, ino: u64) -> Result<Self> {
        let actual = Self::from_anchor(root)?;
        anyhow::ensure!(
            ino != 0 && (actual.dev, actual.ino) == (dev, ino),
            "helper and host directory identities are incomparable"
        );
        Ok(actual)
    }

    pub(crate) fn fork_seed_parts(&self) -> (&Path, u64, u64) {
        (&self.path, self.dev, self.ino)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the directory was there to identify, rather than only its path.
    pub(crate) fn observed(&self) -> bool {
        self.ino != 0
    }

    /// Whether two records name the same directory, without consulting the filesystem.
    pub(crate) fn same_directory(&self, other: &Self) -> bool {
        if self.ino == 0 || other.ino == 0 {
            return self.path == other.path;
        }
        self.ino == other.ino && (self.dev == other.dev || self.path == other.path)
    }

    /// Whether `path` is this directory, however reached: not another one under the same
    /// name. A reboot may renumber the device, so there the recorded path also counts.
    pub fn is_at(&self, path: &Path) -> bool {
        let same_path = || path.canonicalize().is_ok_and(|path| path == self.path);
        if self.ino == 0 {
            return same_path();
        }
        std::fs::metadata(path)
            .is_ok_and(|found| found.ino() == self.ino && (found.dev() == self.dev || same_path()))
    }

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

    /// Whether this is the directory a scan stamped.
    fn is(&self, stamp: Option<&Stamp>) -> bool {
        stamp.is_some_and(|&(dev, ino, ..)| (dev, ino) == (self.dev, self.ino))
    }
}

/// The directories a store's declared `transcript` layout led to for one conversation.
/// The default is a look that could not tell, which proves nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptDirs {
    /// The layout's `<dir>`.
    root: DirId,
    /// Every `{cwd}` folder that held the conversation, by name. Empty when not all of them
    /// could be seen, which proves nothing.
    folders: Vec<(String, DirId)>,
    /// This look found the conversation, whether or not it could see every folder.
    #[serde(default)]
    held: bool,
}

impl TranscriptDirs {
    pub(crate) fn fork_seed_parts(&self) -> (&DirId, &[(String, DirId)], bool) {
        (&self.root, &self.folders, self.held)
    }

    pub fn saw_it(&self) -> bool {
        self.held
    }

    /// Adds the folders `previous` saw under the same root. A replaced folder keeps its
    /// first identity, and an incomplete view stays incomplete.
    pub fn including(mut self, previous: &Self) -> Self {
        if previous.root != self.root && previous.root != DirId::default() {
            return self;
        }
        if previous.folders.is_empty() || self.folders.is_empty() {
            self.folders.clear();
            return self;
        }
        let mut folders = previous.folders.clone();
        for (name, id) in self.folders {
            if !folders.iter().any(|(known, _)| *known == name) {
                folders.push((name, id));
            }
        }
        if folders.len() > PROJECT_DIR_SCAN_MAX {
            folders.clear();
        }
        self.folders = folders;
        self
    }
}

/// Where `store` holds `session_id`. `None` when it is certainly not there; a look that
/// can't tell records nothing to prove from.
pub fn transcript_dirs(
    layout: TranscriptLayout,
    store: &Path,
    session_id: &str,
) -> Option<TranscriptDirs> {
    let leaf = transcript_name(layout, session_id).ok()?;
    let root = store.join(layout.directory);
    // Not created yet. A dangling link may point to an unmounted disk.
    if std::fs::metadata(&root).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && !root.is_symlink()
    {
        return None;
    }
    let Some((root_id, linked)) = DirId::of(&root).zip(own(&root)) else {
        return Some(TranscriptDirs::default());
    };
    // Never stable: the conversation may be in a folder this view missed.
    let unseen = |root| TranscriptDirs {
        root,
        folders: Vec::new(),
        held: false,
    };
    match (0..STABLE_SCAN_ATTEMPTS).find_map(|_| search(&root, &leaf)) {
        None => Some(unseen(root_id)),
        Some(found) if found.holders.is_empty() => (!found.complete).then(|| unseen(root_id)),
        Some(found) => Some(record(&root, root_id, linked, found)),
    }
}

/// The folders `found` saw the file in. It proves nothing if one of their names, or the
/// root, now leads elsewhere.
fn record(root: &Path, root_id: DirId, linked: Own, found: Search) -> TranscriptDirs {
    let folders: Option<Vec<_>> = found
        .holders
        .iter()
        .map(|name| {
            let folder = DirId::of(&root.join(name)).filter(|id| id.is(found.stamps.get(name)))?;
            Some((name.to_str()?.to_owned(), folder))
        })
        .collect();
    let same_root = DirId::of(root).as_ref() == Some(&root_id) && own(root) == Some(linked);
    TranscriptDirs {
        folders: folders
            .filter(|_| found.complete && same_root)
            .unwrap_or_default(),
        root: root_id,
        held: true,
    }
}

/// Whether `entry` holds the file `leaf`; `None` when that can't be told.
fn holds(entry: &Path, leaf: &str) -> Option<bool> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let file = entry.join(leaf);
    match std::fs::metadata(&file) {
        Ok(found) => Some(found.is_file()),
        // A dangling link, folder or file, may point to an unmounted disk.
        Err(error) if error.kind() == NotFound => {
            (entry.exists() && !file.is_symlink()).then_some(false)
        }
        // A stray file holds nothing; a link that leads through one may be an unmounted disk.
        Err(error) => (error.kind() == NotADirectory
            && std::fs::metadata(entry).is_ok_and(|found| !found.is_dir()))
        .then_some(false),
    }
}

/// Scans retried when the store changes while it is searched.
const STABLE_SCAN_ATTEMPTS: usize = 3;
/// A folder changed this recently may change again within the same timestamp.
const SETTLED_SECS: i64 = 2;

/// An entry's device and inode, a folder's `mtime` and `ctime`, which a file moved in or out
/// changes, and the entry's own identity.
type Stamp = (u64, u64, Option<(i64, i64, i64, i64)>, Own);
/// A path's own device, inode and `ctime`, not a link's target: replacing a link, even back
/// to the same place, changes them.
type Own = (u64, u64, i64, i64);

fn own(path: &Path) -> Option<Own> {
    let found = std::fs::symlink_metadata(path).ok()?;
    Some((found.dev(), found.ino(), found.ctime(), found.ctime_nsec()))
}

/// Every entry of `root` by name; `None` when they can't all be listed.
fn stamps(root: &Path) -> Option<BTreeMap<OsString, Stamp>> {
    let mut stamps = BTreeMap::new();
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let found = std::fs::metadata(entry.path())
            .or_else(|_| entry.metadata())
            .ok()?;
        let changed = found.is_dir().then(|| {
            let (mtime, ctime) = (found.mtime(), found.ctime());
            (mtime, found.mtime_nsec(), ctime, found.ctime_nsec())
        });
        let stamp = (found.dev(), found.ino(), changed, own(&entry.path())?);
        stamps.insert(entry.file_name(), stamp);
        if stamps.len() > PROJECT_DIR_SCAN_MAX {
            return None;
        }
    }
    Some(stamps)
}

struct Search {
    stamps: BTreeMap<OsString, Stamp>,
    holders: Vec<OsString>,
    /// Every entry could say whether it holds the file.
    complete: bool,
    /// The last `mtime` among the folders.
    changed: i64,
}

/// Every entry of `root` searched for `leaf`; `None` when the entries changed meanwhile, as
/// a file can move from a folder not yet searched into one already searched.
fn search(root: &Path, leaf: &str) -> Option<Search> {
    let link = own(root)?;
    let mut search = Search {
        stamps: stamps(root)?,
        holders: Vec::new(),
        complete: true,
        changed: i64::MIN,
    };
    for (name, (_, _, changed, _)) in &search.stamps {
        search.changed = changed.map_or(search.changed, |(mtime, ..)| search.changed.max(mtime));
        match holds(&root.join(name), leaf) {
            Some(true) => search.holders.push(name.clone()),
            Some(false) => {}
            None => search.complete = false,
        }
    }
    (stamps(root)? == search.stamps && own(root)? == link).then_some(search)
}

/// Whether the conversation is certainly gone, for a caller about to replace its id: the
/// directories it was seen under are still there, each one can be searched, and none
/// changed while searching.
pub fn transcript_certainly_absent(
    layout: TranscriptLayout,
    store: &Path,
    session_id: &str,
    last: &TranscriptDirs,
) -> bool {
    let Ok(leaf) = transcript_name(layout, session_id) else {
        return false;
    };
    let root = store.join(layout.directory);
    // A folder that is gone may have been moved with the conversation in it.
    let witnessed = || {
        DirId::of(&root).as_ref() == Some(&last.root)
            && last
                .folders
                .iter()
                .all(|(name, folder)| DirId::of(&root.join(name)).as_ref() == Some(folder))
    };
    if last.folders.is_empty() || !witnessed() {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    search(&root, &leaf).is_some_and(|found| {
        found.complete
            && found.holders.is_empty()
            // The search itself saw them, not folders swapped in around it.
            && last
                .folders
                .iter()
                .all(|(name, folder)| folder.is(found.stamps.get(OsStr::new(name))))
            && found.changed.saturating_add(SETTLED_SECS) < now
    }) && witnessed()
}

/// What a later launch needs to prove a conversation deleted.
#[derive(Debug, Clone)]
pub struct LostProof {
    pub store: PathBuf,
    pub layout: TranscriptLayout<'static>,
    pub dirs: TranscriptDirs,
}

impl LostProof {
    pub fn certainly_gone(&self, session_id: &str) -> bool {
        transcript_certainly_absent(self.layout, &self.store, session_id, &self.dirs)
    }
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

    /// Only a search of the same, readable directories proves a conversation gone.
    #[test]
    fn a_transcript_is_gone_only_from_the_directories_that_held_it() {
        let layout = transcript_layout("claude").unwrap();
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
        let seen = transcript_dirs(layout, &store, id).unwrap();
        // Backdates every folder, which a proof needs to have been left alone.
        let settle = |root: &str| {
            let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            for entry in std::fs::read_dir(at(root)).unwrap().flatten() {
                if let Ok(folder) = std::fs::File::open(entry.path()) {
                    folder
                        .set_times(std::fs::FileTimes::new().set_modified(hour_ago))
                        .unwrap();
                }
            }
        };
        let gone = || {
            settle("store/projects");
            transcript_certainly_absent(layout, &store, id, &seen)
        };
        assert!(!gone(), "it is there");
        std::fs::remove_file(&file).unwrap();
        assert!(
            !transcript_certainly_absent(layout, &store, id, &seen),
            "deleted just now"
        );
        assert!(gone(), "deleted");
        // A move between folders during a search shows in their stamps.
        make("one/other");
        std::fs::write(at("one/other/moving"), "").unwrap();
        settle("one");
        let before = stamps(&at("one")).unwrap();
        std::fs::rename(at("one/other/moving"), at("one/launch/moving")).unwrap();
        assert_ne!(stamps(&at("one")), Some(before));
        std::fs::remove_dir_all(at("one/other")).unwrap();
        std::fs::remove_file(at("one/launch/moving")).unwrap();
        // So does a link replaced by another to the same place.
        link("empty", "one/linked");
        let before = stamps(&at("one")).unwrap();
        std::fs::rename(at("one/linked"), at("aside")).unwrap();
        link("empty", "one/linked");
        assert_ne!(stamps(&at("one")), Some(before));
        std::fs::remove_file(at("one/linked")).unwrap();
        std::fs::write(at("one/a-stray-file"), "").unwrap();
        assert!(gone());

        // A link through a file answers ENOTDIR, which is no more telling than a dangling one.
        for from in ["one/through".to_owned(), format!("one/launch/{id}.jsonl")] {
            link("one/a-stray-file/x", &from);
            assert!(!gone(), "{from}");
            let partial = transcript_dirs(layout, &store, id).expect("an ambiguous look");
            assert!(!partial.saw_it());
            std::fs::remove_file(at(&from)).unwrap();
        }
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
        assert_eq!(transcript_dirs(layout, &store, id), None, "nothing seen");
        let file = at(&format!("two/launch/{id}.jsonl"));
        std::fs::write(&file, "").unwrap();
        let seen = transcript_dirs(layout, &store, id).unwrap();
        std::fs::remove_file(&file).unwrap();
        let gone = || {
            settle("store/projects");
            transcript_certainly_absent(layout, &store, id, &seen)
        };
        mode(0o000);
        let denied = gone();
        let enforced = std::fs::read_dir(at("two/launch")).is_err();
        mode(0o700);
        assert_eq!(denied, !enforced);
        assert!(gone(), "access restored");

        // Every folder that held it must still be there, not just the first.
        make("two/resumed");
        let copies = ["launch", "resumed"].map(|dir| at(&format!("two/{dir}/{id}.jsonl")));
        copies
            .iter()
            .for_each(|file| std::fs::write(file, "").unwrap());
        let seen = transcript_dirs(layout, &store, id).unwrap();
        copies
            .iter()
            .for_each(|file| std::fs::remove_file(file).unwrap());
        let gone = |seen: &TranscriptDirs| {
            settle("store/projects");
            transcript_certainly_absent(layout, &store, id, seen)
        };
        assert!(gone(&seen));
        for dir in ["launch", "resumed"] {
            std::fs::rename(at(&format!("two/{dir}")), at("moved-on")).unwrap();
            assert!(!gone(&seen), "{dir} may have been moved away");
            std::fs::rename(at("moved-on"), at(&format!("two/{dir}"))).unwrap();
        }

        // A copy that can't be looked up leaves an incomplete view, which stays one.
        std::fs::write(&copies[0], "").unwrap();
        link("unmounted", "two/dangling");
        let partial = transcript_dirs(layout, &store, id).unwrap();
        std::fs::remove_file(at("two/dangling")).unwrap();
        std::fs::remove_file(&copies[0]).unwrap();
        assert!(!gone(&partial));
        assert!(partial.saw_it(), "incomplete, but it is there");
        for merged in [
            seen.clone().including(&partial),
            partial.clone().including(&seen),
        ] {
            assert!(!gone(&merged));
        }

        // A folder swapped between the scan and its identification is not recorded.
        std::fs::write(&copies[0], "").unwrap();
        let root = at("store/projects");
        let root_id = DirId::of(&root).unwrap();
        let linked = own(&root).unwrap();
        let found = search(&root, &format!("{id}.jsonl")).unwrap();
        std::fs::rename(at("two/launch"), at("moved-on")).unwrap();
        make("two/launch");
        assert!(record(&root, root_id, linked, found).folders.is_empty());
    }
}
