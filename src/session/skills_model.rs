//! Always-compiled model of skills discovered by AoE.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use super::capture::store::declared_store;
use super::{try_acquire_storage_flock, AnchoredDir, StorageFlock};

/// Reject a `SKILL.md` larger than this before parsing, so a pathological file
/// cannot make the host read an unbounded amount into memory.
pub const MAX_SKILL_MD_BYTES: u64 = 1024 * 1024;

const MAX_SKILL_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SKILL_PACKAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SKILL_PACKAGE_FILES: usize = 1024;
const MAX_SKILL_PACKAGE_DEPTH: usize = 16;

/// A physical host directory from which AoE discovers skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRoot {
    pub id: Cow<'static, str>,
    pub label: &'static str,
    /// Home-relative, or absolute for a store outside the home directory.
    pub relative_path: String,
    /// `dir` with its symlinks resolved: which physical directory `id` names now.
    pub location: String,
    pub consumers: Vec<&'static str>,
    pub primary_agent: &'static str,
    pub legacy: bool,
    /// The folder did not answer, as one on a hung mount never does, so nothing may touch it.
    pub unanswered: bool,
    /// The folder is there. False when it did not answer.
    pub exists: bool,
    #[serde(skip)]
    pub dir: PathBuf,
    /// Reopened for a write, since a symlink can have moved since root discovery.
    #[serde(skip)]
    selector: PathBuf,
    /// The ids AoE's copies in `dir` can carry: those of every root that reaches it. New copies
    /// get the first.
    #[serde(skip)]
    markers: Vec<Cow<'static, str>>,
    #[serde(skip)]
    refresh_agents: Vec<&'static str>,
    #[serde(skip)]
    confirm_source_deletion: bool,
    /// Compatibility selectors whose relation to the opened target is checked only when
    /// orphan cleanup cannot confirm source absence.
    #[serde(skip)]
    compatibility_selectors: Arc<[PathBuf]>,
}

impl SkillRoot {
    fn new(
        home: &Path,
        id: impl Into<Cow<'static, str>>,
        label: &'static str,
        dir: PathBuf,
        consumers: &[&'static str],
        primary_agent: &'static str,
    ) -> Self {
        let id = id.into();
        Self {
            markers: vec![id.clone()],
            selector: dir.clone(),
            refresh_agents: Vec::new(),
            confirm_source_deletion: false,
            compatibility_selectors: Arc::default(),
            id,
            label,
            relative_path: dir
                .strip_prefix(home)
                .unwrap_or(&dir)
                .to_string_lossy()
                .into_owned(),
            location: String::new(),
            consumers: consumers.to_vec(),
            primary_agent,
            legacy: false,
            unanswered: false,
            exists: false,
            dir,
        }
    }

    /// Asks again, since the folder can stop answering after the roots were resolved.
    fn answered(&self) -> Result<&Self, SkillError> {
        let stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
        if self.unanswered || stuck.contains(&self.dir) || stuck.contains(&self.selector) {
            return Err(self.silent());
        }
        drop(stuck);
        if !unanswered(HashSet::from([self.selector.clone()])).is_empty() {
            return Err(self.silent());
        }
        Ok(self)
    }

    fn silent(&self) -> SkillError {
        SkillError::Unanswered(format!(
            "The {} skills folder {} did not answer, so nothing was changed there. Check \
             that the drive it is on is connected, then try again.",
            self.label,
            self.dir.display()
        ))
    }

    /// Runs `work`, which must not change the folder, as [`while_answering`] does.
    fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> Result<T, SkillError> + Send + 'static,
    ) -> Result<T, SkillError> {
        let root = self.answered()?.clone();
        while_root_answering(self, move || work(&root)).unwrap_or_else(|_| Err(self.silent()))
    }
}

/// How long a skills folder has to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// How long work on a folder that answers may go without progress, as on a hung mount below it.
const STALL_WAIT: Duration = Duration::from_secs(10);

/// The folders asked and not heard from yet, with when they were asked.
static ASKED: Mutex<BTreeMap<PathBuf, Instant>> = Mutex::new(BTreeMap::new());
static ANSWERED: Condvar = Condvar::new();

/// The folder of each work that was given up and has not ended.
static STUCK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The ones of `dirs` that new work must stay out of: those that are silent, and those where
/// earlier work is stuck.
fn unanswered(dirs: HashSet<PathBuf>) -> HashSet<PathBuf> {
    let stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let (mut out, rest): (HashSet<_>, _) = dirs.into_iter().partition(|dir| stuck.contains(dir));
    out.extend(silent(rest));
    out
}

/// The ones of `dirs` that do not answer within [`ANSWER_WAIT`]. A thread blocked on a hung mount
/// cannot be stopped, so each folder has at most one, which later calls find still waiting.
fn silent(dirs: HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut unasked = HashSet::new();
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    for dir in &dirs {
        if asked.contains_key(dir) {
            continue;
        }
        let asking = dir.clone();
        let ask = move || {
            _ = std::fs::canonicalize(&asking);
            _ = std::fs::read_dir(&asking).map(|mut entries| entries.next());
            let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
            asked.remove(&asking);
            ANSWERED.notify_all();
        };
        let name = "aoe-skills-folder".to_string();
        match std::thread::Builder::new().name(name).spawn(ask) {
            Ok(_) => {
                asked.insert(dir.clone(), Instant::now());
            }
            Err(error) => {
                warn!(target: "session.skills", dir = %dir.display(), %error, "could not check a skills folder");
                unasked.insert(dir.clone());
            }
        }
    }
    loop {
        let left = dirs
            .iter()
            .filter_map(|dir| ANSWER_WAIT.checked_sub(asked.get(dir)?.elapsed()))
            .max();
        let Some(left) = left else {
            return dirs
                .into_iter()
                .filter(|dir| asked.contains_key(dir) || unasked.contains(dir))
                .collect();
        };
        asked = ANSWERED
            .wait_timeout(asked, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// What [`while_answering`] and the thread it waits for tell each other.
struct Work {
    dir: PathBuf,
    aliases: Mutex<Vec<PathBuf>>,
    phase: Mutex<Phase>,
    progress: Mutex<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Reading,
    /// In [`Work::change`].
    Changing,
    /// The caller was told that this work failed, so it may start no change.
    GivenUp,
}

/// The work did not end in time.
#[derive(Debug)]
struct GivenUp {
    /// It was in the middle of a change, which can still land.
    changing: bool,
}

thread_local! {
    static WORK: RefCell<Option<Arc<Work>>> = const { RefCell::new(None) };
}

impl Work {
    fn progressed() {
        WORK.with_borrow(|work| {
            if let Some(work) = work {
                *work.progress.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
            }
        });
    }

    fn new(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            dir: dir.to_path_buf(),
            aliases: Mutex::new(Vec::new()),
            phase: Mutex::new(Phase::Reading),
            progress: Mutex::new(Instant::now()),
        })
    }

    fn at_target(dir: &Path) {
        WORK.with_borrow(|work| {
            if let Some(work) = work {
                let phase = work.phase();
                if *phase == Phase::GivenUp {
                    return;
                }
                let mut aliases = work.aliases.lock().unwrap_or_else(PoisonError::into_inner);
                if dir != work.dir && !aliases.iter().any(|alias| alias == dir) {
                    aliases.push(dir.to_path_buf());
                }
            }
        });
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn given_up() -> bool {
        WORK.with_borrow(|work| (work.as_ref()).is_some_and(|w| *w.phase() == Phase::GivenUp))
    }

    /// Counts as progress, and fails once the work was given up.
    fn proceed() -> std::io::Result<()> {
        if Self::given_up() {
            return Err(std::io::Error::other("given up"));
        }
        Self::progressed();
        Ok(())
    }

    /// Runs `change` on what the user sees, or returns `None` when the work was given up. Whoever
    /// gives up meanwhile learns that a change had started, so only a read that decides what the
    /// change restores belongs in `change`.
    fn change<T>(change: impl FnOnce() -> T) -> Option<T> {
        let Some(work) = WORK.with_borrow(Clone::clone) else {
            return Some(change());
        };
        {
            let mut phase = work.phase();
            if *phase == Phase::GivenUp {
                return None;
            }
            *phase = Phase::Changing;
        }
        Self::progressed();
        let changed = change();
        Self::progressed();
        let mut phase = work.phase();
        if *phase == Phase::Changing {
            *phase = Phase::Reading;
        }
        Some(changed)
    }

    fn stalled(&self) -> bool {
        let progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        progress.elapsed() >= STALL_WAIT
    }
}

/// Takes work that was given up off [`STUCK`] when it ends.
struct WorkEnd(Arc<Work>);

impl Drop for WorkEnd {
    fn drop(&mut self) {
        let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
        if *self.0.phase() == Phase::GivenUp {
            let aliases = self
                .0
                .aliases
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for own in std::iter::once(&self.0.dir).chain(aliases.iter()) {
                if let Some(index) = stuck.iter().position(|dir| dir == own) {
                    stuck.swap_remove(index);
                }
            }
        }
    }
}

/// Counts every read as progress, and fails once the work was given up.
struct Progressing<R>(R);

impl<R: Read> Read for Progressing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.0.read(buf)?;
        Work::proceed()?;
        Ok(read)
    }
}

/// Runs `work` on `dir` on a thread of its own, however long it takes, but gives up on it once
/// `dir` no longer answers or the work makes no progress. The thread cannot be stopped, so `work`
/// makes each change through [`Work::change`].
fn while_answering<T: Send + 'static>(
    dir: &Path,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, GivenUp> {
    while_answering_keys(dir, &[], work)
}

fn while_root_answering<T: Send + 'static>(
    root: &SkillRoot,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, GivenUp> {
    while_answering_keys(&root.dir, std::slice::from_ref(&root.selector), work)
}

fn while_answering_keys<T: Send + 'static>(
    dir: &Path,
    aliases: &[PathBuf],
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, GivenUp> {
    const ASK_EVERY: Duration = Duration::from_millis(500);
    let (done, result) = mpsc::channel();
    let shared = Work::new(dir);
    shared
        .aliases
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            aliases
                .iter()
                .filter(|alias| alias.as_path() != dir)
                .cloned(),
        );
    let own = shared.clone();
    let work = move || {
        WORK.set(Some(own.clone()));
        // Dropped after `done`, so nobody gives up on work whose end already passed.
        let _end = WorkEnd(own);
        let done = done;
        _ = done.send(work());
    };
    let name = "aoe-skills-work".to_string();
    let thread = match std::thread::Builder::new().name(name).spawn(work) {
        Ok(thread) => thread,
        Err(error) => {
            warn!(target: "session.skills", dir = %dir.display(), %error, "could not open a skills folder");
            return Err(GivenUp { changing: false });
        }
    };
    loop {
        match result.recv_timeout(ASK_EVERY) {
            Ok(value) => return Ok(value),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Other work that is stuck here says nothing about this one.
                let silent = !silent(HashSet::from([dir.to_path_buf()])).is_empty();
                if !silent && !shared.stalled() {
                    continue;
                }
                let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
                match result.try_recv() {
                    Ok(value) => return Ok(value),
                    Err(mpsc::TryRecvError::Disconnected) => continue,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                let last = std::mem::replace(&mut *shared.phase(), Phase::GivenUp);
                stuck.push(dir.to_path_buf());
                stuck.extend(
                    shared
                        .aliases
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter()
                        .cloned(),
                );
                return Err(GivenUp {
                    changing: last == Phase::Changing,
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => match thread.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => return Err(GivenUp { changing: false }),
            },
        }
    }
}

/// Makes `dir` look like a folder that was asked long ago and never answered.
#[cfg(any(test, debug_assertions))]
pub fn hang_for_test(dir: &Path) {
    let long_ago = Instant::now().checked_sub(ANSWER_WAIT * 2).unwrap();
    ASKED.lock().unwrap().insert(dir.to_path_buf(), long_ago);
}

/// Tells the user which folders, by label, a skills list leaves out.
pub fn unanswered_note<'a>(labels: impl Iterator<Item = &'a str>) -> Option<String> {
    let labels: Vec<_> = labels.collect();
    (!labels.is_empty()).then(|| {
        format!(
            "Skills are missing from this list, because these skills folders did not answer: {}. \
             Check that the drive they are on is connected, then load the list again.",
            labels.join(", ")
        )
    })
}

struct StaticRoot {
    id: &'static str,
    label: &'static str,
    relative_path: &'static str,
    consumers: &'static [&'static str],
    primary_agent: &'static str,
    legacy: bool,
}

const STATIC_ROOTS: &[StaticRoot] = &[
    // Prime Agent also loads this standard root (upstream
    // `packages/coding-agent/docs/skills.md` lists `~/.agents/skills/` alongside
    // `~/.prime/agent/skills/`), so it is a consumer even though its own root below is where
    // AoE writes managed skills.
    StaticRoot {
        id: "agents-standard",
        label: "Agent Skills",
        relative_path: ".agents/skills",
        consumers: &["codex", "opencode", "prime-agent"],
        primary_agent: "codex",
        legacy: false,
    },
    StaticRoot {
        id: "gemini-user",
        label: "Gemini",
        relative_path: ".gemini/skills",
        consumers: &["gemini"],
        primary_agent: "gemini",
        legacy: false,
    },
    StaticRoot {
        id: "opencode-user",
        label: "OpenCode",
        relative_path: ".config/opencode/skills",
        consumers: &["opencode"],
        primary_agent: "opencode",
        legacy: false,
    },
    StaticRoot {
        id: "kimi-legacy",
        label: "Kimi (legacy)",
        relative_path: ".kimi-code/skills",
        consumers: &["kimi"],
        primary_agent: "kimi",
        legacy: true,
    },
    StaticRoot {
        id: "prime-agent-user",
        label: "Prime Agent",
        relative_path: ".prime/agent/skills",
        consumers: &["prime-agent"],
        primary_agent: "prime-agent",
        legacy: false,
    },
];

/// Select roots lexically, then resolve every physical identity inside the bounded lookup.
/// Store export/default comparisons are not needed to discover a directory.
pub fn skill_roots(
    home: &Path,
    declared: impl Fn(&str) -> Option<PathBuf>,
    ambient: impl Fn(&str) -> Option<String>,
) -> Vec<SkillRoot> {
    let roots = lexical_skill_roots(home, declared, ambient);
    let places = root_places(roots.iter().map(|root| root.selector.clone()).collect());
    resolved_roots(roots, &places)
}

/// Resolve launch destinations first. An existing copy can require another logical root's
/// identity to prove that its marker belongs to this physical destination.
pub fn launch_skill_roots(
    home: &Path,
    agent: &str,
    declared: impl Fn(&str) -> Option<PathBuf>,
    ambient: impl Fn(&str) -> Option<String>,
) -> Vec<SkillRoot> {
    let roots = lexical_skill_roots(home, declared, ambient);
    let selected: HashSet<_> = roots
        .iter()
        .filter(|root| root.primary_agent == agent || root.refresh_agents.contains(&agent))
        .map(|root| root.id.clone())
        .collect();
    let needed: HashSet<_> = roots
        .iter()
        .filter(|root| selected.contains(&root.id))
        .map(|root| root.selector.clone())
        .collect();
    let mut places = root_places(needed.clone());
    let resolved = resolved_roots(roots.clone(), &places);
    let mut markers = HashSet::new();
    let mut seen = HashSet::new();
    let known_markers: Vec<_> = roots
        .iter()
        .flat_map(|root| root.markers.iter().cloned())
        .collect();
    for root in resolved.iter().filter(|root| selected.contains(&root.id)) {
        if !root.exists || !seen.insert(root.dir.clone()) {
            continue;
        }
        let known_markers = known_markers.clone();
        let found = root.read(move |root| {
            let store = open_store(&root.dir, "")?;
            let mut found = HashSet::new();
            for entry in store
                .read_dir(Path::new(""), usize::MAX)
                .map_err(SkillError::Io)?
            {
                Work::proceed()?;
                if !matches!(
                    entry_kind(&store, Path::new(&entry)),
                    Ok(Some(EntryKind::Dir))
                ) {
                    continue;
                }
                let Some(name) = entry.to_str() else {
                    continue;
                };
                let directory = name
                    .strip_prefix(BACKUP_PREFIX)
                    .and_then(|rest| rest.split_once('.'))
                    .map_or(name, |(_, name)| name);
                let Ok(copy) = store.child(Path::new(&entry)) else {
                    continue;
                };
                if let Some(marker) = marker_at(&copy, &known_markers, directory) {
                    if !root
                        .markers
                        .iter()
                        .any(|known| known.as_ref() == marker.root.as_str())
                    {
                        found.insert(marker.root);
                    }
                }
            }
            Ok(found)
        });
        if let Ok(found) = found {
            markers.extend(found);
        }
    }
    let aliases = roots
        .iter()
        .filter(|root| {
            root.markers
                .iter()
                .any(|marker| markers.contains(marker.as_ref()))
        })
        .map(|root| root.selector.clone())
        .filter(|dir| !needed.contains(dir))
        .collect();
    places.extend(root_places(aliases));
    let compatibility: Arc<[_]> = roots
        .iter()
        .filter(|root| root.confirm_source_deletion)
        .map(|root| root.selector.clone())
        .collect();
    resolved_roots(roots, &places)
        .into_iter()
        .filter(|root| selected.contains(&root.id))
        .map(|mut root| {
            root.compatibility_selectors = compatibility.clone();
            root
        })
        .collect()
}

fn lexical_skill_roots(
    home: &Path,
    declared: impl Fn(&str) -> Option<PathBuf>,
    ambient: impl Fn(&str) -> Option<String>,
) -> Vec<SkillRoot> {
    let agents: Vec<_> = crate::agents::native_agents().collect();
    let mut roots = Vec::new();
    for agent in &agents {
        let (Some(skills), Some(store)) = (agent.native_skills, declared_store(agent.name)) else {
            continue;
        };
        let store_dir = declared(agent.name)
            .or_else(|| {
                ambient(&store.config_dir_env)
                    .map(PathBuf::from)
                    .filter(|dir| dir.is_absolute())
            })
            .unwrap_or_else(|| home.join(&store.default_dir));
        roots.push(SkillRoot::new(
            home,
            format!("{}-user", agent.name),
            &skills.label,
            store_dir.join(&skills.dir),
            &[agent.name],
            agent.name,
        ));
    }
    roots.extend(STATIC_ROOTS.iter().map(|root| SkillRoot {
        legacy: root.legacy,
        ..SkillRoot::new(
            home,
            root.id,
            root.label,
            home.join(root.relative_path),
            root.consumers,
            root.primary_agent,
        )
    }));
    for agent in &agents {
        for row in agent.native_skill_roots {
            let mut root = SkillRoot::new(
                home,
                row.id.clone(),
                &row.label,
                home.join(&row.home_dir),
                &[agent.name],
                "",
            );
            root.markers = vec![row.marker.clone().into()];
            root.confirm_source_deletion = true;
            if row.on_launch
                == Some(aoe_plugin_api::agent_integration::AgentSkillLaunchPolicy::RefreshOnly)
            {
                root.refresh_agents.push(agent.name);
            }
            roots.push(root);
        }
    }
    roots
}

fn root_places(dirs: HashSet<PathBuf>) -> HashMap<PathBuf, Place> {
    let silent = unanswered(dirs.clone());
    dirs.into_iter()
        .filter(|dir| !silent.contains(dir))
        .filter_map(|dir| {
            let asked = dir.clone();
            let place = while_answering(&dir, move || {
                #[cfg(test)]
                tests::probe_identity(&asked);
                Place {
                    reached: reached_dir(&asked),
                    exists: asked.is_dir(),
                }
            })
            .ok()?;
            Some((dir, place))
        })
        .collect()
}

fn resolved_roots(mut roots: Vec<SkillRoot>, places: &HashMap<PathBuf, Place>) -> Vec<SkillRoot> {
    let physical: Vec<_> = roots
        .iter()
        .map(|root| {
            places
                .get(&root.dir)
                .map_or_else(|| root.dir.clone(), |place| place.reached.clone())
        })
        .collect();
    let original = roots.clone();
    for (i, root) in roots.iter_mut().enumerate() {
        root.unanswered = !places.contains_key(&root.dir);
        root.exists = places.get(&root.dir).is_some_and(|place| place.exists);
        let mut markers = Vec::new();
        for (_, alias) in original
            .iter()
            .enumerate()
            .filter(|(j, _)| physical[*j] == physical[i])
        {
            for marker in &alias.markers {
                if !markers.contains(marker) {
                    markers.push(marker.clone());
                }
            }
            for agent in &alias.refresh_agents {
                if !root.refresh_agents.contains(agent) {
                    root.refresh_agents.push(agent);
                }
            }
            root.confirm_source_deletion |= alias.confirm_source_deletion;
            if STATIC_ROOTS.iter().any(|fixed| fixed.id == alias.id) {
                let preferred = markers
                    .iter()
                    .position(|marker| marker == &alias.markers[0])
                    .unwrap();
                markers.swap(0, preferred);
            }
        }
        root.markers = markers;
        root.location = physical[i].to_string_lossy().into_owned();
        root.dir = physical[i].clone();
    }
    roots
}

struct Place {
    reached: PathBuf,
    exists: bool,
}

/// `dir` with the symlinks in the part of it that exists resolved.
fn reached_dir(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find_map(|above| {
            let below = dir.strip_prefix(above).ok()?;
            let mut reached = std::fs::canonicalize(above).ok()?;
            if !below.as_os_str().is_empty() {
                reached.push(below);
            }
            Some(reached)
        })
        .unwrap_or_else(|| dir.to_path_buf())
}

/// The roots outside any session: `profile`'s config and host environment,
/// looked up as a launch does.
pub fn host_skill_roots(profile: &str) -> Result<Vec<SkillRoot>> {
    let profile = super::config::effective_profile(profile);
    host_skill_roots_in(&super::config::profile_config::resolve_config_or_warn(
        &profile,
    ))
}

/// [`host_skill_roots`] for a resolved config. Touches the store, which can be on a slow mount.
pub fn host_skill_roots_in(config: &super::Config) -> Result<Vec<SkillRoot>> {
    let home = super::instance::host_home(&config.environment)
        .context("could not resolve home dir for skills discovery")?;
    Ok(skill_roots(
        &home,
        |tool| config.session.agent_config_dir_for(tool, &home),
        |var| crate::hooks::resolve_config_dir_override(var, &config.environment),
    ))
}

pub fn skill_root<'a>(roots: &'a [SkillRoot], id: &str) -> Option<&'a SkillRoot> {
    roots.iter().find(|root| root.id == id)
}

fn physical_location(dir: &Path) -> String {
    super::capture::canonicalize_or_raw(dir)
        .to_string_lossy()
        .into_owned()
}

/// Root `id`, which the user looked at while it was at `reviewed`.
fn reviewed_root<'a>(
    roots: &'a [SkillRoot],
    id: &str,
    reviewed: &str,
) -> Result<&'a SkillRoot, SkillError> {
    skill_root(roots, id).ok_or_else(|| {
        SkillError::Moved(format!(
            "AoE no longer uses the skills folder {reviewed}. Nothing was changed. \
             Load the skills list again to see the current folders."
        ))
    })
}

/// Opens `root` for a write the user decided on while it was at `reviewed`, refused if it is
/// elsewhere now.
fn open_reviewed(root: &SkillRoot, reviewed: &str) -> Result<AnchoredDir, SkillError> {
    let label = root.label;
    let store = match open_located(&root.selector) {
        Err(error) if is_missing(&error) => {
            return Err(SkillError::Moved(format!(
                "The {label} skills folder {reviewed} is gone. Nothing was changed. \
                 Load the skills list again to see the current folders."
            )))
        }
        store => store.map_err(SkillError::Io)?,
    };
    let now = store.path().to_string_lossy();
    if now != reviewed {
        return Err(SkillError::Moved(format!(
            "The {label} skills folder is now {now}, not {reviewed}. Nothing was changed. \
             Look at the skill in the new folder, then try again."
        )));
    }
    Ok(store)
}

/// Opens `dir`, following its symlinks. The handle's `path` is the physical directory it holds.
fn open_located(dir: &Path) -> Result<AnchoredDir> {
    let location = std::fs::canonicalize(dir)?;
    let opened = AnchoredDir::open(&location)?;
    anyhow::ensure!(
        std::fs::canonicalize(&location)? == location
            && AnchoredDir::open(&location)?.identity()? == opened.identity()?,
        "{} changed while AoE opened it; try again",
        location.display()
    );
    Ok(opened)
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// The root an agent's managed skills are written to. `None` for an agent with
/// no known skills location, which is most of the registry.
pub fn primary_root_for_agent<'a>(roots: &'a [SkillRoot], agent: &str) -> Option<&'a SkillRoot> {
    roots.iter().find(|root| root.primary_agent == agent)
}

/// Where a skill was discovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SkillProvenance {
    External { root: String },
    AoeManaged,
}

impl SkillProvenance {
    /// The provenance string shown in logs, e.g. `external:claude-user`,
    /// `aoe-managed`.
    pub fn label(&self) -> String {
        match self {
            SkillProvenance::External { root } => format!("external:{root}"),
            SkillProvenance::AoeManaged => "aoe-managed".to_string(),
        }
    }

    /// Only the AoE-managed layer accepts writes; host-discovered skills are
    /// read-only and must be adopted before editing.
    pub fn is_writable(&self) -> bool {
        matches!(self, SkillProvenance::AoeManaged)
    }

    /// The short source name shown to a user, e.g. `AoE`, `Claude`, `Gemini`.
    pub fn source_label(&self, roots: &[SkillRoot]) -> &'static str {
        match self {
            SkillProvenance::AoeManaged => "AoE",
            SkillProvenance::External { root } => skill_root(roots, root)
                .map(|entry| entry.label)
                // An unknown root cannot be labelled, but it is still a real
                // directory on disk, so say so rather than showing nothing.
                .unwrap_or("Unknown"),
        }
    }
}

/// One discovered skill's list-safe metadata: its identity (`directory`), its frontmatter
/// `name`/`description`, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSkill {
    pub provenance: SkillProvenance,
    pub directory: String,
    pub name: String,
    pub description: String,
}

/// A skill read in full: its metadata plus the raw `SKILL.md` content.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSkill {
    pub provenance: SkillProvenance,
    pub directory: String,
    pub name: String,
    pub description: String,
    pub content: String,
    /// The physical root directory an external skill was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

/// A skills store operation that failed for a caller-attributable reason.
#[derive(Debug)]
pub enum SkillError {
    /// Bad directory/agent name, unparseable content, or a name/directory
    /// mismatch: the caller's input is wrong.
    InvalidInput(String),
    /// No skill with that identity exists.
    NotFound(String),
    /// The managed destination already exists; the operation never overwrites.
    Collision(String),
    /// The root is no longer the directory the user reviewed.
    Moved(String),
    /// The root's folder does not answer; it was not touched.
    Unanswered(String),
    /// A filesystem failure the caller cannot fix.
    Io(anyhow::Error),
}

impl From<std::io::Error> for SkillError {
    fn from(e: std::io::Error) -> Self {
        SkillError::Io(e.into())
    }
}

/// Frontmatter fields AoE reads. Unknown keys (`version`, `author`, `metadata`,
/// vendor blocks) are ignored on read and dropped on scaffold.
#[derive(Debug, Serialize, Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}

/// A parsed `SKILL.md`: the two required frontmatter fields plus the verbatim
/// markdown body.
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// Parse a `SKILL.md`: an opening `---` fence on the first line, a closing `---` line, YAML
/// frontmatter with non-empty `name` and `description`, then the verbatim body.
pub fn parse_skill_md(content: &str) -> Result<ParsedSkill> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let after_open = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
        .context("SKILL.md must begin with a \"---\" frontmatter fence")?;
    let (frontmatter, body) = split_closing_fence(after_open)
        .context("SKILL.md frontmatter is not closed by a \"---\" line")?;
    let fm: Frontmatter = serde_saphyr::from_str_with_options(frontmatter, crate::yaml::options())
        .context("failed to parse SKILL.md frontmatter as YAML")?;
    if fm.name.trim().is_empty() {
        bail!("SKILL.md frontmatter \"name\" is empty");
    }
    if fm.description.trim().is_empty() {
        bail!("SKILL.md frontmatter \"description\" is empty");
    }
    Ok(ParsedSkill {
        name: fm.name,
        description: fm.description,
        body: body.to_string(),
    })
}

/// Split the post-opening-fence text at the first line that is exactly `---` (CRLF tolerated),
/// returning `(frontmatter, body)`.
fn split_closing_fence(after_open: &str) -> Option<(&str, &str)> {
    let mut idx = 0;
    for line in after_open.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&after_open[..idx], &after_open[idx + line.len()..]));
        }
        idx += line.len();
    }
    None
}

/// The AoE-managed skills store directory, `<app_dir>/skills`. This is the only
/// writable layer and one of the two roots the `fs.*` RPCs may touch.
pub fn managed_skills_dir() -> Result<PathBuf> {
    Ok(super::get_app_dir()?.join("skills"))
}

/// Discover every skill across all host-discovered roots and the managed store, source-qualified
/// and sorted deterministically (by provenance label, then directory). A root that stops
/// answering meanwhile is left out and marked.
pub fn discover(roots: &mut [SkillRoot], app_dir: &Path) -> Vec<DiscoveredSkill> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots.iter_mut() {
        if root.answered().is_err() {
            root.unanswered = true;
            continue;
        }
        if !seen.insert(root.dir.clone()) {
            continue;
        }
        let asked = root.clone();
        let found = while_root_answering(root, move || {
            let mut found = Vec::new();
            let provenance = SkillProvenance::External {
                root: asked.id.to_string(),
            };
            collect_from_dir(&asked.dir, &provenance, &asked.markers, &mut found);
            found
        });
        match found {
            Ok(found) => out.extend(found),
            Err(_) => root.unanswered = true,
        }
    }
    collect_from_dir(
        &app_dir.join("skills"),
        &SkillProvenance::AoeManaged,
        &[],
        &mut out,
    );
    out.sort_by(|a, b| {
        a.provenance
            .label()
            .cmp(&b.provenance.label())
            .then_with(|| a.directory.cmp(&b.directory))
    });
    out
}

/// Enumerate immediate child dirs of `root` that hold a `SKILL.md`, parse each, and push the
/// metadata. A copy carrying one of `markers` is AoE's own and skipped.
fn collect_from_dir(
    root: &Path,
    provenance: &SkillProvenance,
    markers: &[Cow<'static, str>],
    out: &mut Vec<DiscoveredSkill>,
) {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!(target: "session.skills", root = %root.display(), error = %e, "failed to read skills dir");
            return;
        }
    };
    for entry in entries.flatten() {
        Work::progressed();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {}
            _ => continue,
        }
        if !markers.is_empty()
            && AnchoredDir::open(&entry.path())
                .is_ok_and(|copy| marker_at(&copy, markers, &name).is_some())
        {
            continue;
        }
        let skill_md = entry.path().join("SKILL.md");
        match std::fs::symlink_metadata(&skill_md) {
            Ok(m) if m.file_type().is_file() => {}
            _ => continue,
        }
        let content = match read_file_capped(&skill_md, MAX_SKILL_MD_BYTES) {
            Ok(c) => c,
            Err(e) => {
                warn!(target: "session.skills", path = %skill_md.display(), error = %e, "failed to read SKILL.md");
                continue;
            }
        };
        match parse_skill_md(&content) {
            Ok(parsed) => out.push(DiscoveredSkill {
                provenance: provenance.clone(),
                directory: name,
                name: parsed.name,
                description: parsed.description,
            }),
            Err(e) => {
                warn!(target: "session.skills", path = %skill_md.display(), error = %e, "skipping malformed SKILL.md");
            }
        }
    }
}

/// Read one source-qualified skill in full.
pub fn read_skill(
    roots: &[SkillRoot],
    app_dir: &Path,
    provenance: &SkillProvenance,
    directory: &str,
) -> Result<ReadSkill, SkillError> {
    validate_dir_name(directory)?;
    let (content, location) = match provenance {
        SkillProvenance::External { root } => {
            let directory = directory.to_string();
            known_root(roots, root)?.read(move |root| {
                let store = open_store(&root.dir, &directory)?;
                let content = read_skill_md(&skill_in(&store, &directory)?, &directory)?;
                Ok((content, Some(store.path().to_string_lossy().into_owned())))
            })?
        }
        SkillProvenance::AoeManaged => {
            let skill = open_skill(&app_dir.join("skills"), directory)?;
            (read_skill_md(&skill, directory)?, None)
        }
    };
    let parsed = parse_skill_md(&content).map_err(|e| SkillError::InvalidInput(e.to_string()))?;
    Ok(ReadSkill {
        provenance: provenance.clone(),
        directory: directory.to_string(),
        name: parsed.name,
        description: parsed.description,
        content,
        location,
    })
}

/// Create a new managed skill with a scaffolded `SKILL.md` (frontmatter `name` equal to the
/// directory).
pub fn create_skill(
    app_dir: &Path,
    directory: &str,
    description: Option<&str>,
) -> Result<(), SkillError> {
    validate_dir_name(directory)?;
    let managed = app_dir.join("skills");
    let final_path = managed.join(directory);
    if final_path.exists() {
        return Err(SkillError::Collision(directory.to_string()));
    }
    let description = description
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or("Describe when this skill should be used.");
    let content = scaffold(directory, description).map_err(SkillError::Io)?;
    if content.len() as u64 > MAX_SKILL_MD_BYTES {
        return Err(SkillError::InvalidInput(
            "scaffolded SKILL.md exceeds the size limit".to_string(),
        ));
    }
    parse_skill_md(&content).map_err(|e| SkillError::InvalidInput(e.to_string()))?;
    std::fs::create_dir_all(&managed)?;
    let staging = new_staging_dir(&managed)?;
    let result = (|| {
        std::fs::write(staging.join("SKILL.md"), &content)?;
        rename_staging(&staging, &final_path, directory)
    })();
    if result.is_err() {
        _ = std::fs::remove_dir_all(&staging);
    }
    result
}

/// Overwrite a managed skill's `SKILL.md` with validated content. Like [`delete_skill`], never
/// looks at a host root, which may not answer.
pub fn edit_skill(app_dir: &Path, directory: &str, content: &str) -> Result<(), SkillError> {
    validate_dir_name(directory)?;
    let managed_root = app_dir.join("skills");
    if !managed_root.join(directory).exists() {
        return Err(not_managed(directory));
    }
    // The managed dir exists: confirm it is a real, in-store directory (not a
    // symlink pointing at a host path) before writing SKILL.md into it.
    let managed_dir = open_skill(&managed_root, directory)?;
    let managed_md = managed_dir.path().join("SKILL.md");
    if !managed_md.is_file() {
        return Err(not_managed(directory));
    }
    if content.len() as u64 > MAX_SKILL_MD_BYTES {
        return Err(SkillError::InvalidInput(
            "SKILL.md is too large".to_string(),
        ));
    }
    parse_skill_md(content).map_err(|e| SkillError::InvalidInput(e.to_string()))?;
    write_atomic(&managed_md, content)?;
    Ok(())
}

/// Delete a managed skill directory.
pub fn delete_skill(app_dir: &Path, directory: &str) -> Result<(), SkillError> {
    validate_dir_name(directory)?;
    let managed_root = app_dir.join("skills");
    let managed = match open_skill(&managed_root, directory) {
        Ok(managed) => managed,
        Err(SkillError::NotFound(_)) => return Err(not_managed(directory)),
        Err(error) => return Err(error),
    };
    validate_skill_md_at(&managed, directory)?;
    std::fs::remove_dir_all(managed.path())?;
    Ok(())
}

/// Copy a host-discovered skill into the managed store, leaving the original untouched. Refused
/// when the source root is not at `reviewed`, its location when the user looked at the skill.
/// Returns the managed name and the location of the root it was copied from.
pub fn adopt_skill(
    roots: &[SkillRoot],
    app_dir: &Path,
    source: &SkillProvenance,
    directory: &str,
    dest: Option<&str>,
    reviewed: Option<&str>,
) -> Result<(String, String), SkillError> {
    validate_dir_name(directory)?;
    let root = match source {
        SkillProvenance::External { root } => root,
        SkillProvenance::AoeManaged => {
            return Err(SkillError::InvalidInput(
                "cannot adopt an already AoE-managed skill".to_string(),
            ))
        }
    };
    let root = match reviewed {
        Some(reviewed) => reviewed_root(roots, root, reviewed)?,
        None => known_root(roots, root)?,
    };
    let dest_name = dest.unwrap_or(directory);
    validate_dir_name(dest_name)?;
    let managed = app_dir.join("skills");
    let final_path = managed.join(dest_name);
    let (directory, reviewed) = (directory.to_string(), reviewed.map(str::to_string));
    let (taken, collision) = (final_path.clone(), dest_name.to_string());
    let (staging, location) = root.read(move |root| {
        let reviewed = reviewed
            .map(|reviewed| open_reviewed(root, &reviewed))
            .transpose()?;
        let current = open_store(&root.dir, &directory)?;
        let store = reviewed.unwrap_or(current);
        let src_dir = skill_in(&store, &directory)?;
        validate_skill_md_at(&src_dir, &directory)?;
        if taken.exists() {
            return Err(SkillError::Collision(collision));
        }
        std::fs::create_dir_all(&managed)?;
        let staging = Staging(new_staging_dir(&managed)?);
        std::fs::canonicalize(&staging.0)
            .map_err(anyhow::Error::from)
            .and_then(|staging| copy_tree_no_symlinks(&src_dir, &AnchoredDir::open(&staging)?))
            .map_err(SkillError::Io)?;
        Ok((staging, store.path().to_string_lossy().into_owned()))
    })?;
    // Adopting a copy AoE propagated produces an ordinary managed skill, not one carrying a
    // deployment marker.
    std::fs::remove_file(staging.0.join(PROPAGATION_MARKER)).or_else(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    })?;
    rename_staging(&staging.0, &final_path, dest_name)?;
    Ok((dest_name.to_string(), location))
}

/// Marker AoE writes inside every propagated copy, naming the root and skill it was deployed as and
/// the digest of the package at deploy time.
pub const PROPAGATION_MARKER: &str = ".aoe-managed.json";

const MARKER_VERSION: u32 = 1;

/// Domain-separation header for [`package_digest`]. Bump when the hashed fields
/// change so an old digest cannot silently compare equal under new rules.
const PACKAGE_DIGEST_PREFIX: &[u8] = b"aoe-skill-package-v1\0";

#[derive(Debug, Serialize, Deserialize)]
struct PropagationMarker {
    version: u32,
    root: String,
    directory: String,
    digest: String,
}

/// What a sync did, or refused to do, to one skill under one root. A sync never
/// aborts on the first conflict, so a caller gets one of these per skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub root: String,
    /// The physical root directory this outcome is about.
    #[serde(default)]
    pub location: String,
    /// Empty when the outcome is about the whole root.
    pub directory: String,
    pub status: SyncStatus,
    /// A conflict that naming this skill in [`SyncOptions::replace`] settles.
    #[serde(default)]
    pub replaceable: bool,
    /// Why, for the statuses that need a reason. `None` otherwise.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncStatus {
    Created,
    Updated,
    Unchanged,
    Removed,
    /// The destination exists and is not ours to touch. Never an error: the
    /// user's file is intact, which is the point.
    Conflict,
    Error,
}

/// How a destination directory relates to AoE.
#[derive(Debug, PartialEq, Eq)]
enum Ownership {
    Absent,
    /// Ours, and byte-identical to what AoE deployed. Safe to replace or remove.
    Clean {
        digest: String,
    },
    /// Ours by marker, but the package changed since AoE wrote it. The user
    /// edited a propagated copy; preserve it.
    Drifted,
    /// Not ours: no marker, an unreadable or unsupported one, or one bound to a
    /// different root or directory. Never touch it.
    Foreign,
}

/// Deterministic `sha256:<hex>` over a skill package, excluding the propagation marker so a
/// deployed copy hashes equal to the source it came from.
fn package_digest(dir: &AnchoredDir) -> Result<String, SkillError> {
    #[cfg(test)]
    tests::on_digest(dir.path());
    let mut entries = Vec::new();
    collect_digest_entries(dir, Path::new(""), 0, &mut entries)?;
    entries.sort();

    let mut hasher = Sha256::new();
    hasher.update(PACKAGE_DIGEST_PREFIX);
    let mut budget = CopyBudget::default();
    for (rel, path) in &entries {
        let remaining = COPY_LIMITS.total_bytes.saturating_sub(budget.bytes);
        let allowed = remaining.min(COPY_LIMITS.file_bytes);
        hasher.update(b"file\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");

        let file = dir
            .open_regular(path, usize::MAX)
            .map_err(SkillError::Io)?
            .ok_or_else(|| SkillError::InvalidInput(format!("{rel} changed while it was read")))?;
        let mut reader = Progressing(file.take(allowed + 1));
        let mut buf = [0u8; 64 * 1024];
        let mut len: u64 = 0;
        loop {
            let read = reader.read(&mut buf)?;
            if read == 0 {
                break;
            }
            len += read as u64;
            if len > allowed {
                return Err(SkillError::InvalidInput(
                    "skill package exceeds a file or total byte limit".to_string(),
                ));
            }
            hasher.update(&buf[..read]);
        }
        hasher.update(len.to_le_bytes());
        budget.bytes += len;
    }

    let digest = hasher.finalize();
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write;
        _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Gather `(forward-slash relative path, relative path)` for every file under `dir`, skipping the
/// marker at the package root.
fn collect_digest_entries(
    dir: &AnchoredDir,
    below: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), SkillError> {
    if depth > COPY_LIMITS.depth {
        return Err(SkillError::InvalidInput(
            "skill package exceeds the maximum directory depth".to_string(),
        ));
    }
    for (name, kind) in entries_in(dir)? {
        if depth == 0 && name == PROPAGATION_MARKER {
            continue;
        }
        let rel = below.join(&name);
        match kind {
            EntryKind::Symlink => {
                return Err(SkillError::InvalidInput(format!(
                    "skill package contains a symlink ({})",
                    dir.path().join(&name).display()
                )))
            }
            EntryKind::Dir => {
                let child = dir.child(Path::new(&name)).map_err(SkillError::Io)?;
                collect_digest_entries(&child, &rel, depth + 1, out)?;
            }
            EntryKind::File => {
                let key = rel
                    .to_str()
                    .ok_or_else(|| {
                        SkillError::InvalidInput(format!(
                            "skill package has a non-UTF-8 path ({})",
                            dir.path().join(&name).display()
                        ))
                    })?
                    .replace('\\', "/");
                out.push((key, rel));
                if out.len() > COPY_LIMITS.files {
                    return Err(too_many_files());
                }
            }
            EntryKind::Special => {
                return Err(SkillError::InvalidInput(format!(
                    "skill package contains a special file ({})",
                    dir.path().join(&name).display()
                )))
            }
        }
    }
    Ok(())
}

fn too_many_files() -> SkillError {
    SkillError::InvalidInput("skill package exceeds the maximum file count".to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
    Symlink,
    Special,
}

/// What `name` in `dir` is, without following it. `None` when nothing is there.
fn entry_kind(dir: &AnchoredDir, name: &Path) -> Result<Option<EntryKind>, SkillError> {
    let stat = dir.entry_stat(name).map_err(SkillError::Io)?;
    Ok(stat.map(|stat| match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => EntryKind::Dir,
        libc::S_IFREG => EntryKind::File,
        libc::S_IFLNK => EntryKind::Symlink,
        _ => EntryKind::Special,
    }))
}

/// The entries of one folder of a package, refused before an oversized one is read in full.
fn entries_in(dir: &AnchoredDir) -> Result<Vec<(std::ffi::OsString, EntryKind)>, SkillError> {
    // A deployed copy also holds the marker.
    let limit = COPY_LIMITS.files + 1;
    let names = dir
        .read_dir_complete(Path::new(""), limit + 1)
        .map_err(SkillError::Io)?;
    if names.len() > limit {
        return Err(too_many_files());
    }
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        Work::proceed()?;
        if let Some(kind) = entry_kind(dir, Path::new(&name))? {
            entries.push((name, kind));
        }
    }
    Ok(entries)
}

/// Read `copy`'s marker and confirm it binds to one of `markers` and this directory.
fn marker_at(
    copy: &AnchoredDir,
    markers: &[Cow<'static, str>],
    directory: &str,
) -> Option<PropagationMarker> {
    let limit = usize::try_from(MAX_SKILL_MD_BYTES).ok()?;
    let raw = copy
        .read_regular(Path::new(PROPAGATION_MARKER), limit)
        .ok()??;
    let marker: PropagationMarker = serde_json::from_slice(&raw).ok()?;
    if marker.version != MARKER_VERSION
        || !markers.contains(&Cow::from(marker.root.clone()))
        || marker.directory != directory
    {
        return None;
    }
    Some(marker)
}

/// Classify `entry` of `target` as the copy of `directory` under one of `markers`.
fn ownership(
    target: &AnchoredDir,
    entry: &Path,
    markers: &[Cow<'static, str>],
    directory: &str,
) -> Ownership {
    match entry_kind(target, entry) {
        Ok(Some(EntryKind::Dir)) => {}
        Ok(None) => return Ownership::Absent,
        Ok(Some(_)) | Err(_) => return Ownership::Foreign,
    }
    let Ok(copy) = target.child(entry) else {
        return Ownership::Foreign;
    };
    let Some(marker) = marker_at(&copy, markers, directory) else {
        return Ownership::Foreign;
    };
    match package_digest(&copy) {
        Ok(digest) if digest == marker.digest => Ownership::Clean { digest },
        // Unreadable or over-limit reads as drift: refuse to destroy what we
        // cannot verify.
        Ok(_) | Err(_) => Ownership::Drifted,
    }
}

/// Reconcile every AoE-managed skill into `target_dir`. Copies under any of `markers` are
/// AoE's own; new ones get the first.
pub fn sync_skills_into(
    target_dir: &Path,
    app_dir: &Path,
    markers: &[Cow<'static, str>],
    options: &SyncOptions,
) -> Vec<SyncOutcome> {
    sync_into(target_dir, app_dir, markers, options, &[], || {
        open_sync_target(target_dir, options.existing_only, true)
    })
}

fn open_sync_target(
    target_dir: &Path,
    existing_only: bool,
    create_parents: bool,
) -> Result<AnchoredDir> {
    if existing_only {
        return open_located(target_dir);
    }
    if create_parents {
        Work::change(|| std::fs::create_dir_all(target_dir)).context("given up")??;
        return open_located(target_dir);
    }

    match open_located(target_dir) {
        Err(error) if is_missing(&error) => {}
        opened => return opened,
    }
    // Open the existing parent before making any change. Only the skills leaf may be
    // created, and a renamed or removed parent must not be recreated by this sync.
    let leaf = target_dir
        .file_name()
        .context("skills folder has no name")?;
    let parent = target_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = open_located(parent)?;
    Work::change(|| parent.create_child(Path::new(leaf))).context("given up")?
}

/// [`sync_skills_into`] for a sandboxed session's store in `config_dir`, the agent's config folder.
/// Symlinks are followed down to `config_dir` and refused below it.
pub fn sync_skills_into_sandboxed(
    config_dir: &Path,
    target_dir: &Path,
    app_dir: &Path,
    root_id: &str,
) -> Vec<SyncOutcome> {
    sync_into(
        target_dir,
        app_dir,
        &[root_id.to_string().into()],
        &SyncOptions::default(),
        &[],
        || {
            let (base, below) = config_folder(config_dir, target_dir)?;
            base.create_child(below)
        },
    )
}

/// Opens `config_dir`, following its symlinks. Also returns the path from there to `target`.
fn config_folder<'a>(config_dir: &Path, target: &'a Path) -> Result<(AnchoredDir, &'a Path)> {
    let below = target.strip_prefix(config_dir)?;
    Ok((
        AnchoredDir::open(&std::fs::canonicalize(config_dir)?)?,
        below,
    ))
}

/// What [`sync_skills_into_sandboxed`] leaves out of `target` because of a symlink, for the user.
pub fn sandboxed_sync_skips(config_dir: &Path, target: &Path, app_dir: &Path) -> Option<String> {
    use nix::errno::Errno;
    let mut managed = list_managed(&app_dir.join("skills"));
    if managed.is_empty() {
        return None;
    }
    let path = target.display();
    let opened = config_folder(config_dir, target).and_then(|(base, below)| base.child(below));
    match opened {
        Ok(dir) => {
            managed.retain(|name| matches!(dir.read_link(Path::new(name)), Ok(Some(_))));
            (!managed.is_empty()).then(|| {
                format!(
                    "AoE did not copy these skills to {path}, because a symlink with the same \
                     name is there: {}. To get AoE's copy, remove the symlink and restart the \
                     session.",
                    managed.join(", ")
                )
            })
        }
        Err(error) if is_missing(&error) => None,
        Err(error) => match error.downcast_ref::<Errno>() {
            Some(Errno::ENOENT) => None,
            Some(Errno::ELOOP | Errno::ENOTDIR) => Some(format!(
                "AoE did not copy your skills to {path}, because that folder, or one \
                 between it and {}, is a symlink or a file. To get them, replace it with a real \
                 folder and restart the session.",
                config_dir.display()
            )),
            _ => Some(format!(
                "AoE did not copy your skills to {path}, because it could not open that folder. \
                 The log has the reason."
            )),
        },
    }
}

/// Admits one sync at a time to the physical folder `location`, in any AoE process. The holder can
/// be work that was given up. `None` when it does not end in time.
fn lock_folder(app_dir: &Path, location: &Path) -> Result<Option<StorageFlock>> {
    let digest = Sha256::digest(location.as_os_str().as_encoded_bytes());
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let started = Instant::now();
    loop {
        let lock = try_acquire_storage_flock(app_dir, &format!(".skills-sync-{id}.lock"))?;
        if lock.is_some() || started.elapsed() >= ANSWER_WAIT {
            return Ok(lock);
        }
        Work::progressed();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Every write goes through the descriptor `open` returns, so a folder swapped for a symlink
/// meanwhile cannot redirect one.
fn sync_into(
    target_dir: &Path,
    app_dir: &Path,
    markers: &[Cow<'static, str>],
    options: &SyncOptions,
    compatibility_selectors: &[PathBuf],
    open: impl FnOnce() -> Result<AnchoredDir>,
) -> Vec<SyncOutcome> {
    let managed_root = app_dir.join("skills");
    let scoped = !options.only.is_empty();
    let mut out = Vec::new();
    let managed = list_managed(&managed_root);
    if (managed.is_empty() || options.existing_only) && !target_dir.exists() {
        return out;
    }
    let in_scope = |skill: &&String| !scoped || options.only.contains(*skill);
    let opened = open().and_then(|target| {
        Work::at_target(target.path());
        Ok((lock_folder(app_dir, target.path())?, target))
    });
    let (_lock, target) = match opened {
        Ok((Some(lock), target)) => (lock, target),
        refused => {
            let dir = target_dir.display();
            let message = if let Err(error) = refused {
                warn!(target: "session.skills", %dir, error = %format_args!("{error:#}"), "could not open a skills folder");
                format!(
                    "AoE could not open the skills folder {dir}, so nothing was changed there. \
                     Check that it is a folder you can write to, then try again."
                )
            } else {
                format!(
                    "AoE is still copying skills to {dir} for an earlier request, so nothing was \
                     changed there. Try again in a moment."
                )
            };
            let failed = |skill: &String| SyncOutcome {
                root: markers[0].to_string(),
                location: physical_location(target_dir),
                directory: skill.clone(),
                status: SyncStatus::Error,
                replaceable: false,
                message: Some(message.clone()),
            };
            if managed.is_empty() && !scoped {
                // Copies whose source is gone can still be there.
                return vec![failed(&String::new())];
            }
            return managed.iter().filter(in_scope).map(failed).collect();
        }
    };
    if Work::given_up() {
        return out;
    }
    // The sync that held the lock can have copied a skill created since.
    let managed = list_managed(&managed_root);
    if !options.existing_only {
        recover_abandoned(&target, markers, ABANDONED_AFTER);
    }
    for skill in managed.iter().filter(in_scope) {
        if Work::given_up() {
            return out;
        }
        out.extend(sync_one(&managed_root, &target, markers, skill, options));
    }
    // A scoped sync must not withdraw another skill's copies: the user asked
    // about one skill, so the rest of the root is none of its business.
    if !scoped {
        out.extend(remove_orphans(
            &target,
            markers,
            &managed,
            &managed_root,
            options.confirm_source_deletion,
            compatibility_selectors,
        ));
    }
    out.sort_by(|a, b| a.directory.cmp(&b.directory));
    out
}

/// What a sync is allowed to do beyond the default of "add what is missing and keep what AoE
/// already owns current".
#[derive(Debug, Default, Clone)]
pub struct SyncOptions {
    /// Refresh only existing AoE copies. Never create a folder or a missing skill, restore an
    /// abandoned backup, or take over a foreign or edited entry, even when named in `replace`.
    pub existing_only: bool,
    /// A parsed inventory is not proof of deletion. Preserve copies unless their source
    /// directory is confirmed absent under an opened managed store.
    pub confirm_source_deletion: bool,
    /// Skills the user has explicitly asked AoE to take over, so a destination AoE does not own is
    /// overwritten instead of reported.
    pub replace: HashSet<String>,
    /// When non-empty, reconcile only these skills and leave every other one alone, including its
    /// orphans.
    pub only: HashSet<String>,
}

impl SyncOptions {
    /// Reconcile one skill and nothing else.
    pub fn only(directory: &str) -> Self {
        Self {
            only: HashSet::from([directory.to_string()]),
            ..Self::default()
        }
    }
}

/// Managed skill directory names that would actually be discovered: a real
/// directory holding a parseable `SKILL.md`.
fn list_managed(managed_root: &Path) -> Vec<String> {
    let mut discovered = Vec::new();
    collect_from_dir(
        managed_root,
        &SkillProvenance::AoeManaged,
        &[],
        &mut discovered,
    );
    discovered.into_iter().map(|s| s.directory).collect()
}

fn sync_one(
    managed_root: &Path,
    target: &AnchoredDir,
    markers: &[Cow<'static, str>],
    directory: &str,
    options: &SyncOptions,
) -> Option<SyncOutcome> {
    let owned = ownership(target, Path::new(directory), markers, directory);
    if options.existing_only && matches!(owned, Ownership::Absent | Ownership::Foreign) {
        return None;
    }
    let replace = !options.existing_only && options.replace.contains(directory);
    let outcome = |status, message: Option<String>| {
        Some(SyncOutcome {
            root: markers[0].to_string(),
            location: target.path().to_string_lossy().into_owned(),
            directory: directory.to_string(),
            status,
            replaceable: status == SyncStatus::Conflict,
            message,
        })
    };
    let src = match open_skill(managed_root, directory) {
        Ok(src) => src,
        Err(e) => return outcome(SyncStatus::Error, Some(describe(e))),
    };
    let src_digest = match package_digest(&src) {
        Ok(d) => d,
        Err(e) => return outcome(SyncStatus::Error, Some(describe(e))),
    };
    let installed = |status, message: Option<&str>| match install(
        &src,
        target,
        markers,
        directory,
        &src_digest,
        replace,
        !options.existing_only,
    ) {
        Ok(()) => outcome(status, message.map(str::to_string)),
        Err(SkillError::Collision(m)) => outcome(SyncStatus::Conflict, Some(m)),
        Err(e) => outcome(SyncStatus::Error, Some(describe(e))),
    };
    // The user asked for this one by name, so take it over.
    if replace && matches!(owned, Ownership::Foreign | Ownership::Drifted) {
        return installed(SyncStatus::Updated, Some("replaced on request"));
    }
    match owned {
        Ownership::Foreign => outcome(
            SyncStatus::Conflict,
            Some("a skill AoE does not manage already exists here".to_string()),
        ),
        Ownership::Drifted => outcome(
            SyncStatus::Conflict,
            Some("the propagated copy was edited in place; preserving it".to_string()),
        ),
        Ownership::Clean { digest } if digest == src_digest => outcome(SyncStatus::Unchanged, None),
        Ownership::Clean { .. } => installed(SyncStatus::Updated, None),
        Ownership::Absent => installed(SyncStatus::Created, None),
    }
}

/// Stage a copy of `src` beside `dest`, stamp the marker, then swap it in. Without `replace`, an
/// entry that is not AoE's own unedited copy is kept or put back.
fn install(
    src: &AnchoredDir,
    target: &AnchoredDir,
    markers: &[Cow<'static, str>],
    directory: &str,
    digest: &str,
    replace: bool,
    create: bool,
) -> Result<(), SkillError> {
    let given_up = || SkillError::Unanswered("given up".to_string());
    if Work::given_up() {
        return Err(given_up());
    }
    validate_skill_md_at(src, directory)?;
    let (staging, dest) = (staging_name(), Path::new(directory));
    let build = (|| -> Result<()> {
        Work::proceed()?;
        let staged = target.create_child(&staging)?;
        copy_tree_no_symlinks(src, &staged)?;
        let marker = PropagationMarker {
            version: MARKER_VERSION,
            root: markers[0].to_string(),
            directory: directory.to_string(),
            digest: digest.to_string(),
        };
        let mode = std::fs::Permissions::from_mode(0o644);
        let encoded = serde_json::to_string_pretty(&marker)?;
        write_new(
            &staged,
            Path::new(PROPAGATION_MARKER),
            &mut encoded.as_bytes(),
            mode,
        )?;
        Ok(())
    })();
    if let Err(e) = build {
        _ = remove_dir(target, &staging);
        return Err(SkillError::Io(e));
    }
    let changed = || {
        SkillError::Collision("the skill here changed during the sync; preserving it".to_string())
    };
    let clean = |entry: &Path| {
        matches!(
            ownership(target, entry, markers, directory),
            Ownership::Clean { .. }
        )
    };
    let backup = target
        .entry_stat(dest)
        .map_err(SkillError::Io)?
        .map(|_| PathBuf::from(format!("{BACKUP_PREFIX}{}.{directory}", Uuid::new_v4())));
    if (backup.is_none() && !create) || (backup.is_some() && !replace && !clean(dest)) {
        _ = remove_dir(target, &staging);
        return Err(changed());
    }
    // One change, so that giving up cannot refuse the restore once the copy is swapped in.
    let swapped = Work::change(|| -> std::io::Result<bool> {
        if let Some(backup) = &backup {
            rename_in(target, dest, backup)?;
        }
        rename_in(target, &staging, dest).inspect_err(|_| {
            if let Some(backup) = &backup {
                restore(target, backup, dest);
            }
        })?;
        // The check above can have missed an edit made just before the swap. A check cut off by
        // giving up reads as one, so the old directory comes back.
        match &backup {
            Some(backup) if !replace && !clean(backup) => {
                if rename_in(target, dest, &staging).is_ok() {
                    restore(target, backup, dest);
                }
                Ok(false)
            }
            _ => Ok(true),
        }
    });
    match swapped {
        None => Err(given_up()),
        Some(Err(error)) => {
            _ = remove_dir(target, &staging);
            Err(error.into())
        }
        Some(Ok(false)) => {
            _ = remove_dir(target, &staging);
            Err(changed())
        }
        Some(Ok(true)) => {
            if let Some(backup) = &backup {
                _ = discard(target, backup);
            }
            Ok(())
        }
    }
}

/// Put the user's directory back.
fn restore(target: &AnchoredDir, backup: &Path, dest: &Path) {
    if let Err(error) = rename_in(target, backup, dest) {
        tracing::error!(target: "session.skills", dest = %dest.display(), backup = %backup.display(), %error,
            "failed to restore user skill dir from backup"
        );
    }
}

fn staging_name() -> PathBuf {
    PathBuf::from(format!("{STAGING_PREFIX}{}", Uuid::new_v4()))
}

/// Deletes `entry`. It is gone at once, and what a given-up delete leaves is swept as staging.
fn discard(target: &AnchoredDir, entry: &Path) -> Option<std::io::Result<()>> {
    let staging = staging_name();
    let moved = Work::change(|| rename_in(target, entry, &staging))?;
    if moved.is_ok() {
        _ = remove_dir(target, &staging);
    }
    Some(moved)
}

fn remove_dir(target: &AnchoredDir, dir: impl AsRef<Path>) -> Result<()> {
    target.remove_staged_dir_with(dir.as_ref(), &|| Ok(Work::proceed()?))
}

fn rename_in(dir: &AnchoredDir, from: &Path, to: &Path) -> std::io::Result<()> {
    Ok(nix::fcntl::renameat(
        dir.descriptor(),
        from,
        dir.descriptor(),
        to,
    )?)
}

/// Drop copies AoE deployed whose managed source is gone. A drifted copy is kept
/// and reported: the user edited it, so deleting it would destroy their work.
fn remove_orphans(
    target: &AnchoredDir,
    markers: &[Cow<'static, str>],
    managed: &[String],
    source: &Path,
    confirm_source_deletion: bool,
    compatibility_selectors: &[PathBuf],
) -> Vec<SyncOutcome> {
    let source = (confirm_source_deletion || !compatibility_selectors.is_empty())
        .then(|| open_store(source, ""));
    let source_absent = |entry: &Path| {
        source.as_ref().is_none_or(
            |source| matches!(source, Ok(store) if matches!(entry_kind(store, entry), Ok(None))),
        )
    };
    // Without source absence, every compatibility selector must be known not to reach
    // the opened directory. Compare against its handle, not a possibly moved path.
    let non_compatibility_target = || {
        if confirm_source_deletion {
            return false;
        }
        if compatibility_selectors.is_empty() {
            return true;
        }
        let Ok(identity) = target.identity() else {
            return false;
        };
        compatibility_selectors.iter().all(|selector| {
            Work::proceed().is_ok()
                && match nix::sys::stat::stat(selector.as_path()) {
                    Ok(found) => (found.st_dev, found.st_ino) != identity,
                    Err(error) => matches!(
                        error,
                        nix::errno::Errno::ENOENT | nix::errno::Errno::ENOTDIR
                    ),
                }
        })
    };
    let mut out = Vec::new();
    let Ok(entries) = target.read_dir(Path::new(""), usize::MAX) else {
        return out;
    };
    for entry in entries {
        Work::progressed();
        let name = entry.to_string_lossy().to_string();
        let entry = Path::new(&entry);
        if name.starts_with('.') || managed.contains(&name) {
            continue;
        }
        let absent = source_absent(entry);
        if !absent && confirm_source_deletion {
            continue;
        }
        let owned = ownership(target, entry, markers, &name);
        if !absent
            && !matches!(owned, Ownership::Foreign | Ownership::Absent)
            && !non_compatibility_target()
        {
            continue;
        }
        let outcome = |status, message: Option<String>| SyncOutcome {
            root: markers[0].to_string(),
            location: target.path().to_string_lossy().into_owned(),
            directory: name.clone(),
            status,
            // AoE has no source left to copy.
            replaceable: false,
            message,
        };
        match owned {
            Ownership::Clean { .. } => {
                let backup = PathBuf::from(format!("{BACKUP_PREFIX}{}.{name}", Uuid::new_v4()));
                let removed = Work::change(|| -> std::io::Result<bool> {
                    rename_in(target, entry, &backup)?;
                    if matches!(
                        ownership(target, &backup, markers, &name),
                        Ownership::Clean { .. }
                    ) && (source_absent(entry) || non_compatibility_target())
                    {
                        Ok(true)
                    } else {
                        restore(target, &backup, entry);
                        Ok(false)
                    }
                });
                match removed {
                    None => break,
                    Some(Ok(true)) => {
                        _ = remove_dir(target, &backup);
                        out.push(outcome(SyncStatus::Removed, None));
                    }
                    Some(Ok(false)) => out.push(outcome(
                        SyncStatus::Conflict,
                        Some("the copy changed during removal; preserving it".to_string()),
                    )),
                    Some(Err(e)) => out.push(outcome(SyncStatus::Error, Some(e.to_string()))),
                }
            }
            Ownership::Drifted => out.push(outcome(
                SyncStatus::Conflict,
                Some(
                    "its managed source is gone but the copy was edited; preserving it".to_string(),
                ),
            )),
            // Not ours, so not an orphan. Silent: every hand-written skill in
            // the root would otherwise be reported on every sync.
            Ownership::Foreign | Ownership::Absent => {}
        }
    }
    out
}

fn describe(error: SkillError) -> String {
    match error {
        SkillError::InvalidInput(m)
        | SkillError::NotFound(m)
        | SkillError::Collision(m)
        | SkillError::Moved(m)
        | SkillError::Unanswered(m) => m,
        SkillError::Io(e) => format!("{e:#}"),
    }
}

/// Log what a background reconcile did.
pub fn log_sync_outcomes(context: &str, outcomes: &[SyncOutcome]) {
    for outcome in outcomes {
        match outcome.status {
            SyncStatus::Conflict | SyncStatus::Error => {
                warn!(
                    target: "session.skills",
                    context,
                    root = %outcome.root,
                    directory = %outcome.directory,
                    status = ?outcome.status,
                    message = outcome.message.as_deref().unwrap_or(""),
                    "skill not propagated"
                );
            }
            SyncStatus::Unchanged => {}
            _ => {
                tracing::debug!(
                    target: "session.skills",
                    context,
                    root = %outcome.root,
                    directory = %outcome.directory,
                    status = ?outcome.status,
                    "propagated skill"
                );
            }
        }
    }
}

/// Reconcile the managed store into the roots `ids` names, or every root when it is empty.
/// `reviewed` maps a root id to its location when the user looked at it: nothing is written when
/// one of them is elsewhere now.
pub fn sync_roots(
    roots: &[SkillRoot],
    app_dir: &Path,
    ids: &[String],
    reviewed: &HashMap<String, String>,
    options: &SyncOptions,
) -> Result<Vec<SyncOutcome>, SkillError> {
    let mut opened = HashMap::new();
    for (id, location) in reviewed {
        let reviewed = location.clone();
        let store =
            reviewed_root(roots, id, location)?.read(move |root| open_reviewed(root, &reviewed))?;
        opened.insert(id.as_str(), store);
    }
    if let Some(id) = ids.iter().find(|id| skill_root(roots, id).is_none()) {
        return Err(unsupported_root(id));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        if !ids.is_empty() && !ids.iter().any(|id| *id == root.id) {
            continue;
        }
        if !seen.insert(root.dir.clone()) {
            continue;
        }
        let store = opened.remove(root.id.as_ref());
        out.extend(sync_into_root(root, app_dir, options, store, true));
    }
    Ok(out)
}

/// One outcome for the whole root, so it names no skill.
fn unanswered_outcome(root: &SkillRoot, error: SkillError) -> SyncOutcome {
    SyncOutcome {
        root: root.id.to_string(),
        location: root.location.clone(),
        directory: String::new(),
        status: SyncStatus::Error,
        replaceable: false,
        message: Some(describe(error)),
    }
}

/// `store` is the root's folder when it is open already; the creation policy does not apply to it.
fn sync_into_root(
    root: &SkillRoot,
    app_dir: &Path,
    options: &SyncOptions,
    store: Option<AnchoredDir>,
    create_parents: bool,
) -> Vec<SyncOutcome> {
    if let Err(error) = root.answered() {
        return vec![unanswered_outcome(root, error)];
    }
    let (target, app_dir, mut options) = (root.clone(), app_dir.to_path_buf(), options.clone());
    options.confirm_source_deletion |= root.confirm_source_deletion;
    let synced = while_root_answering(root, move || {
        sync_into(
            &target.selector,
            &app_dir,
            &target.markers,
            &options,
            &target.compatibility_selectors,
            || match store {
                Some(store) => Ok(store),
                None => open_sync_target(&target.selector, options.existing_only, create_parents),
            },
        )
    });
    match synced {
        Ok(outcomes) => as_root(root, outcomes),
        Err(GivenUp { changing }) => {
            let still = if changing {
                " One change had already started and can still finish."
            } else {
                ""
            };
            let error = SkillError::Unanswered(format!(
                "The {} skills folder {} stopped answering while AoE copied skills there, so \
                 some may be missing.{still} Check that the drive it is on is connected, then \
                 share the skills again.",
                root.label,
                root.dir.display()
            ));
            vec![unanswered_outcome(root, error)]
        }
    }
}

/// Outcomes name `root`, whichever marker its copies carry.
fn as_root(root: &SkillRoot, mut outcomes: Vec<SyncOutcome>) -> Vec<SyncOutcome> {
    for outcome in &mut outcomes {
        outcome.root = root.id.to_string();
    }
    outcomes
}

/// Reconcile the managed store into every host root, so a skill authored once
/// is present for every agent AoE knows a skills location for.
pub fn sync_all_roots(
    roots: &[SkillRoot],
    app_dir: &Path,
    options: &SyncOptions,
) -> Vec<SyncOutcome> {
    let mut seen = HashSet::new();
    roots
        .iter()
        .filter(|root| seen.insert(root.dir.clone()))
        .flat_map(|root| sync_into_root(root, app_dir, options, None, true))
        .collect()
}

/// Reconcile an agent's primary and declared supplemental roots once per physical directory.
pub fn sync_for_agent(
    roots: &[SkillRoot],
    app_dir: &Path,
    agent: &str,
) -> Option<Vec<SyncOutcome>> {
    sync_for_agent_with_parent_policy(roots, app_dir, agent, true)
}

/// A pending recorded-store launch may create a skills child, but never its parent or ancestors.
pub(crate) fn sync_for_agent_with_parent_policy(
    roots: &[SkillRoot],
    app_dir: &Path,
    agent: &str,
    create_parents: bool,
) -> Option<Vec<SyncOutcome>> {
    let primary = primary_root_for_agent(roots, agent);
    let mut seen = HashSet::new();
    let mut out = None;
    for root in roots {
        if !primary.is_some_and(|primary| std::ptr::eq(primary, root))
            && !root.refresh_agents.contains(&agent)
        {
            continue;
        }
        if !seen.insert(root.dir.clone()) {
            continue;
        }
        let options = SyncOptions {
            existing_only: root.refresh_agents.contains(&agent),
            ..SyncOptions::default()
        };
        out.get_or_insert_with(Vec::new).extend(sync_into_root(
            root,
            app_dir,
            &options,
            None,
            create_parents,
        ));
    }
    out
}

fn known_root<'a>(roots: &'a [SkillRoot], id: &str) -> Result<&'a SkillRoot, SkillError> {
    skill_root(roots, id).ok_or_else(|| unsupported_root(id))
}

fn unsupported_root(root: &str) -> SkillError {
    SkillError::InvalidInput(format!("unsupported skills root {root:?}"))
}

/// Read a file as UTF-8, refusing more than `max` bytes.
pub fn read_file_capped(path: &Path, max: u64) -> Result<String> {
    read_capped(std::fs::File::open(path)?, max)
}

fn read_capped(file: std::fs::File, max: u64) -> Result<String> {
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        bail!("file exceeds the {max}-byte limit");
    }
    String::from_utf8(buf).context("file is not valid UTF-8")
}

/// Open the store at `root`, refusing one that is itself a symlink.
fn open_store(root: &Path, directory: &str) -> Result<AnchoredDir, SkillError> {
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(SkillError::InvalidInput(
                "skills store root is not a real directory".to_string(),
            ))
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SkillError::NotFound(directory.to_string()))
        }
        Err(e) => return Err(e.into()),
    }
    open_located(root).map_err(SkillError::Io)
}

/// Open the skill `directory` of `store`, which must be a real directory.
fn skill_in(store: &AnchoredDir, directory: &str) -> Result<AnchoredDir, SkillError> {
    match entry_kind(store, Path::new(directory))? {
        None => Err(SkillError::NotFound(directory.to_string())),
        Some(EntryKind::Dir) => store.child(Path::new(directory)).map_err(SkillError::Io),
        Some(_) => Err(SkillError::InvalidInput(format!(
            "skill {directory:?} is not a real directory"
        ))),
    }
}

fn open_skill(root: &Path, directory: &str) -> Result<AnchoredDir, SkillError> {
    skill_in(&open_store(root, directory)?, directory)
}

/// Read `dir/SKILL.md`, a regular (non-symlink) file within the byte cap.
fn read_skill_md(dir: &AnchoredDir, directory: &str) -> Result<String, SkillError> {
    let file = dir
        .open_regular(Path::new("SKILL.md"), usize::MAX)
        .map_err(SkillError::Io)?
        .ok_or_else(|| SkillError::NotFound(directory.to_string()))?;
    read_capped(file, MAX_SKILL_MD_BYTES).map_err(|e| SkillError::InvalidInput(e.to_string()))
}

/// Confirm `dir/SKILL.md` reads and parses, before an adopt/propagate finalizes.
fn validate_skill_md_at(dir: &AnchoredDir, directory: &str) -> Result<(), SkillError> {
    parse_skill_md(&read_skill_md(dir, directory)?)
        .map_err(|e| SkillError::InvalidInput(e.to_string()))?;
    Ok(())
}

fn not_managed(directory: &str) -> SkillError {
    SkillError::NotFound(format!(
        "AoE does not manage a skill named {directory:?}. If another agent has it, adopt it into \
         AoE first."
    ))
}

/// A fresh, uniquely named staging dir under `parent`, created empty.
fn new_staging_dir(parent: &Path) -> Result<PathBuf, SkillError> {
    let path = parent.join(format!("{STAGING_PREFIX}{}", Uuid::new_v4()));
    std::fs::create_dir(&path)?;
    Ok(path)
}

/// A staging dir that goes away unless it was renamed into place.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Staging holds a copy of the source, so it is always reproducible and safe to delete.
const STAGING_PREFIX: &str = ".tmp-stage-";
const BACKUP_PREFIX: &str = ".tmp-backup-";

/// How old a leftover has to be before it is treated as abandoned rather than
/// as another process's work in progress. A live swap lasts milliseconds.
const ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Clean up after a process that died mid-swap.
fn recover_abandoned(
    target: &AnchoredDir,
    markers: &[Cow<'static, str>],
    abandoned_after: std::time::Duration,
) {
    let Ok(entries) = target.read_dir(Path::new(""), usize::MAX) else {
        return;
    };
    for entry in entries {
        if Work::given_up() {
            return;
        }
        Work::progressed();
        let name = entry.to_string_lossy().to_string();
        let is_stage = name.starts_with(STAGING_PREFIX);
        let is_backup = name.starts_with(BACKUP_PREFIX);
        if !is_stage && !is_backup {
            continue;
        }
        let modified = target.entry_stat(Path::new(&entry)).ok().flatten();
        let recent = modified
            .and_then(|stat| u64::try_from(stat.st_mtime).ok())
            .map(|secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age < abandoned_after);
        if recent {
            continue;
        }
        if is_stage {
            _ = remove_dir(target, Path::new(&name));
            continue;
        }
        // `.tmp-backup-<uuid>.<directory>`: recover the name it was moved from.
        let Some(directory) = name
            .strip_prefix(BACKUP_PREFIX)
            .and_then(|rest| rest.split_once('.'))
            .map(|(_uuid, directory)| directory)
        else {
            continue;
        };
        if matches!(target.entry_stat(Path::new(directory)), Ok(Some(_))) {
            // The swap landed and only the cleanup was lost, unless the user had edited the copy.
            match ownership(target, Path::new(&name), markers, directory) {
                Ownership::Clean { .. } => {
                    _ = remove_dir(target, Path::new(&name));
                }
                _ => {
                    warn!(target: "session.skills", backup = %target.path().join(&name).display(), "kept a changed skill that an interrupted sync had moved aside")
                }
            }
        } else if let Some(Ok(())) =
            Work::change(|| rename_in(target, Path::new(&name), Path::new(directory)))
        {
            warn!(
                target: "session.skills",
                directory,
                root = %target.path().display(),
                "restored a skill left behind by an interrupted sync"
            );
        }
    }
}

#[derive(Clone, Copy)]
struct CopyLimits {
    total_bytes: u64,
    file_bytes: u64,
    files: usize,
    depth: usize,
}

const COPY_LIMITS: CopyLimits = CopyLimits {
    total_bytes: MAX_SKILL_PACKAGE_BYTES,
    file_bytes: MAX_SKILL_PACKAGE_FILE_BYTES,
    files: MAX_SKILL_PACKAGE_FILES,
    depth: MAX_SKILL_PACKAGE_DEPTH,
};

#[derive(Default)]
struct CopyBudget {
    bytes: u64,
    files: usize,
}

/// Recursively copy `src` into `dst`, refusing links, special files, and
/// packages large enough to exhaust disk or memory through an adoption request.
fn copy_tree_no_symlinks(src: &AnchoredDir, dst: &AnchoredDir) -> Result<(), anyhow::Error> {
    copy_tree_bounded(src, dst, 0, &mut CopyBudget::default(), COPY_LIMITS)
}

fn copy_tree_bounded(
    src: &AnchoredDir,
    dst: &AnchoredDir,
    depth: usize,
    budget: &mut CopyBudget,
    limits: CopyLimits,
) -> Result<(), anyhow::Error> {
    if depth > limits.depth {
        bail!("skill package exceeds the maximum directory depth");
    }
    for (name, kind) in entries_in(src).map_err(|e| anyhow::anyhow!(describe(e)))? {
        Work::proceed()?;
        let name = Path::new(&name);
        let from = src.path().join(name);
        match kind {
            EntryKind::Symlink => bail!("refusing to copy symlink {}", from.display()),
            EntryKind::Special => bail!("refusing to copy special file {}", from.display()),
            EntryKind::Dir => copy_tree_bounded(
                &src.child(name)?,
                &dst.create_child(name)?,
                depth + 1,
                budget,
                limits,
            )?,
            EntryKind::File => {
                budget.files += 1;
                if budget.files > limits.files {
                    bail!("skill package exceeds the maximum file count");
                }
                let remaining = limits.total_bytes.saturating_sub(budget.bytes);
                let allowed = remaining.min(limits.file_bytes);
                let input = src
                    .open_regular(name, usize::MAX)?
                    .with_context(|| format!("{} changed while it was copied", from.display()))?;
                let permissions = input.metadata()?.permissions();
                let copied = write_new(dst, name, &mut input.take(allowed + 1), permissions)?;
                if copied > allowed {
                    bail!("skill package exceeds a file or total byte limit");
                }
                budget.bytes += copied;
            }
        }
    }
    let source = std::fs::File::from(src.descriptor().try_clone_to_owned()?);
    let mode = source.metadata()?.permissions().mode() & 0o755 | 0o700;
    std::fs::File::from(dst.descriptor().try_clone_to_owned()?)
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn write_new(
    dir: &AnchoredDir,
    name: &Path,
    content: &mut impl Read,
    permissions: std::fs::Permissions,
) -> Result<u64> {
    Work::proceed()?;
    let mut file = dir
        .create_new_regular(name)?
        .with_context(|| format!("{} already exists", name.display()))?;
    let written = std::io::copy(&mut Progressing(content), &mut file)?;
    file.set_permissions(permissions)?;
    Ok(written)
}

fn rename_staging(staging: &Path, destination: &Path, collision: &str) -> Result<(), SkillError> {
    match std::fs::rename(staging, destination) {
        Ok(()) => Ok(()),
        Err(_) if std::fs::symlink_metadata(destination).is_ok() => {
            Err(SkillError::Collision(collision.to_string()))
        }
        Err(error) => Err(error.into()),
    }
}

/// Atomically replace `path`'s contents by writing a sibling temp file and
/// renaming over it.
fn write_atomic(path: &Path, content: &str) -> Result<(), SkillError> {
    let parent = path
        .parent()
        .ok_or_else(|| SkillError::Io(anyhow::anyhow!("SKILL.md path has no parent")))?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    std::fs::write(&tmp, content)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            _ = std::fs::remove_file(&tmp);
            Err(e.into())
        }
    }
}

/// Build a scaffolded `SKILL.md` with the frontmatter emitted by `crate::yaml`
/// (so a `description` with YAML-significant characters is quoted correctly).
fn scaffold(directory: &str, description: &str) -> Result<String> {
    let fm = crate::yaml::to_string(&Frontmatter {
        name: directory.to_string(),
        description: description.to_string(),
    })?;
    Ok(format!("---\n{fm}---\n\n# {directory}\n\n{description}\n"))
}

/// A skill directory name is the on-disk identity and is joined onto host paths, so it is confined
/// to a conservative portable grammar: 1..=64 chars of ASCII alphanumerics plus `-` and `_`.
fn validate_dir_name(name: &str) -> Result<(), SkillError> {
    if name.is_empty() || name.len() > 64 {
        return Err(SkillError::InvalidInput(format!(
            "skill name {name:?} must be 1..=64 characters"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(SkillError::InvalidInput(format!(
            "skill name {name:?} may contain only ASCII letters, digits, '-', and '_'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The roots of an unrelocated home, whatever the runner's environment says.
    fn roots_in(home: &Path) -> Vec<SkillRoot> {
        skill_roots(home, |_| None, |_| None)
    }

    fn refresh_compatibility(home: &Path, app: &Path) -> Vec<SyncOutcome> {
        let roots = roots_in(home);
        let root = skill_root(&roots, "opencode-claude").unwrap();
        let options = SyncOptions {
            existing_only: true,
            ..SyncOptions::default()
        };
        sync_into_root(root, app, &options, None, true)
    }

    struct IdentityGate {
        entered: mpsc::Sender<bool>,
        release: mpsc::Receiver<()>,
        ended: mpsc::Sender<()>,
    }

    static IDENTITY_GATES: Mutex<BTreeMap<PathBuf, IdentityGate>> = Mutex::new(BTreeMap::new());

    pub(super) fn probe_identity(dir: &Path) {
        let gate = IDENTITY_GATES.lock().unwrap().remove(dir);
        if let Some(gate) = gate {
            let bounded = WORK.with_borrow(Option::is_some);
            gate.entered.send(bounded).unwrap();
            if bounded {
                stall_for_test();
                _ = gate.release.recv();
            }
            _ = gate.ended.send(());
        }
    }

    #[test]
    fn a_stalled_store_identity_leaves_a_readable_root_available() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let stalled = home.join("work/skills");
        std::fs::create_dir_all(&stalled).unwrap();
        write_skill(
            &home.join(".gemini/skills"),
            "healthy",
            "healthy",
            "readable",
        );
        create_skill(&app, "shared", Some("managed")).unwrap();
        let (entered, observed) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (ended, settled) = mpsc::channel();
        IDENTITY_GATES.lock().unwrap().insert(
            stalled.clone(),
            IdentityGate {
                entered,
                release: blocked,
                ended,
            },
        );
        let roots = skill_roots(
            &home,
            |agent| (agent == "claude").then(|| home.join("work")),
            |_| None,
        );
        assert!(observed
            .try_recv()
            .expect("the identity probe ran in bounded work"));
        assert!(skill_root(&roots, "claude-user").unwrap().unanswered);
        assert!(discover(&mut roots.clone(), &app)
            .iter()
            .any(|skill| skill.directory == "healthy"));
        sync_for_agent(&roots, &app, "gemini").unwrap();
        assert!(home.join(".gemini/skills/shared/SKILL.md").is_file());
        drop(release);
        settled.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while STUCK.lock().unwrap().contains(&stalled) {
            assert!(Instant::now() < deadline, "identity worker settled");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_stalled_alias_read_suppresses_details_and_cached_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let target = home.join(".gemini/skills");
        write_skill(&target, "waiting", "waiting", "blocked child");
        write_skill(
            &home.join(".agents/skills"),
            "healthy",
            "healthy",
            "readable",
        );
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&target, home.join(".claude/skills")).unwrap();
        let mut roots = roots_in(&home);
        let alias = skill_root(&roots, "claude-user").unwrap().clone();
        let physical = skill_root(&roots, "gemini-user").unwrap().clone();
        let (release, blocked) = mpsc::channel::<()>();
        let (entered, observed) = mpsc::channel();
        let (ended, settled) = mpsc::channel();
        let read = alias.read(move |_| {
            entered.send(()).unwrap();
            stall_for_test();
            _ = blocked.recv();
            ended.send(()).unwrap();
            Ok(())
        });
        assert!(matches!(read, Err(SkillError::Unanswered(_))));
        observed
            .try_recv()
            .expect("the child read is still blocked");
        for root in [&alias, &physical] {
            assert!(matches!(
                root.read(|_| Ok(())),
                Err(SkillError::Unanswered(_))
            ));
        }
        let listed = discover(&mut roots, &app);
        assert!(!listed.iter().any(|skill| skill.directory == "waiting"));
        assert!(listed.iter().any(|skill| skill.directory == "healthy"));
        assert!(skill_root(&roots, "claude-user").unwrap().unanswered);
        assert!(skill_root(&roots, "gemini-user").unwrap().unanswered);
        drop(release);
        settled.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while STUCK
            .lock()
            .unwrap()
            .iter()
            .any(|dir| dir == &alias.dir || dir == &alias.selector)
        {
            assert!(Instant::now() < deadline, "aliased worker settled");
            std::thread::yield_now();
        }
    }

    #[test]
    fn launch_does_not_probe_an_unrelated_unresponsive_store() {
        for agent in ["codex", "opencode"] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            create_skill(&app, "shared", Some("old")).unwrap();
            if agent == "opencode" {
                sync_skills_into(
                    &home.join(".claude/skills"),
                    &app,
                    &["claude-user".into()],
                    &SyncOptions::default(),
                );
            }
            delete_skill(&app, "shared").unwrap();
            create_skill(&app, "shared", Some("new")).unwrap();
            let unrelated = home.join("offline/skills");
            let (entered, observed) = mpsc::channel();
            let (release, blocked) = mpsc::channel();
            let (ended, _settled) = mpsc::channel();
            IDENTITY_GATES.lock().unwrap().insert(
                unrelated.clone(),
                IdentityGate {
                    entered,
                    release: blocked,
                    ended,
                },
            );
            let roots = launch_skill_roots(
                &home,
                agent,
                |tool| (tool == "claude").then(|| home.join("offline")),
                |_| None,
            );
            let outcomes = sync_for_agent(&roots, &app, agent).unwrap();
            assert!(outcomes
                .iter()
                .any(|outcome| outcome.status == SyncStatus::Created));
            let primary = primary_root_for_agent(&roots, agent).unwrap();
            assert!(std::fs::read_to_string(primary.dir.join("shared/SKILL.md"))
                .unwrap()
                .contains("new"));
            if agent == "opencode" {
                assert!(
                    std::fs::read_to_string(home.join(".claude/skills/shared/SKILL.md"))
                        .unwrap()
                        .contains("new")
                );
            }
            assert!(matches!(
                observed.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            IDENTITY_GATES.lock().unwrap().remove(&unrelated);
            drop(release);
        }
    }

    #[test]
    fn shared_compatibility_roots_refresh_all_markers_without_seeding() {
        for (dir, marker) in [
            (".gemini/skills", "gemini-user"),
            (".config/opencode/skills", "opencode-user"),
            (".claude/skills", "gemini-user"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            let target = home.join(dir);
            create_skill(&app, "s", Some("old")).unwrap();
            sync_skills_into(&target, &app, &[marker.into()], &SyncOptions::default());
            let alias = home.join(if dir == ".claude/skills" {
                ".gemini/skills"
            } else {
                ".claude/skills"
            });
            std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &alias).unwrap();
            delete_skill(&app, "s").unwrap();
            create_skill(&app, "s", Some("new")).unwrap();
            create_skill(&app, "missing", Some("must not seed")).unwrap();
            let roots = launch_skill_roots(&home, "opencode", |_| None, |_| None);
            let physical = std::fs::canonicalize(&target)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let updated = sync_for_agent(&roots, &app, "opencode").unwrap();
            assert_eq!(
                updated
                    .iter()
                    .filter(|o| o.location == physical && o.directory == "s")
                    .count(),
                1
            );
            assert!(std::fs::read_to_string(target.join("s/SKILL.md"))
                .unwrap()
                .contains("new"));
            assert!(!target.join("missing").exists());
            assert_eq!(
                discover(&mut roots.clone(), &app)
                    .iter()
                    .filter(|s| s.directory == "s")
                    .count(),
                1
            );
            delete_skill(&app, "s").unwrap();
            let removed = sync_for_agent(&roots, &app, "opencode").unwrap();
            assert_eq!(
                removed
                    .iter()
                    .filter(|o| o.location == physical
                        && o.directory == "s"
                        && o.status == SyncStatus::Removed)
                    .count(),
                1
            );
            assert!(!target.join("s").exists());
        }
    }

    #[test]
    fn primary_launch_preserves_an_uncertain_source_in_an_aliased_compatibility_root() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let target = home.join(".agents/skills");
        create_skill(&app, "s", Some("managed")).unwrap();
        sync_skills_into(
            &target,
            &app,
            &["agents-standard".into()],
            &SyncOptions::default(),
        );
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&target, home.join(".claude/skills")).unwrap();
        let source = app.join("skills/s/SKILL.md");
        std::fs::write(&source, "not frontmatter").unwrap();
        let launch = || {
            let roots = launch_skill_roots(&home, "codex", |_| None, |_| None);
            sync_for_agent(&roots, &app, "codex").unwrap();
        };
        launch();
        assert!(target.join("s/SKILL.md").is_file());
        std::fs::remove_file(home.join(".claude/skills")).unwrap();
        launch();
        assert!(
            !target.join("s").exists(),
            "non-compatibility cleanup is unchanged"
        );
    }

    #[test]
    fn aliased_launch_cleanup_preserves_a_source_that_becomes_unreadable_after_planning() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let target = home.join(".agents/skills");
        create_skill(&app, "s", Some("managed")).unwrap();
        sync_skills_into(
            &target,
            &app,
            &["agents-standard".into()],
            &SyncOptions::default(),
        );
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&target, home.join(".claude/skills")).unwrap();
        let deployed = target.join("s/SKILL.md");
        let before = std::fs::read(&deployed).unwrap();
        let roots = launch_skill_roots(&home, "codex", |_| None, |_| None);

        let source = app.join("skills/s/SKILL.md");
        assert_eq!(list_managed(&app.join("skills")), ["s"]);
        std::fs::remove_file(&source).unwrap();
        std::fs::create_dir(&source).unwrap();
        sync_for_agent(&roots, &app, "codex").unwrap();
        assert_eq!(
            std::fs::read(&deployed).expect("keep copy while source exists"),
            before
        );

        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        let outcomes = sync_for_agent(&roots, &app, "codex").unwrap();
        assert_eq!(status_of(&outcomes, "s"), SyncStatus::Removed);
        assert!(!deployed.exists());
    }

    #[test]
    fn compatibility_cleanup_confirms_source_deletion_and_recovers_after_errors() {
        for broken in ["invalid", "missing", "unreadable", "symlink", "store"] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            let target = home.join(".claude/skills");
            create_skill(&app, "s", Some("old")).unwrap();
            sync_skills_into(
                &target,
                &app,
                &["claude-user".into()],
                &SyncOptions::default(),
            );
            let source = app.join("skills/s");
            let file = source.join("SKILL.md");
            let original = std::fs::read_to_string(&file).unwrap();
            match broken {
                "invalid" => std::fs::write(&file, "not frontmatter").unwrap(),
                "missing" => std::fs::remove_file(&file).unwrap(),
                "unreadable" => {
                    std::fs::remove_file(&file).unwrap();
                    std::os::unix::fs::symlink("absent", &file).unwrap();
                }
                "symlink" => {
                    std::fs::rename(&source, app.join("saved")).unwrap();
                    std::os::unix::fs::symlink(app.join("saved"), &source).unwrap();
                }
                _ => std::fs::rename(app.join("skills"), app.join("saved")).unwrap(),
            }
            refresh_compatibility(&home, &app);
            assert_eq!(
                std::fs::read_to_string(target.join("s/SKILL.md")).unwrap(),
                original,
                "{broken}"
            );
            match broken {
                "symlink" => {
                    std::fs::remove_file(&source).unwrap();
                    std::fs::rename(app.join("saved"), &source).unwrap();
                }
                "store" => std::fs::rename(app.join("saved"), app.join("skills")).unwrap(),
                "unreadable" => std::fs::remove_file(&file).unwrap(),
                _ => {}
            }
            std::fs::write(&file, "---\nname: s\ndescription: new\n---\n\nnew\n").unwrap();
            refresh_compatibility(&home, &app);
            assert!(std::fs::read_to_string(target.join("s/SKILL.md"))
                .unwrap()
                .contains("new"));
            delete_skill(&app, "s").unwrap();
            refresh_compatibility(&home, &app);
            assert!(!target.join("s").exists(), "confirmed deletion: {broken}");
        }
    }

    #[test]
    fn moving_claudes_store_keeps_updating_the_copies_left_for_opencode() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let moved = tmp.path().join("moved");
        create_skill(&app, "mine", Some("d")).unwrap();
        sync_all_roots(&roots_in(&home), &app, &SyncOptions::default());

        let roots = skill_roots(
            &home,
            |_| None,
            |var| (var == "CLAUDE_CONFIG_DIR").then(|| moved.display().to_string()),
        );
        let changed = "---\nname: mine\ndescription: d2\n---\n\nnew\n";
        edit_skill(&app, "mine", changed).unwrap();
        let outcomes = sync_all_roots(&roots, &app, &SyncOptions::default());
        let status = |id: &str| outcomes.iter().find(|o| o.root == id).unwrap().status;
        assert_eq!(status("opencode-claude"), SyncStatus::Updated);
        assert_eq!(status("claude-user"), SyncStatus::Created);
        assert_eq!(
            discover(&mut roots.clone(), &app).len(),
            1,
            "copies are not listed"
        );

        let primary = primary_root_for_agent(&roots, "opencode").unwrap();
        assert_eq!(primary.id, "opencode-user");
        let back = sync_all_roots(&roots_in(&home), &app, &SyncOptions::default());
        assert!(back.iter().all(|o| o.status == SyncStatus::Unchanged));
    }

    #[test]
    fn opencode_refresh_updates_and_removes_only_unedited_owned_copies() {
        for deleted in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            let target = home.join(".claude/skills");
            let names = [
                "clean",
                "edited",
                "unreadable",
                "foreign",
                "root",
                "name",
                "missing",
            ];
            for name in names {
                create_skill(&app, name, Some("old")).unwrap();
            }
            sync_skills_into(
                &target,
                &app,
                &["claude-user".into()],
                &SyncOptions::default(),
            );
            std::fs::write(target.join("edited/SKILL.md"), "mine").unwrap();
            std::fs::remove_file(target.join("unreadable/SKILL.md")).unwrap();
            std::os::unix::fs::symlink("absent", target.join("unreadable/SKILL.md")).unwrap();
            std::fs::remove_file(target.join("foreign").join(PROPAGATION_MARKER)).unwrap();
            for name in ["root", "name"] {
                let path = target.join(name).join(PROPAGATION_MARKER);
                let mut marker: PropagationMarker =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                if name == "root" {
                    marker.root = "other".into();
                } else {
                    marker.directory = "other".into();
                }
                std::fs::write(path, serde_json::to_vec(&marker).unwrap()).unwrap();
            }
            std::fs::remove_dir_all(target.join("missing")).unwrap();
            for name in names {
                delete_skill(&app, name).unwrap();
                if !deleted {
                    create_skill(&app, name, Some("new")).unwrap();
                }
            }

            let outcomes = refresh_compatibility(&home, &app);
            let expected = if deleted {
                SyncStatus::Removed
            } else {
                SyncStatus::Updated
            };
            assert_eq!(status_of(&outcomes, "clean"), expected);
            if !deleted {
                assert!(std::fs::read_to_string(target.join("clean/SKILL.md"))
                    .unwrap()
                    .contains("new"));
            } else {
                assert!(!target.join("clean").exists());
            }
            assert_eq!(
                std::fs::read_to_string(target.join("edited/SKILL.md")).unwrap(),
                "mine"
            );
            assert!(target.join("unreadable/SKILL.md").is_symlink());
            for name in ["foreign", "root", "name"] {
                assert!(std::fs::read_to_string(target.join(name).join("SKILL.md"))
                    .unwrap()
                    .contains("old"));
                assert!(!outcomes.iter().any(|o| o.directory == name));
            }
            assert!(!target.join("missing").exists());
        }
    }

    #[test]
    fn opencode_refresh_does_not_seed_a_missing_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        create_skill(&app, "s", Some("managed")).unwrap();
        assert!(refresh_compatibility(&home, &app).is_empty());
        assert!(!home.exists());
    }

    #[test]
    fn opencode_refresh_does_not_recreate_a_copy_removed_during_the_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let target = home.join(".claude/skills");
        create_skill(&app, "s", Some("old")).unwrap();
        sync_skills_into(
            &target,
            &app,
            &["claude-user".into()],
            &SyncOptions::default(),
        );
        delete_skill(&app, "s").unwrap();
        create_skill(&app, "s", Some("new")).unwrap();
        let copy = target.join("s");
        let removed = copy.clone();
        let managed = std::fs::canonicalize(app.join("skills/s")).unwrap();
        let (removed_tx, removed_rx) = std::sync::mpsc::channel();
        let outcomes = while_answering(&target.clone(), move || {
            ON_DIGEST.set(Some(Box::new(move |dir| {
                if dir == managed {
                    std::fs::remove_dir_all(&removed).unwrap();
                    removed_tx.send(()).unwrap();
                }
            })));
            let options = SyncOptions {
                existing_only: true,
                ..SyncOptions::default()
            };
            sync_skills_into(&target, &app, &["claude-user".into()], &options)
        })
        .unwrap();
        removed_rx
            .try_recv()
            .expect("the source digest hook removed the copy");
        assert_eq!(status_of(&outcomes, "s"), SyncStatus::Conflict);
        assert!(!copy.exists());
    }

    #[test]
    fn opencode_refresh_preserves_an_edit_made_during_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let target = home.join(".claude/skills");
        create_skill(&app, "s", Some("managed")).unwrap();
        sync_skills_into(
            &target,
            &app,
            &["claude-user".into()],
            &SyncOptions::default(),
        );
        delete_skill(&app, "s").unwrap();
        let outcomes = while_answering(&target.clone(), move || {
            ON_DIGEST.set(Some(Box::new(|dir| {
                if dir
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(BACKUP_PREFIX)
                {
                    std::fs::write(dir.join("SKILL.md"), "mine").unwrap();
                }
            })));
            let options = SyncOptions {
                existing_only: true,
                ..SyncOptions::default()
            };
            sync_skills_into(&target, &app, &["claude-user".into()], &options)
        })
        .unwrap();
        assert_eq!(status_of(&outcomes, "s"), SyncStatus::Conflict);
        assert_eq!(
            std::fs::read_to_string(home.join(".claude/skills/s/SKILL.md")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_store_moved_onto_a_fixed_root_shares_its_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        create_skill(&app, "mine", Some("d")).unwrap();
        sync_all_roots(&roots_in(&home), &app, &SyncOptions::default());

        let roots = skill_roots(&home, |_| Some(home.join(".agents")), |_| None);
        let outcomes = sync_all_roots(&roots, &app, &SyncOptions::default());
        assert!(
            outcomes.iter().all(|o| o.status == SyncStatus::Unchanged),
            "{outcomes:?}"
        );
        assert_eq!(
            discover(&mut roots.clone(), &app).len(),
            1,
            "copies are not listed"
        );
    }

    #[test]
    fn roots_that_reach_one_directory_through_a_symlink_share_its_copies() {
        for marked in [None, Some("claude-user"), Some("opencode-user")] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            let work = home.join("work");
            std::fs::create_dir_all(home.join(".config")).unwrap();
            std::fs::create_dir_all(&work).unwrap();
            std::os::unix::fs::symlink(&work, home.join(".config/opencode")).unwrap();
            create_skill(&app, "mine", Some("d")).unwrap();
            let options = SyncOptions::default();
            if let Some(id) = marked {
                sync_skills_into(&work.join("skills"), &app, &[id.into()], &options);
            }

            let declared = |tool: &str| (tool == "claude").then(|| work.clone());
            let roots = skill_roots(&home, declared, |_| None);
            let outcomes = sync_all_roots(&roots, &app, &options);
            let own = [SyncStatus::Created, SyncStatus::Unchanged];
            assert!(
                outcomes.iter().all(|o| own.contains(&o.status)),
                "{marked:?}: {outcomes:?}"
            );
            assert_eq!(discover(&mut roots.clone(), &app).len(), 1, "{marked:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_skills_dir_symlinked_to_claudes_default_is_one_readable_root() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
        let work = home.join(".claude-work");
        write_skill(&home.join(".claude/skills"), "mine", "mine", "d");
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(home.join(".claude/skills"), work.join("skills")).unwrap();

        let roots = skill_roots(
            &home,
            |_| None,
            |var| (var == "CLAUDE_CONFIG_DIR").then(|| work.display().to_string()),
        );
        assert_eq!(discover(&mut roots.clone(), &app).len(), 1);
        let claude = SkillProvenance::External {
            root: "claude-user".into(),
        };
        read_skill(&roots, &app, &claude, "mine").unwrap();
    }

    fn write_skill(dir: &Path, directory: &str, name: &str, description: &str) {
        let d = dir.join(directory);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nbody\n"),
        )
        .unwrap();
    }

    #[test]
    fn create_validates_names_and_round_trips_as_managed() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().to_path_buf();
        create_skill(&app, "my-skill", Some("use for testing")).unwrap();

        let read = read_skill(
            &roots_in(tmp.path()),
            &app,
            &SkillProvenance::AoeManaged,
            "my-skill",
        )
        .unwrap();
        assert_eq!(read.name, "my-skill");
        assert_eq!(read.description, "use for testing");
        assert!(read.content.contains("name: my-skill"));

        assert!(matches!(
            create_skill(&app, "my-skill", None),
            Err(SkillError::Collision(_))
        ));

        create_skill(&app, "s", None).unwrap();
        let diverging = "---\nname: other\ndescription: d\n---\n\nbody\n";
        edit_skill(&app, "s", diverging).unwrap();
        assert_eq!(
            read_skill(
                &roots_in(tmp.path()),
                &app,
                &SkillProvenance::AoeManaged,
                "s"
            )
            .unwrap()
            .name,
            "other"
        );
        assert!(matches!(
            edit_skill(&app, "s", "not frontmatter"),
            Err(SkillError::InvalidInput(_))
        ));

        for bad in ["..", ".", "a/b", "has space", "", &"x".repeat(65)] {
            assert!(
                matches!(
                    create_skill(tmp.path(), bad, None),
                    Err(SkillError::InvalidInput(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn work_on_a_folder_that_stops_answering_is_given_up() {
        let folder = tempfile::tempdir().unwrap();
        let (_stuck, blocked) = std::sync::mpsc::channel::<()>();
        let dir = folder.path().to_path_buf();
        let given_up = while_answering(folder.path(), move || {
            hang_for_test(&dir);
            blocked.recv()
        });
        assert!(given_up.is_err());

        // The folder itself answers, but what the work reads in it does not.
        let folder = tempfile::tempdir().unwrap();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (marked, other_marked) = std::sync::mpsc::channel::<()>();
        let dir = folder.path().to_path_buf();
        let healthy = std::thread::spawn(move || {
            while_answering(&dir, move || {
                other_marked.recv().unwrap();
                let until = Instant::now() + Duration::from_millis(700);
                while Instant::now() < until {
                    std::thread::yield_now();
                }
            })
        });
        let given_up = while_answering(folder.path(), move || {
            stall_for_test();
            blocked.recv()
        });
        assert!(given_up.is_err());
        marked.send(()).unwrap();
        assert!(healthy.join().unwrap().is_ok());
        let silent = || !unanswered(HashSet::from([folder.path().to_path_buf()])).is_empty();
        assert!(silent(), "no second thread may get stuck there");
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(30);
        while silent() {
            assert!(Instant::now() < deadline, "the work ended");
            std::thread::yield_now();
        }

        // One that still answers can take longer than the pause between two checks.
        let folder = tempfile::tempdir().unwrap();
        let slow = Instant::now() + Duration::from_millis(700);
        let finished = while_answering(folder.path(), move || {
            while Instant::now() < slow {
                std::thread::yield_now();
            }
        });
        assert!(finished.is_ok());
    }

    fn stall_for_test() {
        let long_ago = Instant::now().checked_sub(STALL_WAIT).unwrap();
        WORK.with_borrow(|work| *work.as_ref().unwrap().progress.lock().unwrap() = long_ago);
    }

    #[test]
    fn scanning_and_deleting_count_as_progress() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("own")).unwrap();
        std::fs::write(tmp.path().join("own/file"), "").unwrap();
        let target = open_located(tmp.path()).unwrap();
        let work = Work::new(tmp.path());
        WORK.set(Some(work.clone()));

        stall_for_test();
        assert!(remove_orphans(
            &target,
            &["claude-user".into()],
            &[],
            tmp.path(),
            false,
            &[]
        )
        .is_empty());
        assert!(!work.stalled());
        stall_for_test();
        remove_dir(&target, "own").unwrap();
        assert!(!work.stalled());
    }

    #[test]
    fn a_sync_that_was_given_up_cannot_overwrite_a_later_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, target) = (tmp.path().join("app"), tmp.path().join("skills"));
        let body = |text: &str| format!("---\nname: s\ndescription: d\n---\n\n{text}\n");
        let sync = |app: &Path, target: &Path| {
            sync_skills_into(
                target,
                app,
                &["claude-user".into()],
                &SyncOptions::default(),
            )
        };
        let deployed = || std::fs::read_to_string(target.join("s/SKILL.md")).unwrap();
        create_skill(&app, "s", None).unwrap();
        std::fs::create_dir(&target).unwrap();

        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (ended, late) = std::sync::mpsc::channel();
        let (own_app, own_target) = (app.clone(), target.clone());
        let given_up = while_answering(&target, move || {
            let options = SyncOptions::default();
            let markers = ["claude-user".into()];
            let outcomes = sync_into(&own_target, &own_app, &markers, &options, &[], || {
                stall_for_test();
                _ = blocked.recv();
                open_located(&own_target)
            });
            ended.send(outcomes).unwrap();
        });
        assert!(given_up.is_err());

        edit_skill(&app, "s", &body("second")).unwrap();
        assert_eq!(status_of(&sync(&app, &target), "s"), SyncStatus::Created);
        edit_skill(&app, "s", &body("third")).unwrap();
        drop(release);
        assert!(late.recv().unwrap().is_empty());
        assert_eq!(deployed(), body("second"));

        // One that is past its last check keeps the folder until it ends.
        let folder = std::fs::canonicalize(&target).unwrap();
        let held = lock_folder(&app, &folder).unwrap().unwrap();
        delete_skill(&app, "s").unwrap();
        assert_eq!(status_of(&sync(&app, &target), ""), SyncStatus::Error);
        assert_eq!(deployed(), body("second"));
        drop(held);
        assert_eq!(status_of(&sync(&app, &target), "s"), SyncStatus::Removed);
    }

    type DigestHook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static ON_DIGEST: RefCell<Option<DigestHook>> = const { RefCell::new(None) };
    }

    pub(super) fn on_digest(dir: &Path) {
        ON_DIGEST.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(dir);
            }
        });
    }

    /// The managed skill is new or deleted since the last sync, which stalls at the `stall`th
    /// digest of the deployed copy.
    #[test]
    fn a_sync_given_up_at_any_read_before_a_change_does_not_make_it() {
        for (delete, stall) in [(false, 1), (false, 2), (true, 1)] {
            let tmp = tempfile::tempdir().unwrap();
            let (app, target) = (tmp.path().join("app"), tmp.path().join("skills"));
            let sync = |app: &Path, target: &Path| {
                let options = SyncOptions::default();
                sync_skills_into(target, app, &["claude-user".into()], &options)
            };
            create_skill(&app, "s", Some("first")).unwrap();
            sync(&app, &target);
            delete_skill(&app, "s").unwrap();
            if !delete {
                create_skill(&app, "s", Some("second")).unwrap();
            }

            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let (ended, late) = std::sync::mpsc::channel();
            let (own_app, own_target) = (app.clone(), target.clone());
            let given_up = while_answering(&target, move || {
                let (mut left, deployed) = (stall, std::fs::canonicalize(&own_target).unwrap());
                ON_DIGEST.set(Some(Box::new(move |dir| {
                    left -= i32::from(dir.starts_with(&deployed));
                    if left == 0 {
                        left = -1;
                        stall_for_test();
                        _ = blocked.recv();
                    }
                })));
                sync(&own_app, &own_target);
                ended.send(()).unwrap();
            });
            assert!(!given_up.unwrap_err().changing);
            drop(release);
            late.recv().unwrap();
            let deployed = std::fs::read_to_string(target.join("s/SKILL.md")).unwrap();
            assert!(deployed.contains("first"), "{delete} {stall}");
        }
    }

    #[test]
    fn a_sync_given_up_after_the_swap_still_restores_an_edited_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, target) = (tmp.path().join("app"), tmp.path().join("skills"));
        let sync = |app: &Path, target: &Path| {
            let options = SyncOptions::default();
            sync_skills_into(target, app, &["claude-user".into()], &options)
        };
        create_skill(&app, "s", Some("first")).unwrap();
        sync(&app, &target);
        delete_skill(&app, "s").unwrap();
        create_skill(&app, "s", Some("second")).unwrap();

        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let (ended, late) = std::sync::mpsc::channel();
        let (own_app, own_target) = (app.clone(), target.clone());
        let given_up = while_answering(&target, move || {
            ON_DIGEST.set(Some(Box::new(move |dir| {
                let name = dir.file_name().unwrap().to_string_lossy();
                if name.starts_with(BACKUP_PREFIX) {
                    // An edit the check before the swap did not see.
                    std::fs::write(dir.join("SKILL.md"), "mine").unwrap();
                    stall_for_test();
                    _ = blocked.recv();
                }
            })));
            sync(&own_app, &own_target);
            ended.send(()).unwrap();
        });
        let changing = given_up.unwrap_err().changing;
        drop(release);
        late.recv().unwrap();
        let deployed = std::fs::read_to_string(target.join("s/SKILL.md")).unwrap();
        assert_eq!(deployed, "mine");
        assert!(changing);
    }

    #[test]
    fn a_given_up_caller_learns_that_a_change_had_started() {
        let folder = tempfile::tempdir().unwrap();
        let (_release, blocked) = std::sync::mpsc::channel::<()>();
        let given_up = while_answering(folder.path(), move || {
            Work::change(|| {
                stall_for_test();
                blocked.recv()
            })
        });
        assert!(given_up.unwrap_err().changing);
    }

    #[test]
    fn adopt_copies_and_leaves_original_then_edit_host_is_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        write_skill(&home.join(".claude/skills"), "review", "review", "d");

        let src = home.join(".claude/skills/review/SKILL.md");
        let before = std::fs::read_to_string(&src).unwrap();
        let roots = roots_in(&home);
        let reviewed = &skill_root(&roots, "claude-user").unwrap().location;

        let (dest, location) = adopt_skill(
            &roots,
            &app,
            &SkillProvenance::External {
                root: "claude-user".to_string(),
            },
            "review",
            None,
            Some(reviewed),
        )
        .unwrap();
        assert_eq!(dest, "review");
        let copied_from = home.join(".claude/skills").canonicalize().unwrap();
        assert_eq!(Path::new(&location), copied_from);
        assert!(app.join("skills/review/SKILL.md").is_file());
        assert_eq!(std::fs::read_to_string(&src).unwrap(), before);

        edit_skill(
            &app,
            "review",
            "---\nname: review\ndescription: d2\n---\n\nb\n",
        )
        .unwrap();
        std::fs::remove_dir_all(app.join("skills/review")).unwrap();
        assert!(matches!(
            edit_skill(
                &app,
                "review",
                "---\nname: review\ndescription: d\n---\n\nb\n"
            ),
            Err(SkillError::NotFound(_))
        ));

        // A managed source is not adoptable, and adoption never overwrites a managed skill.
        create_skill(&app, "review", None).unwrap();
        assert!(matches!(
            adopt_skill(
                &roots_in(&home),
                &app,
                &SkillProvenance::AoeManaged,
                "review",
                None,
                None
            ),
            Err(SkillError::InvalidInput(_))
        ));
        assert!(matches!(
            adopt_skill(
                &roots_in(&home),
                &app,
                &SkillProvenance::External {
                    root: "claude-user".to_string()
                },
                "review",
                None,
                None
            ),
            Err(SkillError::Collision(_))
        ));
    }

    fn status_of(outcomes: &[SyncOutcome], directory: &str) -> SyncStatus {
        outcomes
            .iter()
            .find(|o| o.directory == directory)
            .unwrap_or_else(|| panic!("no outcome for {directory:?} in {outcomes:?}"))
            .status
    }

    #[test]
    fn launch_sync_without_parent_creation_requires_an_existing_store() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        std::fs::create_dir(&home).unwrap();
        create_skill(&app, "shared", None).unwrap();
        let selected = |store: &Path| {
            launch_skill_roots(
                &home,
                "claude",
                |tool| (tool == "claude").then(|| store.to_path_buf()),
                |_| None,
            )
        };
        let store = home.join("missing/store");
        let roots = selected(&store);

        let outcomes = sync_for_agent_with_parent_policy(&roots, &app, "claude", false).unwrap();
        assert_eq!(status_of(&outcomes, "shared"), SyncStatus::Error);
        assert!(std::fs::read_dir(&home).unwrap().next().is_none());
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 1); // No sync lock was created.

        std::fs::create_dir_all(&store).unwrap();
        let outcomes = sync_for_agent_with_parent_policy(&roots, &app, "claude", false).unwrap();
        assert_eq!(status_of(&outcomes, "shared"), SyncStatus::Created);
        assert!(store.join("skills/shared/SKILL.md").is_file());
        let outcomes = sync_for_agent_with_parent_policy(&roots, &app, "claude", false).unwrap();
        assert_eq!(status_of(&outcomes, "shared"), SyncStatus::Unchanged);

        let ordinary_store = home.join("ordinary/store");
        let outcomes = sync_for_agent(&selected(&ordinary_store), &app, "claude").unwrap();
        assert_eq!(status_of(&outcomes, "shared"), SyncStatus::Created);
        assert!(ordinary_store.join("skills/shared/SKILL.md").is_file());
    }

    #[test]
    fn sync_creates_updates_and_leaves_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        create_skill(&app, "shared", Some("d")).unwrap();
        let target = home.join(".kimi-code/skills");

        let first = sync_skills_into(
            &target,
            &app,
            &["kimi-legacy".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&first, "shared"), SyncStatus::Created);
        assert!(target.join("shared/SKILL.md").is_file());
        assert!(target.join("shared").join(PROPAGATION_MARKER).is_file());

        let second = sync_skills_into(
            &target,
            &app,
            &["kimi-legacy".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&second, "shared"), SyncStatus::Unchanged);

        edit_skill(
            &app,
            "shared",
            "---\nname: shared\ndescription: d2\n---\n\nnew body\n",
        )
        .unwrap();
        let third = sync_skills_into(
            &target,
            &app,
            &["kimi-legacy".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&third, "shared"), SyncStatus::Updated);
        assert!(std::fs::read_to_string(target.join("shared/SKILL.md"))
            .unwrap()
            .contains("new body"));
    }

    #[test]
    fn sync_never_touches_what_aoe_did_not_deploy() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        let target = home.join(".claude/skills");
        create_skill(&app, "review", Some("d")).unwrap();

        write_skill(&target, "review", "review", "the user's own");
        let out = sync_skills_into(
            &target,
            &app,
            &["claude-user".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&out, "review"), SyncStatus::Conflict);
        assert!(std::fs::read_to_string(target.join("review/SKILL.md"))
            .unwrap()
            .contains("the user's own"));

        std::fs::write(
            target.join("review").join(PROPAGATION_MARKER),
            r#"{"version":1,"root":"gemini-user","directory":"review","digest":"sha256:x"}"#,
        )
        .unwrap();
        assert_eq!(
            status_of(
                &sync_skills_into(
                    &target,
                    &app,
                    &["claude-user".into()],
                    &SyncOptions::default()
                ),
                "review"
            ),
            SyncStatus::Conflict
        );

        std::fs::write(target.join("review").join(PROPAGATION_MARKER), "not json").unwrap();
        assert_eq!(
            status_of(
                &sync_skills_into(
                    &target,
                    &app,
                    &["claude-user".into()],
                    &SyncOptions::default()
                ),
                "review"
            ),
            SyncStatus::Conflict
        );

        // A copy aoe deployed but the user then edited survives upstream edits and deletion.
        create_skill(&app, "edited", Some("d")).unwrap();
        sync_skills_into(
            &target,
            &app,
            &["claude-user".into()],
            &SyncOptions::default(),
        );
        std::fs::write(
            target.join("edited/SKILL.md"),
            "---\nname: edited\ndescription: d\n---\n\nmy edits\n",
        )
        .unwrap();
        edit_skill(
            &app,
            "edited",
            "---\nname: edited\ndescription: d3\n---\n\nupstream\n",
        )
        .unwrap();
        let sync_edited = || {
            let options = SyncOptions::default();
            let outcomes = sync_skills_into(&target, &app, &["claude-user".into()], &options);
            let edited = outcomes.iter().find(|o| o.directory == "edited").unwrap();
            (edited.status, edited.replaceable)
        };
        assert_eq!(sync_edited(), (SyncStatus::Conflict, true));
        assert!(std::fs::read_to_string(target.join("edited/SKILL.md"))
            .unwrap()
            .contains("my edits"));
        delete_skill(&app, "edited").unwrap();
        assert_eq!(sync_edited(), (SyncStatus::Conflict, false));
        assert!(target.join("edited/SKILL.md").is_file());
    }

    #[test]
    fn sync_replaces_a_symlinked_skill_only_on_request_and_never_writes_through_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        let target = home.join(".claude/skills");
        create_skill(&app, "shared", Some("d")).unwrap();

        let other_store = tmp.path().join("other/shared");
        write_skill(
            &tmp.path().join("other"),
            "shared",
            "shared",
            "someone else's",
        );
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&other_store, target.join("shared")).unwrap();
        let is_symlink = || {
            std::fs::symlink_metadata(target.join("shared"))
                .unwrap()
                .file_type()
                .is_symlink()
        };
        let untouched = || {
            std::fs::read_to_string(other_store.join("SKILL.md"))
                .unwrap()
                .contains("someone else's")
        };

        let out = sync_skills_into(
            &target,
            &app,
            &["claude-user".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&out, "shared"), SyncStatus::Conflict);
        assert!(is_symlink() && untouched());

        let replace = SyncOptions {
            replace: HashSet::from(["shared".to_string()]),
            ..Default::default()
        };
        let out = sync_skills_into(&target, &app, &["claude-user".into()], &replace);
        assert_eq!(status_of(&out, "shared"), SyncStatus::Updated);
        assert!(!is_symlink() && untouched());
    }

    #[test]
    fn a_sandboxed_sync_follows_symlinks_only_above_the_store() {
        use std::os::unix::fs::symlink;
        for (link, outside, sandboxed, refused) in [
            (
                "work/store/sandbox-v2/one/skills",
                ".claude/skills",
                true,
                true,
            ),
            ("work/store/sandbox-v2", "elsewhere", true, true),
            (
                "work/store/sandbox-v2/one/skills/shared",
                "elsewhere",
                true,
                true,
            ),
            ("work/store", ".claude", true, false),
            ("work/store/skills", "elsewhere", false, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (home, app) = (tmp.path().join("home"), tmp.path().join("app"));
            create_skill(&app, "shared", Some("d")).unwrap();
            let outside = home.join(outside);
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(home.join(link).parent().unwrap()).unwrap();
            symlink(&outside, home.join(link)).unwrap();
            let roots = skill_roots(
                &home,
                |tool| (tool == "claude").then(|| home.join("work/store")),
                |_| None,
            );

            let config_dir = home.join("work/store");
            let target = config_dir.join("sandbox-v2/one/skills");
            if sandboxed {
                sync_skills_into_sandboxed(&config_dir, &target, &app, "claude-user");
            } else {
                sync_for_agent(&roots, &app, "claude").unwrap();
            }

            let written = std::fs::read_dir(&outside).unwrap().count();
            assert_eq!(written == 0, refused, "{link}");
            let skipped = sandboxed_sync_skips(&config_dir, &target, &app);
            assert_eq!(skipped.is_some(), refused, "{link}");
        }
    }

    #[test]
    fn a_sync_judges_and_reports_the_folder_it_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (app, listed, moved) = (base.join("app"), base.join("listed"), base.join("moved"));
        create_skill(&app, "review", Some("d")).unwrap();
        write_skill(&listed, "review", "review", "the user's own");
        let opened = open_located(&listed).unwrap();
        std::fs::rename(&listed, &moved).unwrap();
        std::fs::create_dir(&listed).unwrap();

        let options = SyncOptions::default();
        let outcomes = sync_into(
            &listed,
            &app,
            &["claude-user".into()],
            &options,
            &[],
            || Ok(opened),
        );
        assert_eq!(status_of(&outcomes, "review"), SyncStatus::Conflict);
        let kept = std::fs::read_to_string(moved.join("review/SKILL.md")).unwrap();
        assert!(kept.contains("the user's own"));

        // The roots were listed before the link was repointed.
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir_all(base.join("a/skills")).unwrap();
        std::os::unix::fs::symlink(base.join("a"), home.join(".claude")).unwrap();
        let roots = roots_in(&home);
        std::fs::remove_file(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(base.join("b"), home.join(".claude")).unwrap();
        std::fs::create_dir(base.join("b")).unwrap();
        let root = skill_root(&roots, "claude-user").unwrap();
        let outcomes = sync_into_root(root, &app, &options, None, true);
        assert_eq!(
            outcomes[0].location,
            base.join("b/skills").to_string_lossy()
        );
    }

    #[test]
    fn replace_takes_over_only_what_the_user_named() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        let target = home.join(".claude/skills");
        for dir in ["taken", "spared"] {
            create_skill(&app, dir, Some("managed")).unwrap();
            write_skill(&target, dir, dir, "the user's own");
        }
        let replace = SyncOptions {
            replace: HashSet::from(["taken".to_string()]),
            ..Default::default()
        };

        let out = sync_skills_into(&target, &app, &["claude-user".into()], &replace);
        assert_eq!(status_of(&out, "taken"), SyncStatus::Updated);
        assert!(target.join("taken").join(PROPAGATION_MARKER).is_file());
        assert_eq!(
            status_of(
                &sync_skills_into(
                    &target,
                    &app,
                    &["claude-user".into()],
                    &SyncOptions::default()
                ),
                "taken"
            ),
            SyncStatus::Unchanged
        );

        assert_eq!(status_of(&out, "spared"), SyncStatus::Conflict);
        assert!(std::fs::read_to_string(target.join("spared/SKILL.md"))
            .unwrap()
            .contains("the user's own"));

        sync_for_agent(&roots_in(&home), &app, "claude").unwrap();
        assert!(std::fs::read_to_string(target.join("spared/SKILL.md"))
            .unwrap()
            .contains("the user's own"));
    }

    // A process killed mid-swap leaves either a staging copy (litter) or a backup holding the only
    // copy of what used to be in the destination.
    #[test]
    fn abandoned_leftovers_are_swept_or_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("skills");
        std::fs::create_dir_all(&target).unwrap();
        let stage = format!("{STAGING_PREFIX}{}", Uuid::new_v4());
        let backup = format!("{BACKUP_PREFIX}{}.review", Uuid::new_v4());
        write_skill(&target, &stage, "x", "d");
        write_skill(&target, &backup, "review", "the user's own");

        let anchored = AnchoredDir::open(&target).unwrap();
        let markers = ["claude-user".into()];
        recover_abandoned(&anchored, &markers, std::time::Duration::from_secs(60 * 60));
        assert!(
            target.join(&stage).exists(),
            "a recent leftover belongs to a live sync"
        );
        assert!(target.join(&backup).exists());

        recover_abandoned(&anchored, &markers, std::time::Duration::ZERO);
        assert!(
            !target.join(&stage).exists(),
            "an abandoned staging copy is reproducible litter"
        );
        assert!(
            !target.join(&backup).exists(),
            "the backup is moved, not left behind"
        );
        assert!(
            std::fs::read_to_string(target.join("review/SKILL.md"))
                .unwrap()
                .contains("the user's own"),
            "the backup held the only copy, so it is restored under its own name"
        );
    }

    #[test]
    fn sync_removes_clean_orphans_only_within_its_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        let target = home.join(".gemini/skills");
        create_skill(&app, "wanted", Some("d")).unwrap();
        create_skill(&app, "doomed", Some("d")).unwrap();
        write_skill(&target, "mine", "mine", "hand written");
        sync_skills_into(
            &target,
            &app,
            &["gemini-user".into()],
            &SyncOptions::default(),
        );
        assert!(target.join("doomed/SKILL.md").is_file());
        delete_skill(&app, "doomed").unwrap();

        let out = sync_skills_into(
            &target,
            &app,
            &["gemini-user".into()],
            &SyncOptions::only("wanted"),
        );
        assert_eq!(
            out.iter().map(|o| o.directory.as_str()).collect::<Vec<_>>(),
            vec!["wanted"],
            "a scoped sync reports only its own skill"
        );
        assert!(
            target.join("doomed").exists(),
            "another skill's orphan is not this skill's business"
        );

        let out = sync_skills_into(
            &target,
            &app,
            &["gemini-user".into()],
            &SyncOptions::default(),
        );
        assert_eq!(status_of(&out, "doomed"), SyncStatus::Removed);
        assert!(!target.join("doomed").exists());
        assert!(target.join("mine/SKILL.md").is_file());
        assert!(!out.iter().any(|o| o.directory == "mine"));
    }

    #[test]
    fn delete_managed_and_refuses_host_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");
        create_skill(&app, "gone", None).unwrap();
        delete_skill(&app, "gone").unwrap();
        assert!(!app.join("skills/gone").exists());

        write_skill(&home.join(".claude/skills"), "hostonly", "hostonly", "d");
        assert!(matches!(
            delete_skill(&app, "hostonly"),
            Err(SkillError::NotFound(_))
        ));
        assert!(matches!(
            delete_skill(&app, "nope"),
            Err(SkillError::NotFound(_))
        ));

        let malformed = app.join("skills/not-a-skill");
        std::fs::create_dir_all(&malformed).unwrap();
        assert!(matches!(
            delete_skill(&app, "not-a-skill"),
            Err(SkillError::NotFound(_))
        ));
        assert!(malformed.exists());
    }

    #[cfg(unix)]
    #[test]
    fn store_ops_reject_symlinked_skill_directories_and_store_roots() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = tmp.path().join("app");

        let outside = tmp.path().join("outside");
        write_skill(&outside, "target", "target", "d");

        let managed = app.join("skills");
        std::fs::create_dir_all(&managed).unwrap();
        symlink(outside.join("target"), managed.join("evil")).unwrap();

        assert!(matches!(
            edit_skill(&app, "evil", "---\nname: evil\ndescription: d\n---\n"),
            Err(SkillError::InvalidInput(_))
        ));
        assert_eq!(
            std::fs::read_to_string(outside.join("target/SKILL.md")).unwrap(),
            "---\nname: target\ndescription: d\n---\n\n# target\n\nbody\n"
        );

        let host_skills = home.join(".claude/skills");
        std::fs::create_dir_all(&host_skills).unwrap();
        symlink(outside.join("target"), host_skills.join("evil")).unwrap();
        assert!(matches!(
            adopt_skill(
                &roots_in(&home),
                &app,
                &SkillProvenance::External {
                    root: "claude-user".to_string()
                },
                "evil",
                None,
                None
            ),
            Err(SkillError::InvalidInput(_))
        ));

        let rooted = tmp.path().join("rooted-app");
        std::fs::create_dir_all(&rooted).unwrap();
        symlink(&outside, rooted.join("skills")).unwrap();
        assert!(matches!(
            read_skill(
                &roots_in(&home),
                &rooted,
                &SkillProvenance::AoeManaged,
                "target"
            ),
            Err(SkillError::InvalidInput(_))
        ));
    }
}
